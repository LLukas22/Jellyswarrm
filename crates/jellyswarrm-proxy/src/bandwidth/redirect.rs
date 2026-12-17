//! Estimate the speed of a redirected stream from the player's reports.
//!
//! Jellyswarrm never sees these bytes. Media seconds received per wall clock
//! second, times the bitrate, approximates the transfer rate. That is the
//! connection's speed only while it holds playback back: the buffer of an
//! original file still fills, or runs dry. Otherwise it is a lower bound.
//! Transcodes only ever give a lower bound, because the backend's encoder may
//! be what limits them.
use super::{BandwidthService, Signal};
use crate::{
    auth::service::AuthorizationSession,
    config::MediaStreamingMode,
    domain::{
        ids::{normalize_media_id, BackendItemId, PlaybackSessionId, ServerId},
        user_id::UserId,
    },
    protocol::{models::MediaSource, routes::PlaybackSessionAction},
    servers::Server,
};
use moka::sync::Cache;
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MIN_INTERVAL: f64 = 5.0;
const MAX_INTERVAL: Duration = Duration::from_secs(45);
const HISTORY: Duration = Duration::from_secs(300);

#[derive(Clone, Hash, Eq, PartialEq)]
struct Path {
    user: UserId,
    device: String,
    server: ServerId,
}

impl Path {
    fn new(session: &AuthorizationSession, server: &Server) -> Self {
        Self {
            user: session.user_id.clone(),
            device: session.device.device_id.clone(),
            server: server.id,
        }
    }
}

struct Playback {
    item: BackendItemId,
    negotiated: Instant,
    sources: Vec<Source>,
    window: Window,
}

/// One advertised version with its average bitrates.
struct Source {
    id: String,
    original: i64,
    transcoded: Option<i64>,
}

impl Source {
    fn new(source: &MediaSource) -> Option<Self> {
        let original = source.bitrate.filter(|bitrate| *bitrate > 0)?;
        // The target in the URL is a ceiling, often far above the original when
        // Jellyfin copies the video. A transcode rarely exceeds its source.
        let transcoded = source.transcoding_url.as_deref().and_then(|url| {
            let (_, query) = url.split_once('?')?;
            let target = |name: &str| {
                url::form_urlencoded::parse(query.as_bytes())
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .and_then(|(_, value)| value.parse::<i64>().ok())
                    .filter(|bitrate| *bitrate > 0)
            };
            let audio = target("AudioBitrate");
            let total = target("VideoBitrate")
                .map(|video| video.saturating_add(audio.unwrap_or(0)))
                .or(audio)?;
            Some(total.min(original))
        });
        Some(Self {
            id: normalize_media_id(&source.id),
            original,
            transcoded,
        })
    }
}

/// Bounded, in-memory only. Nothing but the final rate is stored.
pub(super) struct Redirects {
    plays: Cache<(Path, PlaybackSessionId), Arc<Mutex<Playback>>>,
    /// Jellyfin Web omits the play session from direct play URLs, so a redirect
    /// can only be tied to its device and item.
    sent: Cache<(Path, BackendItemId), Instant>,
}

impl Default for Redirects {
    fn default() -> Self {
        let idle = Duration::from_secs(3600);
        Self {
            plays: Cache::builder()
                .max_capacity(4096)
                .time_to_idle(idle)
                .build(),
            sent: Cache::builder()
                .max_capacity(4096)
                .time_to_idle(idle)
                .build(),
        }
    }
}

impl BandwidthService {
    pub(crate) fn negotiated(
        &self,
        session: &AuthorizationSession,
        server: &Server,
        id: &PlaybackSessionId,
        item: &BackendItemId,
        sources: &[MediaSource],
    ) {
        if server.media_streaming_mode != MediaStreamingMode::Redirect {
            return;
        }
        let sources = sources.iter().filter_map(Source::new).collect();
        self.redirects.plays.insert(
            (Path::new(session, server), id.clone()),
            Arc::new(Mutex::new(Playback {
                item: item.normalized(),
                negotiated: Instant::now(),
                sources,
                window: Window::default(),
            })),
        );
    }

    pub(crate) fn redirected(
        &self,
        session: &AuthorizationSession,
        server: &Server,
        item: &BackendItemId,
    ) {
        self.redirects.sent.insert(
            (Path::new(session, server), item.normalized()),
            Instant::now(),
        );
    }

    /// `body` is the playback report as the client sent it, received at `at`.
    pub(crate) fn progress(
        &self,
        session: &AuthorizationSession,
        server: &Server,
        item: &BackendItemId,
        action: PlaybackSessionAction,
        body: &Value,
        at: Instant,
    ) {
        if server.media_streaming_mode != MediaStreamingMode::Redirect {
            return;
        }
        let Some(id) = field(body, "PlaySessionId").and_then(Value::as_str) else {
            return;
        };
        let path = Path::new(session, server);
        let key = (path.clone(), id.into());
        let Some(play) = self.redirects.plays.get(&key) else {
            return;
        };
        if action == PlaybackSessionAction::Remove {
            self.redirects.plays.invalidate(&key);
            return;
        }
        let Ok(mut play) = play.lock() else { return };
        let redirected = [play.item.clone(), item.normalized()]
            .into_iter()
            .filter_map(|item| self.redirects.sent.get(&(path.clone(), item)))
            .any(|sent| sent >= play.negotiated);
        if !redirected {
            return;
        }
        match Point::read(body, at, &play.sources) {
            Some(point) => {
                let transcoded = point.transcoded;
                if let Some(reading) = play.window.push(point) {
                    let (signal, bps) = match reading {
                        Reading::Buffered(bps) => (Signal::BufferedPlayback, bps),
                        Reading::Speed(bps) => (Signal::BufferGrowth, bps),
                        Reading::AtLeast(bps) if transcoded => (Signal::TranscodeFloor, bps),
                        Reading::AtLeast(bps) => (Signal::PlaybackFloor, bps),
                    };
                    self.record(session, Some(server), signal, bps);
                }
            }
            None => play.window = Window::default(),
        }
    }
}

fn field<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body.as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// Ticks to seconds. Jellyfin Web sends fractional ticks for buffer ranges.
fn seconds(body: &Value, name: &str) -> Option<f64> {
    Some(field(body, name)?.as_f64()? / 1e7)
}

struct Point {
    at: Instant,
    position: f64,
    /// Missing for players that do not report their buffer.
    buffered_to: Option<f64>,
    source: String,
    bitrate: i64,
    transcoded: bool,
}

impl Point {
    fn read(body: &Value, at: Instant, sources: &[Source]) -> Option<Self> {
        let flag = |name| field(body, name).and_then(Value::as_bool) == Some(true);
        if flag("IsPaused")
            || flag("Failed")
            || field(body, "PlaybackRate")
                .and_then(Value::as_f64)
                .is_some_and(|rate| rate != 1.0)
        {
            return None;
        }
        let source = match field(body, "MediaSourceId").and_then(Value::as_str) {
            Some(id) => {
                let id = normalize_media_id(id);
                sources.iter().find(|source| source.id == id)?
            }
            None => match sources {
                [only] => only,
                _ => return None,
            },
        };
        let method = field(body, "PlayMethod")?.as_str()?.to_ascii_lowercase();
        let (bitrate, transcoded) = match method.as_str() {
            "directplay" | "directstream" => (source.original, false),
            "transcode" => (source.transcoded?, true),
            _ => return None,
        };
        let position = seconds(body, "PositionTicks")?;
        // Disjoint ranges remain after a seek. Only the one being played grows.
        let buffered_to = field(body, "BufferedRanges")
            .and_then(Value::as_array)
            .and_then(|ranges| {
                ranges
                    .iter()
                    .filter_map(|range| Some((seconds(range, "Start")?, seconds(range, "End")?)))
                    .find(|(start, end)| *start <= position && position <= *end)
            })
            .map(|(_, end)| end);
        Some(Self {
            at,
            position,
            buffered_to,
            source: source.id.clone(),
            bitrate,
            transcoded,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Reading {
    Speed(i64),
    AtLeast(i64),
    Buffered(i64),
}

struct Interval {
    at: Instant,
    wall: f64,
    bits: f64,
    played_bits: f64,
    /// The connection, not a full buffer or an encoder, set the pace.
    limited: bool,
}

impl Interval {
    fn rate(&self) -> f64 {
        self.bits / self.wall
    }
}

#[derive(Default)]
struct Window {
    last: Option<Point>,
    intervals: Vec<Interval>,
}

impl Window {
    /// Every reading needs three uninterrupted intervals.
    fn push(&mut self, current: Point) -> Option<Reading> {
        let Some(last) = &self.last else {
            self.last = Some(current);
            return None;
        };
        let elapsed = current.at.saturating_duration_since(last.at);
        let wall = elapsed.as_secs_f64();
        let watched = current.position - last.position;
        let buffered = current
            .buffered_to
            .zip(last.buffered_to)
            .map(|(now, before)| now - before);
        let seeked = watched < -1.0
            || watched > wall * 1.15 + 2.0
            || buffered.is_some_and(|added| added < -1.0);
        let changed = current.source != last.source
            || current.bitrate != last.bitrate
            || current.transcoded != last.transcoded;
        if changed || elapsed > MAX_INTERVAL || seeked {
            self.intervals.clear();
            self.last = Some(current);
            return None;
        }
        if wall < MIN_INTERVAL {
            return None;
        }
        // A full buffer is topped up at playback speed, which says nothing
        // about how much faster the connection could go.
        let limited = !current.transcoded
            && buffered.is_some_and(|added| {
                added - watched >= 1.0 || (wall - watched >= 1.0 && added > 0.0)
            });
        let now = current.at;
        self.intervals
            .retain(|interval| now.saturating_duration_since(interval.at) <= HISTORY);
        self.intervals.push(Interval {
            at: now,
            wall,
            played_bits: current.bitrate as f64 * watched.clamp(0.0, wall),
            bits: current.bitrate as f64 * buffered.unwrap_or(watched).max(0.0),
            limited,
        });
        self.last = Some(current);

        let recent = self.intervals.last_chunk::<3>()?;
        if recent.iter().all(|interval| interval.limited) {
            let mut rates = recent.each_ref().map(Interval::rate);
            rates.sort_unstable_by(f64::total_cmp);
            if rates[0] >= 1.0 && rates[2] <= rates[0] * 2.0 {
                return Some(Reading::Speed(rates[1] as i64));
            }
        }
        // Averaging smooths out segment-sized jumps in the buffer.
        let best = self
            .intervals
            .windows(3)
            .map(|run| {
                let bits: f64 = run.iter().map(|interval| interval.bits).sum();
                bits / run.iter().map(|interval| interval.wall).sum::<f64>()
            })
            .fold(0.0, f64::max);
        if best >= 1.0 {
            return Some(Reading::AtLeast(best as i64));
        }
        // A short file may already be buffered to the end at the first
        // report. Playback from cache cannot establish a network speed.
        if recent.iter().all(|i| i.bits == 0.0 && i.played_bits > 0.0) {
            let played = recent.iter().map(|i| i.played_bits).sum::<f64>();
            let wall = recent.iter().map(|i| i.wall).sum::<f64>();
            let rate = (played / wall) as i64;
            return (rate > 0).then_some(Reading::Buffered(rate));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 8 Mbps media, one (wall, position, buffered_to) entry per report.
    fn run(transcoded: bool, reports: &[(u64, f64, Option<f64>)]) -> Vec<Option<Reading>> {
        let start = Instant::now();
        let mut window = Window::default();
        reports
            .iter()
            .map(|&(wall, position, buffered_to)| {
                window.push(Point {
                    at: start + Duration::from_secs(wall),
                    position,
                    buffered_to,
                    source: "a".into(),
                    bitrate: 8_000_000,
                    transcoded,
                })
            })
            .collect()
    }

    /// 25 s of media every 10 s.
    const GROWING: [(u64, f64, Option<f64>); 4] = [
        (0, 0.0, Some(10.0)),
        (10, 10.0, Some(35.0)),
        (20, 20.0, Some(60.0)),
        (30, 30.0, Some(85.0)),
    ];
    /// Only half a second of media arrives per second.
    const STALLED: [(u64, f64, Option<f64>); 4] = [
        (0, 0.0, Some(1.0)),
        (10, 5.0, Some(6.0)),
        (20, 10.0, Some(11.0)),
        (30, 15.0, Some(16.0)),
    ];

    #[test]
    fn filling_or_starving_buffers_reveal_the_speed_of_direct_play() {
        assert_eq!(
            run(false, &GROWING),
            [None, None, None, Some(Reading::Speed(20_000_000))]
        );
        assert_eq!(run(false, &STALLED)[3], Some(Reading::Speed(4_000_000)));
    }

    #[test]
    fn transcodes_only_give_a_lower_bound() {
        // A slow encoder looks exactly like a slow connection.
        assert_eq!(run(true, &GROWING)[3], Some(Reading::AtLeast(20_000_000)));
        assert_eq!(run(true, &STALLED)[3], Some(Reading::AtLeast(4_000_000)));
    }

    #[test]
    fn steady_playback_proves_at_least_the_bitrate() {
        let full = [0, 10, 20, 30].map(|t| (t, t as f64, Some(t as f64 + 60.0)));
        let unreported = [0, 10, 20, 30].map(|t| (t, t as f64, None));
        // A player that fetches 20 s at once is not a faster connection.
        let bursts = [
            (0, 0.0, Some(40.0)),
            (10, 10.0, Some(40.0)),
            (20, 20.0, Some(60.0)),
            (30, 30.0, Some(70.0)),
        ];
        for reports in [full, unreported, bursts] {
            assert_eq!(
                run(false, &reports)[3],
                Some(Reading::AtLeast(8_000_000)),
                "{reports:?}"
            );
        }
    }

    #[test]
    fn already_buffered_file_reports_only_playback_while_advancing() {
        let buffered = [0, 10, 20, 30].map(|t| (t, t as f64 + 40.0, Some(120.0)));
        assert_eq!(
            run(false, &buffered),
            [None, None, None, Some(Reading::Buffered(8_000_000))]
        );
        let frozen = [0, 10, 20, 30].map(|t| (t, 40.0, Some(120.0)));
        assert_eq!(run(false, &frozen), [None; 4]);
    }

    #[test]
    fn seeks_and_gaps_start_over() {
        let mut seek = GROWING;
        seek[3] = (30, 300.0, Some(310.0));
        let mut gap = GROWING;
        gap[3] = (80, 80.0, Some(210.0));
        for reports in [seek, gap] {
            assert!(
                run(false, &reports).iter().all(Option::is_none),
                "{reports:?}"
            );
        }
    }

    fn source(url: Option<&str>) -> Option<Source> {
        let source = json!({"Id":"a","Bitrate":8_000_000,"TranscodingUrl":url});
        Source::new(&serde_json::from_value(source).unwrap())
    }

    #[test]
    fn transcode_bitrate_is_capped_by_the_source() {
        let bitrate = |url| source(Some(url)).unwrap().transcoded;
        let url = "/videos/a/master.m3u8?VideoBitrate=2808000&AudioBitrate=192000";
        assert_eq!(bitrate(url), Some(3_000_000));
        let copy = "/videos/a/master.m3u8?VideoBitrate=652255289&AudioBitrate=192000";
        assert_eq!(bitrate(copy), Some(8_000_000));
        assert_eq!(bitrate("/videos/a/master.m3u8"), None);
    }

    #[test]
    fn reports_accept_web_ranges_and_skip_unusable_playback() {
        let sources = [
            source(Some("/videos/a/master.m3u8?videobitrate=3000000")).unwrap(),
            Source {
                id: "b".into(),
                original: 1,
                transcoded: None,
            },
        ];
        let body = json!({
            "PlayMethod": "DirectPlay", "IsPaused": false, "PlaybackRate": 1,
            "MediaSourceId": "a", "PositionTicks": 100_000_000,
            // Jellyfin Web: lowercase names and fractional ticks.
            "BufferedRanges": [
                {"start": 0, "end": 50_000_000.4},
                {"start": 90_000_000.2, "end": 250_000_000.6},
            ],
        });
        let read = |name: &str, value: Value| {
            let mut body = body.clone();
            body[name] = value;
            Point::read(&body, Instant::now(), &sources)
        };
        let point = read("IsPaused", json!(false)).unwrap();
        assert_eq!((point.bitrate, point.transcoded), (8_000_000, false));
        assert!((point.buffered_to.unwrap() - 25.0).abs() < 0.001);
        let point = read("PlayMethod", json!("Transcode")).unwrap();
        assert_eq!((point.bitrate, point.transcoded), (3_000_000, true));
        for ranges in [json!([]), json!(null)] {
            assert_eq!(read("BufferedRanges", ranges).unwrap().buffered_to, None);
        }
        for (name, value) in [
            ("PlayMethod", json!(null)),
            ("IsPaused", json!(true)),
            ("PlaybackRate", json!(1.5)),
            ("MediaSourceId", json!("unknown")),
            ("MediaSourceId", json!(null)),
        ] {
            assert!(read(name, value).is_none(), "{name}");
        }
    }
}
