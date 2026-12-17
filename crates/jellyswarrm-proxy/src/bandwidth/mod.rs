//! How fast devices, Jellyswarrm and backends reach each other.
//!
//! Observations are passive and best effort. [`BandwidthService`] stores the
//! latest one per connection and source, and answers with the estimate that
//! describes each connection best. Callers never interpret raw observations.

mod meter;
mod redirect;
mod storage;

pub(crate) use meter::metered;
pub(crate) use storage::BandwidthService;

use crate::domain::ids::ServerId;
use std::collections::HashMap;

/// Where an observation of a device's connection comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
pub(crate) enum Signal {
    /// Time between two requests of the client's own speed test. A backend
    /// answers that test, but only Jellyswarrm's reply is timed.
    #[sqlx(rename = "Test interval")]
    TestInterval,
    /// Time Jellyswarrm needed to send a speed test reply.
    #[sqlx(rename = "Test send")]
    TestSend,
    /// A proxied stream, which the backend can slow down as well.
    #[sqlx(rename = "Proxy send")]
    ProxySend,
    /// A preference of the client, never a speed.
    #[sqlx(rename = "Client limit")]
    ClientLimit,
    /// A download from the backend that the client timed itself.
    #[sqlx(rename = "Client test")]
    ClientTest,
    #[sqlx(rename = "Buffer growth")]
    BufferGrowth,
    #[sqlx(rename = "Playback floor")]
    PlaybackFloor,
    #[sqlx(rename = "Transcode floor")]
    TranscodeFloor,
    #[sqlx(rename = "Buffered playback")]
    BufferedPlayback,
}

/// What an estimate says about the connection's real speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bound {
    Measured,
    /// Playback kept up, so the connection may be far faster.
    AtLeast,
    /// Played from the buffer. The connection's speed is unknown.
    PlaybackOnly,
}

impl Signal {
    pub(crate) fn bound(self) -> Bound {
        match self {
            Self::PlaybackFloor | Self::TranscodeFloor => Bound::AtLeast,
            Self::BufferedPlayback | Self::ClientLimit => Bound::PlaybackOnly,
            Self::TestInterval
            | Self::TestSend
            | Self::ProxySend
            | Self::ClientTest
            | Self::BufferGrowth => Bound::Measured,
        }
    }
}

/// A transfer rate in bits per second, and its age in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct Rate {
    pub(crate) bps: i64,
    pub(crate) age: i64,
}

/// The best known rate of one connection of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Estimate {
    pub(crate) rate: Rate,
    pub(crate) signal: Signal,
}

/// One device of a user, with what its recent connections achieved.
#[derive(Debug)]
pub(crate) struct DeviceSpeeds {
    pub(crate) name: String,
    /// To Jellyswarrm. Applies to everything that is proxied.
    pub(crate) proxy: Option<Estimate>,
    /// Straight to a backend, while that backend was in redirect mode.
    pub(crate) direct: HashMap<ServerId, Estimate>,
}

/// One device's connection to Jellyswarrm. A speed test beats a proxied
/// stream, which may have been paced by the backend.
fn proxy_estimate(observations: &[Estimate]) -> Option<Estimate> {
    observations
        .iter()
        .filter_map(|estimate| {
            let priority = match estimate.signal {
                Signal::TestInterval => 0,
                Signal::TestSend => 1,
                Signal::ProxySend => 2,
                _ => return None,
            };
            Some(((priority, estimate.rate.age), *estimate))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, estimate)| estimate)
}

/// One device's connection to one backend. Steady playback only proves a lower
/// bound, so it matters without a measurement or once it exceeds an older one.
fn direct_estimate(observations: &[Estimate]) -> Option<Estimate> {
    let newest = |bound: Bound| {
        observations
            .iter()
            .filter(|estimate| match estimate.signal {
                Signal::ClientTest
                | Signal::BufferGrowth
                | Signal::PlaybackFloor
                | Signal::TranscodeFloor
                | Signal::BufferedPlayback => estimate.signal.bound() == bound,
                Signal::TestInterval
                | Signal::TestSend
                | Signal::ProxySend
                | Signal::ClientLimit => false,
            })
            .min_by_key(|estimate| estimate.rate.age)
            .copied()
    };
    match (newest(Bound::Measured), newest(Bound::AtLeast)) {
        (Some(speed), Some(floor))
            if floor.rate.age < speed.rate.age && floor.rate.bps > speed.rate.bps =>
        {
            Some(floor)
        }
        (Some(speed), _) => Some(speed),
        (None, floor) => floor.or_else(|| newest(Bound::PlaybackOnly)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(signal: Signal, bps: i64, age: i64) -> Estimate {
        Estimate {
            rate: Rate { bps, age },
            signal,
        }
    }

    #[test]
    fn a_speed_test_outranks_newer_proxied_streams() {
        let stream = seen(Signal::ProxySend, 9, 0);
        let send = seen(Signal::TestSend, 80, 10);
        let interval = seen(Signal::TestInterval, 42, 20);
        let limit = seen(Signal::ClientLimit, 30, 0);
        let direct = seen(Signal::BufferGrowth, 50, 0);
        assert_eq!(
            proxy_estimate(&[limit, stream, send, interval]),
            Some(interval)
        );
        assert_eq!(proxy_estimate(&[limit, stream, send]), Some(send));
        assert_eq!(
            proxy_estimate(&[stream, seen(Signal::ProxySend, 20, 5)]),
            Some(stream)
        );
        assert_eq!(proxy_estimate(&[limit, direct]), None);
    }

    #[test]
    fn steady_playback_only_raises_older_direct_measurements() {
        let speed = seen(Signal::BufferGrowth, 20, 60);
        let buffered = seen(Signal::BufferedPlayback, 99, 0);
        let faster = seen(Signal::PlaybackFloor, 30, 10);
        assert_eq!(direct_estimate(&[speed, faster, buffered]), Some(faster));
        for floor in [
            seen(Signal::PlaybackFloor, 10, 10),
            seen(Signal::TranscodeFloor, 30, 90),
        ] {
            assert_eq!(direct_estimate(&[floor, speed, buffered]), Some(speed));
            assert_eq!(direct_estimate(&[floor, buffered]), Some(floor));
        }
        assert_eq!(direct_estimate(&[buffered]), Some(buffered));
        let unrelated = [
            seen(Signal::ClientLimit, 1, 0),
            seen(Signal::TestSend, 1, 0),
        ];
        assert_eq!(direct_estimate(&unrelated), None);
    }
}
