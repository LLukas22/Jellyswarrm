//! Everything that can go wrong with a request. `response.rs` picks the status.
//!
//! `Display` never prints a cause: transport URLs, payloads and preparation
//! errors may contain credentials or private data. Logs use [`diagnostic`].
use std::error::Error;

use hyper::StatusCode;

use crate::client_sessions::connections::SendError;

/// Labels are fixed texts from the place that failed, never request data.
#[derive(thiserror::Error)]
pub(crate) enum ApplicationError {
    // The request is wrong.
    #[error("invalid input: {0}")]
    InvalidInput(&'static str),
    /// Like `InvalidInput`, but the client gets the text.
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("invalid request")]
    InvalidRequest(#[source] anyhow::Error),
    #[error("invalid request JSON")]
    InvalidRequestJson(#[source] serde_json::Error),
    #[error("not signed in: {0}")]
    Unauthenticated(&'static str),
    #[error("access denied")]
    AccessDenied,
    #[error("not found: {0}")]
    NotFound(&'static str),
    #[error("conflict: {0}")]
    Conflict(&'static str),

    // A backend or player failed.
    /// It is the right one, but offline or not usable by the caller right now.
    #[error("selected backend unavailable")]
    Unavailable,
    /// Work ahead of any request gives up rather than ask a backend.
    #[error("not in the library index")]
    NotIndexed,
    #[error("upstream transport failure")]
    UpstreamTransport(#[source] reqwest::Error),
    #[error("upstream answered {0}")]
    UpstreamStatus(StatusCode),
    #[error("invalid upstream JSON")]
    InvalidUpstreamJson(#[source] serde_json::Error),
    #[error("invalid upstream payload: {0}")]
    InvalidUpstreamPayload(&'static str),
    #[error("invalid upstream playlist")]
    InvalidPlaylist(#[source] anyhow::Error),
    #[error("deadline exceeded")]
    Deadline(#[from] tokio::time::error::Elapsed),
    #[error("catalog sources failed")]
    SourcesFailed(Vec<ApplicationError>),
    #[error("incomplete catalog inventory")]
    IncompleteCatalog {
        reason: crate::indexer::scan::PartialReason,
        #[source]
        cause: Option<Box<ApplicationError>>,
    },
    #[error("shared catalog workflow failure")]
    Shared(#[source] std::sync::Arc<ApplicationError>),

    // The proxy failed.
    #[error("missing operation identity: {0}")]
    MissingIdentity(&'static str),
    #[error("invalid processed JSON at {path}")]
    InvalidProcessedJson {
        path: String,
        #[source]
        cause: serde_json::Error,
    },
    #[error("workflow storage failure")]
    Storage(#[from] sqlx::Error),
    #[error("workflow serialization failure")]
    Serialization(#[source] serde_json::Error),
    #[error("workflow preparation failure")]
    Internal(#[source] anyhow::Error),
}

crate::domain::debug_as_display!(ApplicationError);

impl ApplicationError {
    pub(crate) fn invalid(error: impl Into<anyhow::Error>) -> Self {
        Self::InvalidRequest(error.into())
    }

    pub(crate) fn internal(error: impl Into<anyhow::Error>) -> Self {
        Self::Internal(error.into())
    }

    /// The URL can carry credentials, so the error must not keep it.
    pub(crate) fn transport(error: reqwest::Error) -> Self {
        Self::UpstreamTransport(error.without_url())
    }

    /// Whether there was no connection. A server that takes too long to answer one
    /// request can still answer others.
    pub(crate) fn is_unreachable(&self) -> bool {
        match self {
            Self::UpstreamTransport(error) => error.is_connect() || !error.is_timeout(),
            _ => false,
        }
    }

    /// Whether the server took too long, also for a part of the result.
    pub(crate) fn is_timeout(&self) -> bool {
        match self {
            Self::Deadline(_) => true,
            Self::UpstreamTransport(error) => error.is_timeout(),
            Self::IncompleteCatalog { cause, .. } => cause.as_deref().is_some_and(Self::is_timeout),
            _ => false,
        }
    }

    /// Configured-library fallback applies to source failures, not local denial.
    pub(crate) fn allows_detail_fallback(&self) -> bool {
        match self {
            Self::Shared(cause) => cause.allows_detail_fallback(),
            Self::UpstreamTransport(_)
            | Self::InvalidUpstreamJson(_)
            | Self::InvalidUpstreamPayload(_) => true,
            Self::UpstreamStatus(status) => {
                matches!(
                    *status,
                    StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND
                ) || status.is_server_error()
            }
            _ => false,
        }
    }

    /// Every source that was asked answered 401, also inside shared or partial results.
    pub(crate) fn is_rejected_login(&self) -> bool {
        match self {
            Self::UpstreamStatus(status) => *status == StatusCode::UNAUTHORIZED,
            Self::SourcesFailed(causes) => {
                !causes.is_empty() && causes.iter().all(Self::is_rejected_login)
            }
            Self::Shared(cause) => cause.is_rejected_login(),
            Self::IncompleteCatalog { cause, .. } => {
                cause.as_deref().is_some_and(Self::is_rejected_login)
            }
            _ => false,
        }
    }
}

/// The cause chain for logs. Only kinds known to be safe are spelled out.
pub(crate) fn diagnostic(error: &(dyn Error + 'static)) -> String {
    if let Some(error) = error.downcast_ref::<ApplicationError>() {
        // `source()` of these is an `Arc` or `Box`, which would not be recognized.
        let nested = match error {
            ApplicationError::SourcesFailed(causes) => causes.first(),
            ApplicationError::Shared(cause) => Some(&**cause),
            ApplicationError::IncompleteCatalog { cause, .. } => cause.as_deref(),
            _ => None,
        };
        let cause = nested.map(|cause| cause as _).or_else(|| error.source());
        return match cause {
            Some(cause) => format!("{error}: {}", diagnostic(cause)),
            None => error.to_string(),
        };
    }
    if let Some(error) = error.downcast_ref::<serde_json::Error>() {
        return redacted_json_error(error);
    }
    if let Some(error) = error.downcast_ref::<sqlx::Error>() {
        return error.to_string();
    }
    error
        .source()
        .map_or_else(|| "cause withheld".to_owned(), diagnostic)
}

/// Serde quotes the offending string ("invalid type: string \"…\""). Field names
/// and expected types are enough to diagnose a mismatch, so drop the value.
fn redacted_json_error(error: &serde_json::Error) -> String {
    let message = error.to_string();
    match (message.find('"'), message.rfind('"')) {
        (Some(start), Some(end)) if start < end => {
            format!("{}…{}", &message[..=start], &message[end..])
        }
        _ => message,
    }
}

impl From<SendError> for ApplicationError {
    fn from(error: SendError) -> Self {
        match error {
            SendError::Encoding(error) => Self::Serialization(error),
            SendError::Disconnected => Self::Conflict("player is not connected"),
            SendError::Backpressure => Self::Unavailable,
        }
    }
}

impl From<jellyswarrm_catalog::CatalogError> for ApplicationError {
    fn from(error: jellyswarrm_catalog::CatalogError) -> Self {
        use jellyswarrm_catalog::CatalogError;
        match error {
            CatalogError::Serialization(error) => Self::Serialization(error),
            CatalogError::InvalidListing(_) => Self::internal(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_forbidden_and_local_denial_have_distinct_fallback_policy() {
        let upstream = ApplicationError::UpstreamStatus(StatusCode::FORBIDDEN);
        let local = ApplicationError::AccessDenied;
        assert!(upstream.allows_detail_fallback());
        assert!(!local.allows_detail_fallback());
        assert!(ApplicationError::UpstreamStatus(StatusCode::UNAUTHORIZED).allows_detail_fallback());
    }

    #[test]
    fn only_sources_that_all_answered_unauthorized_count_as_a_rejected_login() {
        use crate::indexer::scan::PartialReason;
        use ApplicationError::IncompleteCatalog;
        use ApplicationError::Shared;
        use ApplicationError::SourcesFailed;
        use ApplicationError::UpstreamStatus;
        let rejected = || UpstreamStatus(StatusCode::UNAUTHORIZED);
        let partial = |cause: Option<ApplicationError>| IncompleteCatalog {
            reason: PartialReason::Failed,
            cause: cause.map(Box::new),
        };
        for (error, expected) in [
            (SourcesFailed(vec![rejected()]), true),
            (
                SourcesFailed(vec![
                    SourcesFailed(vec![rejected()]),
                    Shared(rejected().into()),
                    partial(Some(rejected())),
                ]),
                true,
            ),
            (partial(Some(SourcesFailed(vec![rejected()]))), true),
            (SourcesFailed(vec![]), false),
            (
                SourcesFailed(vec![rejected(), SourcesFailed(vec![])]),
                false,
            ),
            (SourcesFailed(vec![rejected(), partial(None)]), false),
            (
                SourcesFailed(vec![
                    rejected(),
                    UpstreamStatus(StatusCode::SERVICE_UNAVAILABLE),
                ]),
                false,
            ),
            (
                SourcesFailed(vec![rejected(), ApplicationError::Unavailable]),
                false,
            ),
        ] {
            assert_eq!(error.is_rejected_login(), expected);
        }
    }

    #[test]
    fn storage_and_preparation_causes_are_preserved() {
        let storage = ApplicationError::Storage(sqlx::Error::RowNotFound);
        assert!(storage.source().unwrap().is::<sqlx::Error>());
        let preparation = ApplicationError::Internal(anyhow::Error::new(std::io::Error::other(
            "private preparation detail",
        )));
        assert!(preparation.source().unwrap().is::<std::io::Error>());
        assert!(!format!("{preparation:?}").contains("private"));
    }

    #[tokio::test]
    async fn a_slow_server_is_not_an_unreachable_one() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let get = || async {
            let request = reqwest::Client::new().get(&url);
            let request = request.timeout(std::time::Duration::from_millis(100));
            ApplicationError::transport(request.send().await.unwrap_err())
        };
        // It takes the connection and never answers.
        assert!(!get().await.is_unreachable());
        drop(listener);
        assert!(get().await.is_unreachable());
    }

    #[test]
    fn diagnostics_spell_out_safe_causes_and_withhold_the_rest() {
        let json = || serde_json::from_value::<i32>("private".into()).unwrap_err();
        let storage = || ApplicationError::Storage(sqlx::Error::PoolClosed);
        for (error, expected) in [
            (
                ApplicationError::SourcesFailed(vec![ApplicationError::Shared(
                    ApplicationError::IncompleteCatalog {
                        reason: crate::indexer::scan::PartialReason::Failed,
                        cause: Some(Box::new(storage())),
                    }
                    .into(),
                )]),
                format!(
                    "catalog sources failed: shared catalog workflow failure: \
                     incomplete catalog inventory: workflow storage failure: {}",
                    sqlx::Error::PoolClosed
                ),
            ),
            (
                ApplicationError::InvalidProcessedJson {
                    path: "Items[0].Id".into(),
                    cause: json(),
                },
                "invalid processed JSON at Items[0].Id: invalid type: string \"…\", expected i32"
                    .into(),
            ),
            (
                ApplicationError::internal(anyhow::anyhow!("private detail")),
                "workflow preparation failure: cause withheld".into(),
            ),
            (
                ApplicationError::MissingIdentity("base media mapping"),
                "missing operation identity: base media mapping".into(),
            ),
        ] {
            assert_eq!(diagnostic(&error), expected);
        }
    }
}
