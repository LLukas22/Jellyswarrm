//! Time transfers as they pass through Jellyswarrm.
use super::{BandwidthService, Signal};
use crate::{auth::service::AuthorizationSession, domain::user_id::UserId, servers::Server};
use futures_util::{stream, Stream, StreamExt};
use hyper::body::Bytes;
use moka::sync::Cache;
use std::{
    convert::Infallible,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

/// Long transfers report once per interval.
const INTERVAL: Duration = Duration::from_secs(5);

/// Too little data or time says more about buffers than about the connection.
fn rate(bytes: usize, elapsed: Duration) -> Option<i64> {
    (bytes >= 1_000_000 && elapsed >= Duration::from_millis(100))
        .then(|| (bytes as f64 * 8.0 / elapsed.as_secs_f64()) as i64)
}

/// The last speed test reply of each device, until its next request.
pub(super) type ClientTests = Cache<(UserId, String), ClientTest>;

#[derive(Clone)]
pub(super) struct ClientTest {
    next_size: u64,
    bytes: usize,
    start: Instant,
}

pub(super) fn client_tests() -> ClientTests {
    Cache::builder()
        .max_capacity(4096)
        .time_to_live(INTERVAL)
        .build()
}

impl BandwidthService {
    /// Call when a speed test request arrives. Jellyfin Web waits for each
    /// reply before requesting the next larger size. Unlike the time it took
    /// to send the previous reply, the interval includes draining it.
    pub(crate) fn test_requested(&self, session: &AuthorizationSession, size: Option<u64>) {
        let key = (session.user_id.clone(), session.device.device_id.clone());
        let Some(previous) = self.tests.remove(&key) else {
            return;
        };
        let elapsed = previous.start.elapsed().as_secs_f64();
        if size == Some(previous.next_size) && elapsed >= 0.001 {
            let bps = (previous.bytes as f64 * 8.0 / elapsed) as i64;
            self.record(session, None, Signal::TestInterval, bps);
        }
    }

    /// Times the reply to a client's speed test for `size` bytes.
    pub(crate) fn test_reply(
        self: &Arc<Self>,
        session: AuthorizationSession,
        size: Option<u64>,
        mut body: Bytes,
    ) -> impl Stream<Item = Result<Bytes, Infallible>> {
        let (service, start, bytes) = (self.clone(), Instant::now(), body.len());
        // Match the sequence by requested size. Jellyfin can pad its replies.
        let next_size = match size {
            Some(500_000) => Some(1_000_000),
            Some(1_000_000) => Some(3_000_000),
            _ => None,
        };
        if let Some(next_size) = next_size {
            let key = (session.user_id.clone(), session.device.device_id.clone());
            let test = ClientTest {
                next_size,
                bytes,
                start,
            };
            self.tests.insert(key, test);
        }
        // Small slices make the timing follow the client's reads.
        stream::poll_fn(move |_| {
            let chunk = body.split_to(body.len().min(65536));
            if chunk.is_empty() {
                return Poll::Ready(None);
            }
            if body.is_empty() {
                if let Some(bps) = rate(bytes, start.elapsed()) {
                    service.record(&session, None, Signal::TestSend, bps);
                }
            }
            Poll::Ready(Some(Ok(chunk)))
        })
    }

    /// Passes a proxied body through unchanged while timing both of its legs.
    /// `length` is the announced size, if any.
    pub(crate) fn metered<E>(
        self: &Arc<Self>,
        session: &AuthorizationSession,
        server: &Server,
        length: Option<usize>,
        mut body: impl Stream<Item = Result<Bytes, E>> + Unpin,
    ) -> impl Stream<Item = Result<Bytes, E>> {
        let (service, session, server) = (self.clone(), session.clone(), server.clone());
        let mut remaining = length;
        let (mut start, mut bytes) = (Instant::now(), 0);
        // Time between yielding a chunk and the next poll is spent waiting for
        // the client. Pending polls wait for the backend.
        let (mut yielded, mut waited) = (Some(start), Duration::ZERO);
        stream::poll_fn(move |cx| {
            if let Some(at) = yielded.take() {
                waited += at.elapsed();
            }
            let next = body.poll_next_unpin(cx);
            let last = match &next {
                Poll::Ready(Some(Ok(chunk))) => {
                    bytes += chunk.len();
                    remaining = remaining.and_then(|left| left.checked_sub(chunk.len()));
                    yielded = Some(Instant::now());
                    remaining == Some(0)
                }
                Poll::Ready(None) => remaining.is_none(),
                _ => return next,
            };
            let elapsed = start.elapsed();
            // Slow links need longer than one interval to become measurable.
            let measured = rate(bytes, elapsed).filter(|_| last || elapsed >= INTERVAL);
            if let Some(bps) = measured {
                service.record(&session, Some(&server), Signal::ProxySend, bps);
                // A slow client can stop the proxy from reading. That is not
                // the backend's speed.
                if waited <= elapsed / 5 {
                    service.record_backend(server.id, bps);
                }
                (start, bytes, waited) = (Instant::now(), 0, Duration::ZERO);
            }
            next
        })
    }
}
