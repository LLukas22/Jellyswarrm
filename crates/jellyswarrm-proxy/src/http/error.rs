//! Map application errors and their workflow stage to HTTP status codes.
use crate::{
    application::{
        error::{diagnostic, ApplicationError, FailureStage},
        playback::target::ResolutionError,
        request::context::TargetError,
    },
    translation::{
        response_processor::PlaylistResponseError, MixedServerSelection, ProcessingErrors,
        UserIdError,
    },
};
use axum::response::{IntoResponse, Response};
use hyper::StatusCode;

/// Handlers return `ApplicationError` directly. The client sees the status code
/// and, for a few typed input failures, an actionable message.
impl IntoResponse for ApplicationError {
    fn into_response(self) -> Response {
        let status = status(&self);
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            // A local failure: the client gets no details, so the log has to have them.
            tracing::error!(cause = %diagnostic(&self), "Request failed");
        } else if status.is_server_error() {
            // An upstream timeout, an offline owner or an unreachable backend:
            // without this the access log shows only the status code.
            tracing::warn!(%status, cause = %failure_summary(&self), "Request failed");
        }
        match client_message(&self) {
            Some(message) => (status, message).into_response(),
            None => status.into_response(),
        }
    }
}

/// Only typed, client-actionable causes produce a message; database and
/// transport details stay in logs.
pub(crate) fn client_message(error: &ApplicationError) -> Option<&'static str> {
    let cause: &(dyn std::error::Error + 'static) = match error {
        ApplicationError::InvalidRouting(cause) | ApplicationError::RequestBody(cause) => {
            cause.as_ref()
        }
        ApplicationError::At { cause, .. } => return client_message(cause),
        ApplicationError::Shared(cause) => return client_message(cause),
        _ => return None,
    };
    for selection in [
        MixedServerSelection::Playlist,
        MixedServerSelection::Collection,
    ] {
        if ProcessingErrors::any_cause::<MixedServerSelection>(cause, &|found| *found == selection)
        {
            return Some(selection.message());
        }
    }
    ProcessingErrors::any_cause::<UserIdError>(cause, &|found| {
        matches!(found, UserIdError::MissingMapping)
    })
    .then_some(UserIdError::MISSING_MAPPING_MESSAGE)
}

/// A log-safe description of why a request failed: stage and cause names,
/// status codes and transport kinds, never URLs, tokens or request data.
pub(crate) fn failure_summary(error: &ApplicationError) -> String {
    match error {
        ApplicationError::At { stage, cause } => {
            format!("{stage:?}: {}", failure_summary(cause))
        }
        ApplicationError::Shared(cause) => failure_summary(cause),
        ApplicationError::UpstreamTransport(cause) if cause.is_timeout() => {
            "upstream request timed out (see the `timeout` setting)".to_string()
        }
        ApplicationError::UpstreamTransport(cause) if cause.is_connect() => {
            "could not connect to upstream server".to_string()
        }
        ApplicationError::PlaybackResolution(cause) => format!("{error}: {cause}"),
        ApplicationError::TargetSelection(cause) => format!("{error}: {cause}"),
        ApplicationError::SourcesFailed(causes) => format!(
            "{error}: {}",
            causes
                .iter()
                .map(failure_summary)
                .collect::<Vec<_>>()
                .join("; ")
        ),
        ApplicationError::IncompleteCatalog {
            cause: Some(cause), ..
        } => format!("{error}: {}", failure_summary(cause)),
        _ => error.to_string(),
    }
}

fn target_status(error: &TargetError) -> StatusCode {
    match error {
        TargetError::AccessDenied | TargetError::ViewerMismatch => StatusCode::FORBIDDEN,
        TargetError::UnavailableOwner => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(crate) fn status(error: &ApplicationError) -> StatusCode {
    match error {
        ApplicationError::At { stage, cause } => match stage {
            FailureStage::CallerAuthentication => StatusCode::UNAUTHORIZED,
            FailureStage::CatalogEncoding => StatusCode::FORBIDDEN,
            FailureStage::CatalogDeadline => StatusCode::GATEWAY_TIMEOUT,
            FailureStage::PlaybackCommit => StatusCode::SERVICE_UNAVAILABLE,
            FailureStage::ResourceLookup => StatusCode::NOT_FOUND,
            FailureStage::HlsDeadline => StatusCode::GATEWAY_TIMEOUT,
            FailureStage::HlsTranslation => StatusCode::BAD_GATEWAY,
            FailureStage::HlsStatus => match cause.as_ref() {
                ApplicationError::UpstreamStatus(status)
                    if status.is_client_error() || status.is_server_error() =>
                {
                    *status
                }
                _ => StatusCode::BAD_GATEWAY,
            },
            FailureStage::NegotiationSelection => match cause.as_ref() {
                ApplicationError::PlaybackResolution(
                    ResolutionError::OfflineOwner
                    | ResolutionError::MissingOwner
                    | ResolutionError::Target(TargetError::UnavailableOwner),
                ) => StatusCode::SERVICE_UNAVAILABLE,
                ApplicationError::PlaybackResolution(
                    ResolutionError::Target(TargetError::ViewerMismatch)
                    | ResolutionError::ViewerMismatch(_),
                ) => StatusCode::FORBIDDEN,
                ApplicationError::PlaybackResolution(ResolutionError::Storage(_)) => {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
                _ => StatusCode::BAD_REQUEST,
            },
            FailureStage::DeliverySelection => match cause.as_ref() {
                ApplicationError::PlaybackResolution(
                    ResolutionError::ViewerMismatch(_)
                    | ResolutionError::Target(
                        TargetError::AccessDenied | TargetError::ViewerMismatch,
                    ),
                ) => StatusCode::FORBIDDEN,
                ApplicationError::PlaybackResolution(ResolutionError::Target(
                    TargetError::UnavailableOwner,
                )) => StatusCode::UNAUTHORIZED,
                ApplicationError::PlaybackResolution(
                    ResolutionError::OfflineOwner | ResolutionError::MissingOwner,
                ) => StatusCode::NOT_FOUND,
                ApplicationError::PlaybackResolution(ResolutionError::Storage(_)) => {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
                _ => StatusCode::BAD_REQUEST,
            },
            FailureStage::LiveBindingLookup => match cause.as_ref() {
                ApplicationError::PlaybackResolution(ResolutionError::Target(error)) => {
                    target_status(error)
                }
                _ => StatusCode::BAD_REQUEST,
            },
            FailureStage::LiveSessionLookup => match cause.as_ref() {
                ApplicationError::PlaybackResolution(ResolutionError::ViewerMismatch(_)) => {
                    StatusCode::FORBIDDEN
                }
                _ => StatusCode::BAD_REQUEST,
            },
        },
        ApplicationError::TargetSelection(error) => target_status(error),
        ApplicationError::PlaylistResponse(error) => match error {
            PlaylistResponseError::IncompleteSharing => StatusCode::CONFLICT,
            PlaylistResponseError::InvalidSharing => StatusCode::BAD_GATEWAY,
            PlaylistResponseError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
        },
        ApplicationError::InvalidInput(_)
        | ApplicationError::RequestBody(_)
        | ApplicationError::InvalidRouting(_)
        | ApplicationError::InvalidRequestJson(_)
        | ApplicationError::PlaybackResolution(_) => StatusCode::BAD_REQUEST,
        ApplicationError::AccessDenied => StatusCode::FORBIDDEN,
        ApplicationError::MissingIdentity(_) => StatusCode::INTERNAL_SERVER_ERROR,
        // Clients sign in again on 401 but keep retrying on 503.
        error @ (ApplicationError::SourcesFailed(_)
        | ApplicationError::IncompleteCatalog { .. })
            if error.is_rejected_login() =>
        {
            StatusCode::UNAUTHORIZED
        }
        ApplicationError::UnavailableOwner
        | ApplicationError::SourcesFailed(_)
        | ApplicationError::IncompleteCatalog { .. } => StatusCode::SERVICE_UNAVAILABLE,
        ApplicationError::Shared(cause) => status(cause),
        ApplicationError::UpstreamTransport(_)
        | ApplicationError::InvalidUpstreamJson(_)
        | ApplicationError::InvalidUpstreamPayload(_) => StatusCode::BAD_GATEWAY,
        ApplicationError::UpstreamStatus(status) => *status,
        ApplicationError::Storage(_)
        | ApplicationError::Serialization(_)
        | ApplicationError::InvalidProcessedJson(_)
        | ApplicationError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_summaries_name_the_stage_and_cause() {
        let offline = ApplicationError::TargetSelection(TargetError::UnavailableOwner)
            .at(FailureStage::PlaybackCommit);
        assert_eq!(status(&offline), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            failure_summary(&offline),
            "PlaybackCommit: target selection failed: selected backend is unavailable"
        );
        let failed = ApplicationError::SourcesFailed(vec![
            ApplicationError::UpstreamStatus(StatusCode::UNAUTHORIZED),
            ApplicationError::Shared(std::sync::Arc::new(ApplicationError::UnavailableOwner)),
        ]);
        assert_eq!(
            failure_summary(&failed),
            "catalog sources failed: upstream response failure: 401 Unauthorized; selected owner unavailable"
        );
    }

    use std::error::Error;

    #[test]
    fn only_typed_selection_failures_reach_the_client_as_messages() {
        use crate::translation::{MixedServerSelection, ProcessingErrors, UserIdError};
        let nested = |cause: anyhow::Error| {
            anyhow::Error::new(ProcessingErrors {
                causes: vec![anyhow::anyhow!("unrelated"), cause.context("field")],
            })
            .context("request analysis")
        };
        let collection =
            ApplicationError::InvalidRouting(nested(MixedServerSelection::Collection.into()));
        assert_eq!(
            client_message(&collection),
            Some(MixedServerSelection::Collection.message())
        );
        let user = ApplicationError::RequestBody(nested(UserIdError::MissingMapping.into()));
        assert_eq!(
            client_message(&user),
            Some(UserIdError::MISSING_MAPPING_MESSAGE)
        );
        let generic = ApplicationError::InvalidRouting(anyhow::anyhow!(
            "mixed-server playlists are unsupported"
        ));
        assert_eq!(
            client_message(&generic),
            None,
            "text alone is not a typed cause"
        );
        assert_eq!(client_message(&ApplicationError::AccessDenied), None);
    }

    #[test]
    fn input_aggregates_with_storage_failure_are_not_bad_requests() {
        use crate::application::request::input::{request_body_error, routing_error};
        use crate::translation::ProcessingErrors;
        for classify in [routing_error, request_body_error] {
            for storage_failed in [false, true] {
                let mut causes = vec![anyhow::anyhow!("invalid selection")];
                if storage_failed {
                    causes.push(anyhow::Error::new(sqlx::Error::PoolClosed).context("body field"));
                }
                let error = classify(ProcessingErrors { causes }.into());
                assert_eq!(
                    status(&error),
                    if storage_failed {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::BAD_REQUEST
                    }
                );
            }
        }
    }

    #[test]
    fn json_failure_policy_and_upstream_status_preservation_belong_to_the_adapter() {
        let json_error = || serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        for (error, expected) in [
            (
                ApplicationError::InvalidInput("missing JSON body"),
                StatusCode::BAD_REQUEST,
            ),
            (
                ApplicationError::InvalidRequestJson(json_error()),
                StatusCode::BAD_REQUEST,
            ),
            (
                ApplicationError::InvalidUpstreamJson(json_error()),
                StatusCode::BAD_GATEWAY,
            ),
            (
                ApplicationError::InvalidProcessedJson(crate::application::error::PayloadError {
                    path: "Items[0]".into(),
                    cause: json_error(),
                }),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(status(&error), expected);
        }
        for expected in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(
                status(&ApplicationError::UpstreamStatus(expected)),
                expected
            );
        }
    }

    #[test]
    fn routing_policy_distinguishes_storage_denial_availability_and_input() {
        use crate::application::request::routing::RoutingError;
        for (error, expected) in [
            (
                RoutingError::Storage(sqlx::Error::PoolClosed),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (RoutingError::AccessDenied, StatusCode::FORBIDDEN),
            (
                RoutingError::UnavailableOwner,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                RoutingError::InvalidSelection(anyhow::anyhow!("conflicting source IDs")),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(status(&error.into()), expected);
        }
    }

    #[test]
    fn detail_policy_does_not_confuse_upstream_forbidden_with_local_denial() {
        let upstream = ApplicationError::UpstreamStatus(StatusCode::FORBIDDEN);
        let local = ApplicationError::AccessDenied;
        assert_eq!(status(&upstream), status(&local));
        assert!(upstream.allows_detail_fallback());
        assert!(!local.allows_detail_fallback());
        let error =
            ApplicationError::Storage(sqlx::Error::RowNotFound).at(FailureStage::HlsTranslation);
        assert_eq!(status(&error), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn endpoint_policy_distinguishes_selection_stages_without_flattening_causes() {
        for (stage, expected) in [
            (
                FailureStage::NegotiationSelection,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (FailureStage::DeliverySelection, StatusCode::NOT_FOUND),
            (FailureStage::LiveBindingLookup, StatusCode::BAD_REQUEST),
        ] {
            let error =
                ApplicationError::PlaybackResolution(ResolutionError::OfflineOwner).at(stage);
            assert_eq!(status(&error), expected);
            let cause = error
                .source()
                .unwrap()
                .downcast_ref::<ApplicationError>()
                .unwrap();
            assert!(matches!(
                cause,
                ApplicationError::PlaybackResolution(ResolutionError::OfflineOwner)
            ));
            assert!(cause.source().unwrap().is::<ResolutionError>());
        }
        let upstream = ApplicationError::UpstreamStatus(StatusCode::FORBIDDEN)
            .at(FailureStage::PlaybackCommit);
        assert_eq!(status(&upstream), StatusCode::SERVICE_UNAVAILABLE);
        assert!(upstream.allows_detail_fallback());
        assert!(!ApplicationError::AccessDenied
            .at(FailureStage::PlaybackCommit)
            .allows_detail_fallback());
    }
}
