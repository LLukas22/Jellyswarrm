//! Short speed test between Jellyswarrm and its backends. Proxied streams are
//! timed as they pass. This covers idle and redirect-only backends.
use super::{Backend, Observation};
use crate::{
    application::media_services::MediaServices, protocol::url::join_server_url, servers::Server,
};
use reqwest::header::AUTHORIZATION;
use std::time::{Duration, Instant};

/// Reuse any estimate younger than this.
const FRESH: i64 = 15 * 60;
/// The small download settles slow links. Only fast ones need the larger.
const SIZES: [u64; 2] = [500_000, 4_000_000];
const LONG_ENOUGH: Duration = Duration::from_millis(250);
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(crate) enum Probe {
    Running,
    NoSession,
    Failed,
    Complete,
}

/// Snapshot the state before starting downloads so the first render always
/// requests a follow-up, even if a download finishes during rendering.
pub(crate) fn refresh(state: &MediaServices, backends: &[Backend]) -> Vec<Probe> {
    let mut due = Vec::new();
    let mut probes = Vec::with_capacity(backends.len());
    for backend in backends {
        if backend.age.is_some_and(|age| age < FRESH) {
            probes.push(Probe::Complete);
            continue;
        }
        let claim = state
            .bandwidth
            .attempts
            .entry(backend.id)
            .or_insert(Probe::Running);
        if claim.is_fresh() {
            due.push(backend.id);
        }
        probes.push(*claim.value());
    }
    if !due.is_empty() {
        let state = state.clone();
        tokio::spawn(async move {
            // Avoid competing for Jellyswarrm's own connection.
            for id in due {
                let result = test(&state, id).await.unwrap_or_else(|error| {
                    tracing::debug!(server_id = id, %error, "Backend speed test failed");
                    Probe::Failed
                });
                state.bandwidth.attempts.insert(id, result);
            }
        });
    }
    probes
}

async fn test(state: &MediaServices, id: i64) -> anyhow::Result<Probe> {
    // Jellyfin requires a login here. Borrow the most recent one for the server.
    let Some((session, server)) = state.user_authorization.latest_session(id).await? else {
        return Ok(Probe::NoSession);
    };
    let auth = session.to_authorization().to_header_value();
    let mut bps = None;
    for size in SIZES {
        let Ok((rate, elapsed)) = download(state, &server, &auth, size).await.inspect_err(
            |error| tracing::debug!(server = %server.name, size, %error, "Backend speed test failed"),
        ) else {
            break;
        };
        bps = Some(rate);
        if elapsed >= LONG_ENOUGH {
            break;
        }
    }
    if let Some(bps) = bps {
        let observation = Observation::Backend { server: id, bps };
        observation.save(&state.bandwidth.pool).await?;
        Ok(Probe::Complete)
    } else {
        Ok(Probe::Failed)
    }
}

async fn download(
    state: &MediaServices,
    server: &Server,
    auth: &str,
    size: u64,
) -> anyhow::Result<(i64, Duration)> {
    let mut url = join_server_url(&server.url, "/Playback/BitrateTest");
    url.set_query(Some(&format!("Size={size}")));
    // This client never negotiates compression, so bytes match the wire.
    let mut response = state
        .streaming_reqwest_client
        .get(url)
        .header(AUTHORIZATION, auth)
        .timeout(TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    let start = Instant::now();
    let mut bytes = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        bytes += chunk.len() as u64;
        // Jellyfin can round up to a full buffer. Stop at the first chunk
        // crossing the target and time the bytes actually delivered.
        if bytes >= size || (bytes >= 128_000 && start.elapsed() >= LONG_ENOUGH) {
            break;
        }
    }
    anyhow::ensure!(
        bytes >= size || (bytes >= 128_000 && start.elapsed() >= LONG_ENOUGH),
        "expected {size} bytes, received {bytes}"
    );
    let elapsed = start.elapsed();
    let seconds = elapsed.as_secs_f64().max(0.001);
    Ok(((bytes as f64 * 8.0 / seconds) as i64, elapsed))
}
