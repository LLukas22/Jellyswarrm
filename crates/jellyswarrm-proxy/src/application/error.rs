//! Cause-preserving workflow errors. HTTP contracts remain endpoint-specific.

use std::{error::Error, fmt};

use hyper::StatusCode;

use crate::upstream::{delivery::DeliveryError, hls::HlsError, json::JsonTransportError};

/// Workflow context, not a response code. Endpoint adapters own its HTTP policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureStage {
    CallerAuthentication,
    CatalogEncoding,
    CatalogDeadline,
    NegotiationSelection,
    DeliverySelection,
    LiveBindingLookup,
    LiveSessionLookup,
    PlaybackCommit,
    ResourceLookup,
    HlsStatus,
    HlsTranslation,
    HlsDeadline,
}

/// Where and why a payload did not fit its typed model.
pub(crate) struct PayloadError {
    pub(crate) path: String,
    pub(crate) cause: serde_json::Error,
}

impl fmt::Display for PayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, redacted_json_error(&self.cause))
    }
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

pub(crate) enum ApplicationError {
    InvalidInput(&'static str),
    InvalidRequestJson(serde_json::Error),
    InvalidRouting(anyhow::Error),
    RequestBody(anyhow::Error),
    PlaylistResponse(crate::translation::response_processor::PlaylistResponseError),
    PlaybackResolution(super::playback::target::ResolutionError),
    TargetSelection(super::request::context::TargetError),
    At {
        stage: FailureStage,
        cause: Box<ApplicationError>,
    },
    AccessDenied,
    MissingIdentity(&'static str),
    UnavailableOwner,
    UpstreamTransport(reqwest::Error),
    UpstreamStatus(StatusCode),
    InvalidUpstreamJson(serde_json::Error),
    InvalidUpstreamPayload(&'static str),
    InvalidProcessedJson(PayloadError),
    Storage(sqlx::Error),
    Serialization(serde_json::Error),
    Internal(anyhow::Error),
    SourcesFailed(Vec<ApplicationError>),
    Shared(std::sync::Arc<ApplicationError>),
    IncompleteCatalog {
        reason: super::catalog::scan::PartialReason,
        cause: Option<Box<ApplicationError>>,
    },
}

impl ApplicationError {
    pub(crate) fn at(self, stage: FailureStage) -> Self {
        Self::At {
            stage,
            cause: Box::new(self),
        }
    }
    /// Configured-library fallback applies to source failures, not local denial.
    pub(crate) fn allows_detail_fallback(&self) -> bool {
        match self {
            Self::At { cause, .. } => cause.allows_detail_fallback(),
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

/// The cause chain for logs. `Display` hides causes because they may contain
/// credentials or private data, so only kinds known to be safe are spelled out.
pub(crate) fn diagnostic(error: &(dyn Error + 'static)) -> String {
    use crate::translation::ProcessingErrors;

    if let Some(error) = error.downcast_ref::<ApplicationError>() {
        return match error.source() {
            // Already describes its cause.
            Some(_) if matches!(error, ApplicationError::InvalidProcessedJson(_)) => {
                error.to_string()
            }
            Some(cause) => format!("{error}: {}", diagnostic(cause)),
            None => error.to_string(),
        };
    }
    if let Some(errors) = error.downcast_ref::<ProcessingErrors>() {
        let first = errors
            .causes
            .first()
            .map(|cause| diagnostic(cause.as_ref()));
        return format!(
            "{} field error(s), first: {}",
            errors.causes.len(),
            first.unwrap_or_default()
        );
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

impl From<crate::protocol::body::JsonBodyError> for ApplicationError {
    fn from(error: crate::protocol::body::JsonBodyError) -> Self {
        use crate::protocol::body::JsonBodyError;
        match error {
            JsonBodyError::InvalidInput(reason) => Self::InvalidInput(reason),
            JsonBodyError::Decode(error) => Self::InvalidRequestJson(error),
            JsonBodyError::Encode(error) => Self::Serialization(error),
            JsonBodyError::Header(error) => Self::Internal(error.into()),
        }
    }
}

/// Request construction failures are routing failures; storage causes stay internal.
impl From<crate::application::request::UpstreamBuildError> for ApplicationError {
    fn from(error: crate::application::request::UpstreamBuildError) -> Self {
        super::request::input::routing_error(error.0)
    }
}

impl From<JsonTransportError> for ApplicationError {
    fn from(error: JsonTransportError) -> Self {
        match error {
            JsonTransportError::Transport(error) => Self::UpstreamTransport(error),
            JsonTransportError::Status(status) => Self::UpstreamStatus(status),
            JsonTransportError::RequestBody(error) => error.into(),
        }
    }
}

/// Playlist and delivery failures gain workflow stage context.
impl From<HlsError> for ApplicationError {
    fn from(error: HlsError) -> Self {
        match error {
            HlsError::Status(status) => Self::UpstreamStatus(status).at(FailureStage::HlsStatus),
            HlsError::InvalidPayload(reason) => Self::InvalidUpstreamPayload(reason),
            HlsError::Transport(error) => Self::UpstreamTransport(error),
            HlsError::Encoding(error) => {
                Self::Internal(error.into()).at(FailureStage::HlsTranslation)
            }
            HlsError::Translation(error) => Self::Internal(error).at(FailureStage::HlsTranslation),
            HlsError::Deadline(error) => Self::Internal(error.into()).at(FailureStage::HlsDeadline),
        }
    }
}

impl From<DeliveryError> for ApplicationError {
    fn from(error: DeliveryError) -> Self {
        match error {
            DeliveryError::Transport(error) => Self::UpstreamTransport(error),
            DeliveryError::Header(error) => Self::Internal(error.into()),
            DeliveryError::Playlist(error) => error.into(),
        }
    }
}

impl From<crate::translation::ProcessingError> for ApplicationError {
    fn from(error: crate::translation::ProcessingError) -> Self {
        use crate::translation::ProcessingError;
        match error {
            ProcessingError::RequestBody(error) => super::request::input::request_body_error(error),
            ProcessingError::Response(error) => Self::Internal(error),
            ProcessingError::Playlist(error) => Self::PlaylistResponse(error),
            ProcessingError::JsonBody(error) => error.into(),
        }
    }
}

// Deliberately do not format causes: transport URLs, payload validation errors,
// and preparation errors may contain credentials or private upstream data.
impl fmt::Display for ApplicationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // These descriptions are static call-site labels, never request data.
        match self {
            Self::InvalidInput(reason) => return write!(f, "invalid operation input: {reason}"),
            Self::InvalidUpstreamPayload(reason) => {
                return write!(f, "invalid upstream payload: {reason}")
            }
            Self::MissingIdentity(identity) => {
                return write!(f, "missing operation identity: {identity}")
            }
            // Status codes carry no request data and identify the upstream failure.
            Self::UpstreamStatus(status) => {
                return write!(f, "upstream response failure: {status}")
            }
            // Field path and reason, without the payload's value.
            Self::InvalidProcessedJson(error) => {
                return write!(f, "invalid processed JSON at {error}")
            }
            _ => {}
        }
        f.write_str(match self {
            Self::InvalidInput(_) => "invalid operation input",
            Self::InvalidRequestJson(_) => "invalid request JSON",
            Self::InvalidRouting(_) => "invalid operation routing",
            Self::RequestBody(_) => "request body translation failed",
            Self::PlaylistResponse(_) => "playlist response translation failed",
            Self::PlaybackResolution(_) => "playback authority resolution failed",
            Self::TargetSelection(_) => "target selection failed",
            Self::At { .. } => "workflow stage failed",
            Self::AccessDenied => "access denied",
            Self::MissingIdentity(_) => "missing operation identity",
            Self::UnavailableOwner => "selected owner unavailable",
            Self::UpstreamTransport(_) => "upstream transport failure",
            Self::UpstreamStatus(_) => "upstream response failure",
            Self::InvalidUpstreamJson(_) => "invalid upstream JSON",
            Self::InvalidUpstreamPayload(_) => "invalid upstream payload",
            Self::InvalidProcessedJson(_) => "invalid processed JSON",
            Self::Storage(_) => "workflow storage failure",
            Self::Serialization(_) => "workflow serialization failure",
            Self::Internal(_) => "workflow preparation failure",
            Self::SourcesFailed(_) => "catalog sources failed",
            Self::Shared(_) => "shared catalog workflow failure",
            Self::IncompleteCatalog { .. } => "incomplete catalog inventory",
        })
    }
}

impl fmt::Debug for ApplicationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for ApplicationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::UpstreamTransport(error) => Some(error),
            Self::PlaybackResolution(error) => Some(error),
            Self::TargetSelection(error) => Some(error),
            Self::InvalidRequestJson(error)
            | Self::InvalidUpstreamJson(error)
            | Self::Serialization(error) => Some(error),
            Self::InvalidProcessedJson(error) => Some(&error.cause),
            Self::Storage(error) => Some(error),
            Self::Internal(error) | Self::InvalidRouting(error) => Some(error.as_ref()),
            Self::RequestBody(error) => Some(error.as_ref()),
            Self::PlaylistResponse(error) => Some(error),
            Self::At { cause, .. } => Some(cause.as_ref()),
            Self::SourcesFailed(causes) => causes.first().map(|cause| cause as _),
            Self::Shared(cause) => Some(cause.as_ref()),
            Self::IncompleteCatalog { cause, .. } => cause.as_deref().map(|cause| cause as _),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_status_failures_report_the_status_code() {
        let transport = JsonTransportError::Status(StatusCode::UNAUTHORIZED);
        assert_eq!(
            format!("{transport:?}"),
            "upstream response failure: 401 Unauthorized"
        );
        assert_eq!(
            format!("{:?}", ApplicationError::from(transport)),
            "upstream response failure: 401 Unauthorized"
        );
    }

    #[test]
    fn processor_conversion_classifies_body_failures_without_losing_storage_causes() {
        use crate::translation::{ProcessingError, ProcessingErrors};
        for storage_failed in [false, true] {
            let mut causes = vec![anyhow::anyhow!("invalid selection")];
            if storage_failed {
                causes.push(anyhow::Error::new(sqlx::Error::PoolClosed).context("body field"));
            }
            let error = ApplicationError::from(ProcessingError::RequestBody(
                ProcessingErrors { causes }.into(),
            ));
            assert_eq!(
                matches!(error, ApplicationError::Internal(_)),
                storage_failed
            );
            assert_eq!(
                matches!(error, ApplicationError::RequestBody(_)),
                !storage_failed
            );
            let cause = error
                .source()
                .unwrap()
                .downcast_ref::<ProcessingErrors>()
                .unwrap();
            assert_eq!(
                ProcessingErrors::contains_cause::<sqlx::Error>(cause),
                storage_failed
            );
        }
    }

    #[test]
    fn outgoing_json_conversion_preserves_request_and_encoding_causes() {
        use crate::protocol::body::JsonBodyError;
        let json_error = || serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        for (body_error, decoding) in [
            (JsonBodyError::Decode(json_error()), true),
            (JsonBodyError::Encode(json_error()), false),
        ] {
            let error = ApplicationError::from(body_error);
            assert_eq!(
                matches!(error, ApplicationError::InvalidRequestJson(_)),
                decoding
            );
            assert_eq!(
                matches!(error, ApplicationError::Serialization(_)),
                !decoding
            );
            assert!(error.source().unwrap().is::<serde_json::Error>());
        }
    }

    #[test]
    fn endpoint_contract_retains_typed_cause_without_reclassifying_upstream_denial() {
        let error =
            ApplicationError::Storage(sqlx::Error::RowNotFound).at(FailureStage::HlsTranslation);
        assert!(!error.allows_detail_fallback());
        let wrapped = error
            .source()
            .unwrap()
            .downcast_ref::<ApplicationError>()
            .unwrap();
        assert!(matches!(wrapped, ApplicationError::Storage(_)));
        assert!(wrapped.source().unwrap().is::<sqlx::Error>());
        let upstream = ApplicationError::UpstreamStatus(StatusCode::FORBIDDEN)
            .at(FailureStage::PlaybackCommit);
        assert!(upstream.allows_detail_fallback());
        assert!(matches!(
            upstream
                .source()
                .unwrap()
                .downcast_ref::<ApplicationError>(),
            Some(ApplicationError::UpstreamStatus(StatusCode::FORBIDDEN))
        ));
        assert!(!matches!(
            upstream
                .source()
                .unwrap()
                .downcast_ref::<ApplicationError>(),
            Some(ApplicationError::AccessDenied)
        ));
    }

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
        use crate::application::catalog::scan::PartialReason;
        use ApplicationError::{IncompleteCatalog, Shared, SourcesFailed, UpstreamStatus};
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
                SourcesFailed(vec![rejected(), ApplicationError::UnavailableOwner]),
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

    #[test]
    fn diagnostics_spell_out_safe_causes_and_withhold_the_rest() {
        use crate::translation::ProcessingErrors;
        let storage = || anyhow::Error::new(sqlx::Error::PoolClosed).context("private context");
        let json = serde_json::from_value::<i32>("private".into()).unwrap_err();
        for (error, expected) in [
            (
                ApplicationError::Storage(sqlx::Error::PoolClosed).at(FailureStage::PlaybackCommit),
                format!(
                    "workflow stage failed: workflow storage failure: {}",
                    sqlx::Error::PoolClosed
                ),
            ),
            (
                ApplicationError::Internal(
                    ProcessingErrors {
                        causes: vec![storage(), storage()],
                    }
                    .into(),
                ),
                format!(
                    "workflow preparation failure: 2 field error(s), first: {}",
                    sqlx::Error::PoolClosed
                ),
            ),
            (
                ApplicationError::Serialization(json),
                "workflow serialization failure: invalid type: string \"…\", expected i32".into(),
            ),
            (
                ApplicationError::Internal(anyhow::anyhow!("private detail")),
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

    #[test]
    fn routing_cause_is_preserved_without_exposing_request_details() {
        let error = ApplicationError::InvalidRouting(anyhow::Error::new(std::io::Error::other(
            "private routing context",
        )));
        assert!(!error.allows_detail_fallback());
        assert!(error.source().unwrap().is::<std::io::Error>());
        assert!(!format!("{error:?}").contains("private"));
    }

    #[tokio::test(start_paused = true)]
    async fn playlist_conversion_retains_stage_and_original_causes() {
        let encoding = String::from_utf8(vec![0xff]).unwrap_err();
        let elapsed = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        for (error, deadline) in [
            (HlsError::Encoding(encoding), false),
            (HlsError::Deadline(elapsed), true),
        ] {
            let error = ApplicationError::from(DeliveryError::Playlist(error));
            assert!(
                matches!(
                    &error,
                    ApplicationError::At {
                        stage: FailureStage::HlsDeadline,
                        ..
                    }
                ) == deadline
            );
            assert!(
                matches!(
                    &error,
                    ApplicationError::At {
                        stage: FailureStage::HlsTranslation,
                        ..
                    }
                ) != deadline
            );
            let cause = error.source().unwrap().source().unwrap();
            assert_eq!(cause.is::<tokio::time::error::Elapsed>(), deadline);
            assert_eq!(cause.is::<std::string::FromUtf8Error>(), !deadline);
        }
        let error = ApplicationError::from(DeliveryError::Playlist(HlsError::Translation(
            anyhow::Error::new(sqlx::Error::PoolClosed),
        )));
        assert!(matches!(
            &error,
            ApplicationError::At {
                stage: FailureStage::HlsTranslation,
                ..
            }
        ));
        assert!(error
            .source()
            .unwrap()
            .source()
            .unwrap()
            .is::<sqlx::Error>());
    }
}
