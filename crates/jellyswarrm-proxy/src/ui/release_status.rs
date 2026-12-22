//! Whether a newer release of Jellyswarrm exists, as GitHub reports it.
use std::{sync::LazyLock, time::Duration};

use anyhow::Context;
use askama::Template;
use axum::{extract::State, response::Response};
use moka::future::Cache;
use reqwest::header::{ACCEPT, USER_AGENT};

use crate::ui::{render, state::ManagementState};

const LATEST_RELEASE: &str = "https://api.github.com/repos/LLukas22/Jellyswarrm/releases/latest";

/// The last answer, also a failed one.
static STATUS: LazyLock<Cache<(), ReleaseStatus>> = LazyLock::new(|| {
    Cache::builder()
        .time_to_live(Duration::from_secs(3 * 60 * 60))
        .build()
});

#[derive(Debug, Clone, Template)]
#[template(path = "components/release_status.html")]
struct ReleaseStatus {
    css_variant: &'static str,
    icon_class: &'static str,
    label: String,
    title: String,
}

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
}

pub(crate) async fn jellyswarrm_release_status(State(state): State<ManagementState>) -> Response {
    let status = STATUS.get_with((), async {
        let latest = latest_release(&state.reqwest_client).await;
        latest.map_or_else(
            |error| {
                tracing::warn!("Failed to check the latest Jellyswarrm release: {error:#}");
                ReleaseStatus::unknown()
            },
            |tag| ReleaseStatus::of(env!("CARGO_PKG_VERSION"), &tag),
        )
    });
    render(status.await)
}

async fn latest_release(client: &reqwest::Client) -> anyhow::Result<String> {
    let response = client
        .get(LATEST_RELEASE)
        .header(ACCEPT, "application/vnd.github+json")
        .header(
            USER_AGENT,
            concat!("jellyswarrm-proxy/", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await?
        .error_for_status()?;
    let release: Release = response.json().await.context("invalid answer")?;
    Ok(release.tag_name.trim().to_owned())
}

impl ReleaseStatus {
    fn of(current: &str, latest_tag: &str) -> Self {
        match (version(current), version(latest_tag)) {
            (Some(current), Some(latest)) if current < latest => Self {
                css_variant: "update",
                icon_class: "fas fa-circle-up",
                label: format!("{latest_tag} available"),
                title: format!("New release available: {latest_tag}"),
            },
            (Some(_), Some(_)) => Self {
                css_variant: "latest",
                icon_class: "fas fa-circle-check",
                label: "Latest".into(),
                title: format!("Running latest release ({latest_tag})"),
            },
            _ => Self::unknown(),
        }
    }

    fn unknown() -> Self {
        Self {
            css_variant: "unknown",
            icon_class: "fas fa-triangle-exclamation",
            label: "Status unavailable".into(),
            title: "Unable to check latest release".into(),
        }
    }
}

/// Major, minor and patch of a tag like `v1.2.3-rc.1`.
fn version(tag: &str) -> Option<[u32; 3]> {
    let numbers = tag
        .trim_start_matches(['v', 'V'])
        .split(['+', '-'])
        .next()?;
    let mut parts = numbers.split('.').map(|part| part.parse().unwrap_or(0));
    (!numbers.is_empty()).then(|| std::array::from_fn(|_| parts.next().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_by_number_and_unknown_ones_are_not_judged() {
        for (current, latest, expected) in [
            ("0.9.0", "v0.10.0", "update"),
            ("1.2", "v1.2.0", "latest"),
            ("1.2.1", "V1.2.0+build", "latest"),
            ("1.2.0", "v1.2.0-rc.1", "latest"),
            ("1.2.0", "", "unknown"),
            ("1.2.0", "v", "unknown"),
        ] {
            let status = ReleaseStatus::of(current, latest);
            assert_eq!(status.css_variant, expected, "{current} {latest}");
        }
    }
}
