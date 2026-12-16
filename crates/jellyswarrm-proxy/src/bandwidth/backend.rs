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
const SIZES: [u64; 2] = [1_000_000, 10_000_000];
const LONG_ENOUGH: Duration = Duration::from_millis(250);
const TIMEOUT: Duration = Duration::from_secs(10);

/// Test backends without a fresh estimate. Returns whether any test finished
/// within `wait`. Slower ones keep running and show up on a later refresh.
pub(crate) async fn refresh(state: &MediaServices, backends: &[Backend], wait: Duration) -> bool {
    let due: Vec<_> = backends
        .iter()
        .filter(|b| b.age.is_none_or(|age| age >= FRESH))
        // Claims the backend, so concurrent page views share one test.
        .filter(|b| {
            let claim = state.bandwidth.attempts.entry(b.id).or_insert(());
            claim.is_fresh()
        })
        .map(|b| b.id)
        .collect();
    if due.is_empty() {
        return false;
    }
    let state = state.clone();
    let tests = tokio::spawn(async move {
        // One at a time, or they would compete for Jellyswarrm's own connection.
        for id in due {
            if let Err(error) = test(&state, id).await {
                tracing::debug!(server_id = id, %error, "Backend speed test failed");
            }
        }
    });
    let _ = tokio::time::timeout(wait, tests).await;
    true
}

async fn test(state: &MediaServices, id: i64) -> anyhow::Result<()> {
    // Jellyfin requires a login here. Borrow the most recent one for the server.
    let Some((session, server)) = state.user_authorization.latest_session(id).await? else {
        anyhow::bail!("no signed-in user on this server");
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
    }
    Ok(())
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
        anyhow::ensure!(bytes <= size, "unexpected response size");
    }
    anyhow::ensure!(bytes == size, "unexpected response size");
    let elapsed = start.elapsed();
    let seconds = elapsed.as_secs_f64().max(0.001);
    Ok(((bytes as f64 * 8.0 / seconds) as i64, elapsed))
}
