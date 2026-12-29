//! Present backend registry health and availability to the management UI.
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use jellyswarrm_media::ServerId;

use crate::{
    indexer::Announcements,
    servers::storage::ServerHealthStatus,
    ui::{
        auth::{AuthenticatedUser, UserRole},
        render,
        state::ManagementState,
        user::require_server,
        UiResult,
    },
};

#[derive(Template)]
#[template(path = "admin/server_status.html")]
pub(crate) struct ServerStatusTemplate {
    online: bool,
    /// The version, or why the server is offline.
    detail: String,
    /// Only administrators see details of the connection.
    is_admin: bool,
    /// Set while the server is online and in use.
    announcements: Option<Announcements>,
}

/// Check server status
pub(crate) async fn check_server_status(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(server_id): Path<ServerId>,
) -> UiResult {
    require_server(&state, server_id).await?;
    let is_admin = user.role == UserRole::Admin;
    let (online, detail) = match state.server_storage.server_status(server_id).await {
        ServerHealthStatus::Healthy(info) => {
            let version = info.version.map(|version| format!("Jellyfin {version}"));
            (
                true,
                version.unwrap_or_else(|| "Server is responding".into()),
            )
        }
        ServerHealthStatus::Unhealthy(error) => (false, error),
    };
    let announcements = (online && is_admin).then(|| state.indexer.announcements(server_id));
    let template = ServerStatusTemplate {
        online,
        detail,
        is_admin,
        announcements: announcements.flatten(),
    };
    Ok(render(template))
}

/// Roughly, for example "5 minutes".
fn interval(every: &Duration) -> String {
    let (count, unit) = match every.as_secs() {
        seconds if seconds >= 3600 => (seconds / 3600, "hour"),
        seconds if seconds == 60 || seconds >= 120 => (seconds / 60, "minute"),
        seconds => (seconds, "second"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(online: bool, is_admin: bool, announcements: Option<Announcements>) -> String {
        let template = ServerStatusTemplate {
            online,
            detail: "Some detail".into(),
            is_admin,
            announcements,
        };
        template.render().unwrap()
    }

    #[test]
    fn administrators_see_how_changes_arrive_and_why_not() {
        let status = |announcements| status(true, true, announcements);
        assert!(status(Some(Announcements::Heard)).contains("WebSocket connected"));
        assert!(status(Some(Announcements::Connecting)).contains("Connecting"));
        let polled = status(Some(Announcements::Polled {
            reason: "No answer".into(),
            every: Duration::from_secs(300),
            checked: Some(Duration::from_secs(130)),
        }));
        for part in ["No answer.", "every 5 minutes", "Last check: 2 minutes ago"] {
            assert!(polled.contains(part), "{polled}");
        }
        assert!(status(None).contains("Nobody uses this server yet"));
    }

    #[test]
    fn only_administrators_read_why_a_server_is_offline() {
        assert!(status(false, true, None).contains("Some detail"));
        assert!(!status(false, false, None).contains("Some detail"));
    }

    #[test]
    fn intervals_are_readable() {
        let interval = |seconds| interval(&Duration::from_secs(seconds));
        assert_eq!(interval(300), "5 minutes");
        assert_eq!(interval(60), "1 minute");
        assert_eq!(interval(90), "90 seconds");
        assert_eq!(interval(2 * 3600), "2 hours");
    }
}
