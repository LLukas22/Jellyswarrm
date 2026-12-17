//! One demand-driven Jellyfin connection per active backend account.
use super::CatalogFetchTarget;
use crate::domain::ids::ServerId;
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::time::timeout;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

const IDLE: Duration = Duration::from_secs(600);
const RETRY: Duration = Duration::from_secs(60);
const PING: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(in super::super) struct Signal {
    // Odd while connected. Never return to the same epoch after a gap.
    epoch: AtomicU64,
    library: AtomicU64,
    pub(super) playback: AtomicU64,
}

fn next_revision() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Signal {
    pub(in super::super) fn playback_revision(&self) -> u64 {
        self.playback.load(Ordering::Acquire)
    }

    pub(super) fn read(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn event(&self, text: &str) {
        #[derive(serde::Deserialize)]
        struct Envelope<'a> {
            #[serde(rename = "MessageType")]
            kind: &'a str,
        }
        let Ok(message) = serde_json::from_str::<Envelope>(text) else {
            return;
        };
        match message.kind {
            "UserDataChanged" => {
                // A viewer can span several accounts. A process-wide sequence
                // lets the viewer consume each account's latest edit once.
                self.playback.store(next_revision(), Ordering::Release);
            }
            "LibraryChanged" | "LibraryStructureChanged" | "UserUpdated" | "UserDeleted" => {
                self.epoch.fetch_add(2, Ordering::Release);
                self.library.store(next_revision(), Ordering::Release);
            }
            _ => {}
        }
    }
}

struct Watch {
    signal: Arc<Signal>,
    last_used: Arc<Mutex<Instant>>,
    retry_at: Instant,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
        self.signal.epoch.fetch_add(2, Ordering::Release);
    }
}

type Account = (ServerId, String, String);
#[derive(Default)]
pub(crate) struct Monitors {
    watches: Mutex<HashMap<Account, Watch>>,
    reset: AtomicU64,
}

impl Monitors {
    pub(in super::super) fn clear(&self) {
        let mut watches = self.watches.lock().unwrap();
        watches.clear();
        self.reset.store(next_revision(), Ordering::Release);
    }

    /// Management views use any active account's library notifications as
    /// invalidation hints. No account data or credentials leave this registry.
    pub(in super::super) fn revision(&self, server: ServerId) -> u64 {
        let watches = self.watches.lock().unwrap();
        watches
            .iter()
            .filter(|((id, _, _), _)| *id == server)
            .map(|(_, watch)| watch.signal.library.load(Ordering::Acquire))
            .fold(self.reset.load(Ordering::Acquire), u64::max)
    }

    pub(in super::super) fn watch(&self, target: &CatalogFetchTarget) -> Arc<Signal> {
        let base = target.server.url.as_str();
        let key = (
            target.server.id,
            base.to_owned(),
            target.session.original_user_id.clone(),
        );
        let mut watches = self.watches.lock().unwrap();
        let now = Instant::now();
        if let Some(watch) = watches.get(&key) {
            *watch.last_used.lock().unwrap() = now;
            if !watch.task.is_finished() || now < watch.retry_at {
                return watch.signal.clone();
            }
        }
        if watches.len() >= 256 && !watches.contains_key(&key) {
            let before = watches.len();
            watches.retain(|_, watch| watch.last_used.lock().unwrap().elapsed() < IDLE);
            if watches.len() != before {
                // Forgetting a signal must never revive an older cache key.
                self.reset.store(next_revision(), Ordering::Release);
            }
            if watches.len() >= 256 {
                return Arc::default();
            }
        }
        let signal = watches
            .get(&key)
            .map(|w| w.signal.clone())
            .unwrap_or_default();
        let last_used = Arc::new(Mutex::new(now));
        let url = format!("{}/socket", base.trim_end_matches('/')).replacen("http", "ws", 1);
        let auth = target.session.to_authorization().to_header_value();
        let task = tokio::spawn(listen(url, auth, signal.clone(), last_used.clone()));
        // A failed handshake never established continuity. Reusing the signal
        // lets polling keep working across retries.
        if let Some(watch) = watches.get_mut(&key) {
            watch.last_used = last_used;
            watch.retry_at = now + RETRY;
            watch.task = task;
        } else {
            watches.insert(
                key,
                Watch {
                    signal: signal.clone(),
                    last_used,
                    retry_at: now + RETRY,
                    task,
                },
            );
        }
        signal
    }
}

async fn listen(url: String, auth: String, signal: Arc<Signal>, last_used: Arc<Mutex<Instant>>) {
    let Ok(mut request) = url.into_client_request() else {
        return;
    };
    let Ok(mut value) = auth.parse::<reqwest::header::HeaderValue>() else {
        return;
    };
    value.set_sensitive(true);
    request
        .headers_mut()
        .insert(reqwest::header::AUTHORIZATION, value);
    let Ok(Ok((mut socket, _))) = timeout(Duration::from_secs(5), connect_async(request)).await
    else {
        return;
    };
    signal.epoch.fetch_add(1, Ordering::Release);
    let mut heartbeat = tokio::time::interval(PING);
    let mut pong = Instant::now();
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                // Jellyfin drops a connection without application KeepAlive
                // messages, even while WebSocket pings succeed.
                if last_used.lock().unwrap().elapsed() >= IDLE || pong.elapsed() > PING * 3 ||
                    !matches!(timeout(PING, socket.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) ||
                    !matches!(timeout(PING, socket.send(Message::text(KEEP_ALIVE))).await, Ok(Ok(()))) {
                    break;
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    if let Some(period) = keep_alive_period(&text) {
                        // Answer at once, then at half the server's timeout.
                        heartbeat = tokio::time::interval_at(tokio::time::Instant::now(), period);
                    }
                    signal.event(&text)
                }
                Some(Ok(Message::Pong(_))) => pong = Instant::now(),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => {}
            }
        }
    }
    signal.epoch.fetch_add(1, Ordering::Release);
    signal.library.store(next_revision(), Ordering::Release);
}

const KEEP_ALIVE: &str = r#"{"MessageType":"KeepAlive"}"#;

/// `ForceKeepAlive` carries the server's inactivity timeout in seconds.
/// Like Jellyfin Web, send KeepAlive at half that interval.
fn keep_alive_period(text: &str) -> Option<Duration> {
    #[derive(serde::Deserialize)]
    struct ForceKeepAlive<'a> {
        #[serde(rename = "MessageType")]
        kind: &'a str,
        #[serde(rename = "Data")]
        timeout: Option<u64>,
    }
    let message = serde_json::from_str::<ForceKeepAlive>(text).ok()?;
    (message.kind == "ForceKeepAlive").then(|| {
        message
            .timeout
            .map_or(PING, |seconds| {
                Duration::from_millis(seconds.saturating_mul(500))
            })
            .clamp(Duration::from_secs(1), PING)
    })
}

#[cfg(test)]
mod tests {
    use super::super::{Check, Input, Plan, Probe};
    use super::*;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    #[tokio::test]
    async fn management_revision_tracks_library_events_only_on_the_affected_server() {
        let monitors = Monitors::default();
        let server = ServerId::new(1);
        let other = ServerId::new(2);
        let signal = Arc::new(Signal::default());
        let before = monitors.revision(server);
        monitors.watches.lock().unwrap().insert(
            (server, "url".into(), "viewer".into()),
            Watch {
                signal: signal.clone(),
                last_used: Arc::new(Mutex::new(Instant::now())),
                retry_at: Instant::now() + RETRY,
                task: tokio::spawn(std::future::pending()),
            },
        );
        signal.event(r#"{"MessageType":"UserDataChanged"}"#);
        assert_eq!(monitors.revision(server), before);
        signal.event(r#"{"MessageType":"LibraryChanged"}"#);
        let after = monitors.revision(server);
        assert_ne!(after, before);
        assert_eq!(monitors.revision(other), before);
        monitors.clear();
        assert!(monitors.revision(server) > after);
    }

    async fn wait_until(test: impl Fn() -> bool) {
        timeout(Duration::from_secs(3), async {
            while !test() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn reuse_preserves_scan_time_and_respects_the_listing_budget() {
        let signals = [Arc::new(Signal::default()), Arc::new(Signal::default())];
        for signal in &signals {
            signal.epoch.store(1, Ordering::Release);
        }
        let plan = |age| Plan {
            started: Instant::now() - age,
            inputs: signals
                .iter()
                .map(|signal| Input {
                    epoch: signal.read(),
                    signal: signal.clone(),
                    check: Check::Events,
                    reuse: Default::default(),
                    scanned: Default::default(),
                })
                .collect(),
            per_source: 4096,
            client: reqwest::Client::new(),
        };
        let old = plan(Duration::from_secs(60));
        for index in 0..2 {
            let response = serde_json::from_value(
                serde_json::json!([{"Id":format!("source-{index}"),"Type":"Movie"}]),
            )
            .unwrap();
            old.capture(index, response).await.unwrap();
        }
        let stored = old.baseline(8192);
        assert!(stored.bytes() > 0 && stored.bytes() <= 8192);
        signals[0].event(r#"{"MessageType":"LibraryChanged"}"#);
        let refresh = plan(Duration::ZERO);
        assert!(!refresh.unchanged(&stored).await);
        assert!(refresh.restore(0).await.is_none());
        assert_eq!(refresh.restore(1).await.unwrap().items()[0].id, "source-1");
        let limited = refresh.baseline(0);
        assert_eq!(limited.bytes(), 0);
        let scan = limited.marks[1].scan.as_ref().unwrap();
        assert_eq!(scan.started, old.started);
        assert!(scan.source.is_none());

        // An event between verification and consumption cancels reuse.
        let racing = plan(Duration::ZERO);
        assert!(!racing.unchanged(&stored).await);
        signals[1].event(r#"{"MessageType":"LibraryChanged"}"#);
        assert!(racing.restore(1).await.is_none());
    }

    #[tokio::test]
    async fn a_directory_is_reused_only_under_an_unbroken_silent_stream() {
        let signal = Arc::new(Signal::default());
        let plan = |age| Plan {
            started: Instant::now() - age,
            inputs: vec![Input {
                epoch: signal.read(),
                signal: signal.clone(),
                check: Check::Stream,
                reuse: Default::default(),
                scanned: Default::default(),
            }],
            per_source: 0,
            client: reqwest::Client::new(),
        };
        let scanned = |age| {
            let plan = plan(age);
            plan.record(0, 1);
            plan.baseline(0)
        };
        let unchanged = |old| async move { plan(Duration::ZERO).unchanged(&old).await };

        // Without a stream nothing vouches for the list, and neither does a
        // stream that connected only after the scan began.
        let before = scanned(Duration::ZERO);
        assert!(!unchanged(scanned(Duration::ZERO)).await);
        signal.epoch.fetch_add(1, Ordering::Release);
        assert!(!unchanged(before).await);

        assert!(unchanged(scanned(Duration::ZERO)).await);
        let nearly = super::super::RECONCILE_AFTER - Duration::from_secs(60);
        assert!(unchanged(scanned(nearly)).await);
        assert!(!unchanged(scanned(super::super::RECONCILE_AFTER)).await);

        let old = scanned(Duration::ZERO);
        signal.event(r#"{"MessageType":"UserDataChanged"}"#);
        assert!(!old.dirty());
        signal.event(r#"{"MessageType":"LibraryChanged"}"#);
        assert!(old.dirty());
        assert!(!unchanged(old).await);

        // A gap may have hidden an event, even once the stream is back.
        let old = scanned(Duration::ZERO);
        signal.epoch.fetch_add(1, Ordering::Release);
        assert!(old.dirty());
        assert!(!unchanged(scanned(Duration::ZERO)).await);
        signal.epoch.fetch_add(1, Ordering::Release);
        assert!(!unchanged(old).await);
    }

    #[test]
    fn keep_alive_follows_half_the_server_timeout() {
        let period = |text| keep_alive_period(text);
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":60}"#),
            Some(PING)
        );
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":10}"#),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":0}"#),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":18446744073709551615}"#),
            Some(PING)
        );
        assert_eq!(period(r#"{"MessageType":"KeepAlive"}"#), None);
        assert_eq!(period("not json"), None);
    }

    #[tokio::test]
    async fn listener_answers_force_keep_alive_so_jellyfin_keeps_the_stream() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("ws://{}/socket", listener.local_addr().unwrap());
        let signal = Arc::new(Signal::default());
        let task = tokio::spawn(listen(
            base,
            "test-secret".into(),
            signal.clone(),
            Arc::new(Mutex::new(Instant::now())),
        ));
        let (connection, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(connection).await.unwrap();
        async fn next_keep_alive(
            ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        ) -> String {
            timeout(Duration::from_secs(3), async {
                loop {
                    if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                        return text.to_string();
                    }
                }
            })
            .await
            .unwrap()
        }
        // The first heartbeat announces the client before any request.
        assert_eq!(next_keep_alive(&mut ws).await, KEEP_ALIVE);
        ws.send(Message::text(
            r#"{"MessageType":"ForceKeepAlive","Data":2}"#,
        ))
        .await
        .unwrap();
        // Answered immediately, then again within the shortened interval.
        assert_eq!(next_keep_alive(&mut ws).await, KEEP_ALIVE);
        let started = Instant::now();
        assert_eq!(next_keep_alive(&mut ws).await, KEEP_ALIVE);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(signal.read(), 1);
        task.abort();
    }

    #[tokio::test]
    async fn continuous_stream_skips_http_and_events_and_disconnects_trigger_refresh() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("ws://{}/jellyfin/socket", listener.local_addr().unwrap());
        let signal = Arc::new(Signal::default());
        let task = tokio::spawn(listen(
            base,
            "test-secret".into(),
            signal.clone(),
            Arc::new(Mutex::new(Instant::now())),
        ));
        let (connection, _) = listener.accept().await.unwrap();
        #[expect(
            clippy::result_large_err,
            reason = "tungstenite fixes the handshake callback error type"
        )]
        let mut ws =
            tokio_tungstenite::accept_hdr_async(connection, |req: &Request, res: Response| {
                assert_eq!(req.uri().to_string(), "/jellyfin/socket");
                assert_eq!(req.headers()["authorization"], "test-secret");
                Ok(res)
            })
            .await
            .unwrap();
        wait_until(|| signal.read() == 1).await;
        let make_plan = |age| {
            let plan = Plan {
                started: Instant::now() - age,
                inputs: vec![Input {
                    signal: signal.clone(),
                    epoch: signal.read(),
                    reuse: Default::default(),
                    scanned: Default::default(),
                    check: Check::Inventory(Probe {
                        base: "invalid".into(),
                        auth: String::new(),
                        params: vec![],
                    }),
                }],
                per_source: 0,
                client: reqwest::Client::new(),
            };
            plan.record(0, 1);
            plan
        };
        let plan = make_plan(Duration::ZERO);
        let baseline = |age| make_plan(age).baseline(0);
        let old = baseline(Duration::ZERO);
        assert!(plan.unchanged(&old).await);
        assert!(
            !plan
                .unchanged(&baseline(super::super::RECONCILE_AFTER))
                .await
        );
        ws.send(Message::text(r#"{"MessageType":"UserDataChanged"}"#))
            .await
            .unwrap();
        wait_until(|| plan.playback() > 0).await;
        assert!(!old.claim_change());
        ws.send(Message::text(
            r#"{"MessageType":"LibraryChanged","Data":{"ItemsRemoved":["id"]}}"#,
        ))
        .await
        .unwrap();
        wait_until(|| old.dirty()).await;
        assert!(old.claim_change());
        assert!(!old.claim_change());
        assert!(!plan.unchanged(&old).await);
        let fresh = baseline(Duration::ZERO);
        ws.close(None).await.unwrap();
        timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(fresh.claim_change());
        assert!(!plan.unchanged(&fresh).await);
    }
}
