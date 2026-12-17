//! Time transfers as they pass through Jellyswarrm.
use super::{
    storage::{Observation, Sample},
    Signal,
};
use crate::{
    auth::service::AuthorizationSession, config::MediaStreamingMode, domain::ids::ServerId,
    domain::user_id::UserId, protocol::device::Device, servers::Server,
};
use futures_util::{Stream, StreamExt};
use hyper::body::Bytes;
use std::{
    task::Poll,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const MIN_BYTES: u64 = 1_000_000;
const MIN_TIME: Duration = Duration::from_millis(100);
/// Long transfers report once per interval.
const INTERVAL: Duration = Duration::from_secs(5);

fn bits_per_second(bytes: u64, elapsed: Duration) -> i64 {
    (bytes * 8000 / elapsed.as_millis() as u64) as i64
}

/// The last speed test reply of each device, until its next request.
#[derive(Clone)]
pub(super) struct ClientProbes(moka::sync::Cache<(UserId, String), ClientProbe>);

#[derive(Clone)]
struct ClientProbe {
    next_size: u64,
    bytes: u64,
    start: Instant,
}

impl Default for ClientProbes {
    fn default() -> Self {
        Self(
            moka::sync::Cache::builder()
                .max_capacity(4096)
                .time_to_live(Duration::from_secs(5))
                .build(),
        )
    }
}

impl ClientProbes {
    /// The rate of the previous reply, if `size` continues its test.
    pub(super) fn finish(&self, session: &AuthorizationSession, size: Option<u64>) -> Option<i64> {
        let key = (session.user_id.clone(), session.device.device_id.clone());
        let previous = self.0.remove(&key)?;
        let elapsed = previous.start.elapsed().as_secs_f64();
        (size == Some(previous.next_size) && (0.001..=5.0).contains(&elapsed))
            .then(|| (previous.bytes as f64 * 8.0 / elapsed) as i64)
    }
}

/// Timing reads from the response body includes upstream pacing and socket
/// buffers. This is the server's send rate, not an acknowledgement from a client.
pub(crate) struct ClientMeter {
    queue: mpsc::Sender<Observation>,
    probes: ClientProbes,
    user: UserId,
    device: Device,
    /// `None` for a speed test.
    server: Option<ServerId>,
    requested: Option<u64>,
    start: Instant,
    bytes: u64,
}

impl ClientMeter {
    pub(super) fn test(
        queue: mpsc::Sender<Observation>,
        probes: ClientProbes,
        session: &AuthorizationSession,
        requested: Option<u64>,
    ) -> Self {
        Self {
            queue,
            probes,
            user: session.user_id.clone(),
            device: session.device.clone(),
            server: None,
            requested,
            start: Instant::now(),
            bytes: 0,
        }
    }

    pub(super) fn stream(
        queue: mpsc::Sender<Observation>,
        probes: ClientProbes,
        session: &AuthorizationSession,
        server: &Server,
    ) -> Self {
        Self {
            server: Some(server.id),
            ..Self::test(queue, probes, session, None)
        }
    }

    pub(crate) fn observe(&mut self, length: usize, last: bool) {
        self.bytes += length as u64;
        if !Device::has_known_device_id(&self.device.device_id) {
            return;
        }
        // Match the request sequence by requested size. Jellyfin can send
        // padded responses, so use the actual byte count for the rate.
        if last {
            let next_size = match self.requested {
                Some(500_000) if self.bytes >= 500_000 => Some(1_000_000),
                Some(1_000_000) if self.bytes >= 1_000_000 => Some(3_000_000),
                _ => None,
            };
            if let Some(next_size) = next_size {
                self.probes.0.insert(
                    (self.user.clone(), self.device.device_id.clone()),
                    ClientProbe {
                        next_size,
                        bytes: self.bytes,
                        start: self.start,
                    },
                );
            }
        }
        if self.bytes < MIN_BYTES || (!last && self.server.is_none()) {
            return;
        }
        let elapsed = self.start.elapsed();
        if elapsed < MIN_TIME || (!last && elapsed < INTERVAL) {
            return;
        }
        let _ = self.queue.try_send(Observation::Device(Sample {
            user: self.user.clone(),
            device: self.device.clone(),
            server: self.server.map(|id| (id, MediaStreamingMode::Proxy)),
            signal: match self.server {
                Some(_) => Signal::ProxySend,
                None => Signal::TestSend,
            },
            bps: bits_per_second(self.bytes, elapsed),
        }));
        self.start = Instant::now();
        self.bytes = 0;
    }
}

/// Estimate body throughput after headers. A slow downstream can stop the
/// proxy reading altogether. Skip those windows instead of attributing the
/// reader's speed to the backend or extrapolating from already buffered data.
pub(crate) struct BackendMeter {
    queue: mpsc::Sender<Observation>,
    server: ServerId,
    start: Instant,
    downstream: Duration,
    bytes: u64,
}

impl BackendMeter {
    pub(super) fn new(queue: mpsc::Sender<Observation>, server: ServerId) -> Self {
        Self {
            queue,
            server,
            start: Instant::now(),
            downstream: Duration::ZERO,
            bytes: 0,
        }
    }

    /// A body that was read in one go, without a client to wait for.
    pub(crate) fn complete(mut self, length: usize) {
        self.observe(length, true, Duration::ZERO);
    }

    fn observe(&mut self, length: usize, last: bool, downstream: Duration) {
        self.bytes += length as u64;
        self.downstream += downstream;
        let elapsed = self.start.elapsed();
        if !last && elapsed < INTERVAL {
            return;
        }
        if self.bytes >= MIN_BYTES && elapsed >= MIN_TIME && self.downstream <= elapsed / 5 {
            let _ = self.queue.try_send(Observation::Backend {
                server: self.server,
                bps: bits_per_second(self.bytes, elapsed),
            });
        }
        self.start = Instant::now();
        self.downstream = Duration::ZERO;
        self.bytes = 0;
    }
}

/// Passes a proxied body through unchanged while timing both of its legs.
/// `length` is the announced size, if any.
pub(crate) fn metered<S, E>(
    mut stream: S,
    length: Option<u64>,
    mut client: ClientMeter,
    mut backend: BackendMeter,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    let mut remaining = length;
    // Time spent between yielding a chunk and the next poll is downstream
    // backpressure. Pending polls wait on the backend.
    let mut yielded = Some(Instant::now());
    let mut downstream = Duration::ZERO;
    futures_util::stream::poll_fn(move |cx| {
        if let Some(at) = yielded.take() {
            downstream += at.elapsed();
        }
        let next = stream.poll_next_unpin(cx);
        match &next {
            Poll::Ready(Some(Ok(bytes))) => {
                remaining = remaining.and_then(|left| left.checked_sub(bytes.len() as u64));
                let last = remaining == Some(0);
                backend.observe(bytes.len(), last, std::mem::take(&mut downstream));
                client.observe(bytes.len(), last);
                yielded = Some(Instant::now());
            }
            Poll::Ready(None) if remaining.is_none() => {
                backend.observe(0, true, downstream);
                client.observe(0, true);
            }
            _ => {}
        }
        next
    })
}
