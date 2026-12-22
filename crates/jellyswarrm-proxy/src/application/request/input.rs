//! Operation input shared by every client entry point (catalog, detail, playback,
//! live, fallback), before a backend is selected.

use crate::{
    application::request::remap_authorization,
    application::{
        error::ApplicationError,
        media_services::MediaServices,
        request::{
            context::{AuthorizedTarget, RequestContext, TargetError},
            selection::UrlSelection,
        },
    },
    auth::service::AuthorizationSession,
    playback::RevisionedPlaybackSession,
    servers::Server,
    translation::request_analyzer::BodyClaims,
};

pub(crate) struct OperationRequest {
    pub(crate) original_request: reqwest::Request,
    pub(crate) context: RequestContext,
    /// Boxed: most requests have no JSON body and move through many futures.
    pub(crate) body_analysis: Option<Box<BodyAnalysis>>,
}

/// A JSON body: what the client claims, and what those claims resolve to.
#[derive(Debug)]
pub(crate) struct BodyAnalysis {
    /// Not yet checked against the caller's access scope.
    pub(crate) claims: BodyClaims,
    pub(crate) kind: BodyKind,
}

#[derive(Debug)]
pub(crate) enum BodyKind {
    /// A playback report. It routes by its item, source and play session.
    Report {
        /// As the client sent it.
        json: serde_json::Value,
        /// The caller's binding for the report's play session.
        play_session: Option<RevisionedPlaybackSession>,
    },
    /// Any other body, with the backend owning most of its claimed items and
    /// play sessions.
    Other { server: Option<Server> },
}

pub(crate) struct ResolvedTarget {
    pub(crate) target: AuthorizedTarget,
    pub(crate) server_matched_request: bool,
}

impl OperationRequest {
    /// A conditional, ranged or cache-controlled request needs the
    /// upstream's status and headers, even when a JSON page is available.
    pub(crate) fn can_reuse_read(&self) -> bool {
        use reqwest::header;
        let request = &self.original_request;
        request.method() == reqwest::Method::GET
            && request
                .body()
                .is_none_or(|body| body.as_bytes() == Some(&[]))
            && ![
                header::IF_NONE_MATCH,
                header::IF_MODIFIED_SINCE,
                header::RANGE,
                header::CACHE_CONTROL,
            ]
            .iter()
            .any(|key| request.headers().contains_key(key))
    }

    pub(crate) async fn build_for(
        &self,
        state: &MediaServices,
        target: &AuthorizedTarget,
    ) -> Result<reqwest::Request, ApplicationError> {
        Ok(state
            .request_builder()
            .build(target, &self.original_request)
            .await?)
    }

    /// Validate client-selected media in `url` against the full mapped scope, not
    /// the set of healthy sessions, so an offline selected ID cannot bypass access
    /// validation. A scoped caller also needs at least one usable backend session.
    pub(crate) async fn validate_access(
        &self,
        url: &url::Url,
        selection: &UrlSelection,
    ) -> Result<(), ApplicationError> {
        if let Some(scope) = self.context.access_scope() {
            selection.validated_path_ids(url, Some(scope)).await?;
            if let Some(analysis) = &self.body_analysis {
                selection
                    .validate_body_ids(&analysis.claims.found_ids, scope)
                    .await?;
            }
            if self
                .context
                .backends()
                .sessions
                .as_ref()
                .is_none_or(Vec::is_empty)
            {
                return Err(if scope.server_ids().is_empty() {
                    ApplicationError::InvalidInput("empty authorization scope")
                } else {
                    ApplicationError::UnavailableOwner
                });
            }
        }
        Ok(())
    }

    /// Select the backend for this request, then authorize it as a target.
    pub(crate) async fn resolve_target(
        &self,
        state: &MediaServices,
    ) -> Result<ResolvedTarget, ApplicationError> {
        let (server, session, server_matched_request) = super::routing::resolve_server(
            &self.context.backends().sessions,
            self.body_analysis.as_deref(),
            state,
            &self.original_request,
            self.context.access_scope(),
        )
        .await
        .map_err(ApplicationError::from)?;
        let target = self.authorize_target(state, server, session).await?;
        Ok(ResolvedTarget {
            target,
            server_matched_request,
        })
    }

    /// Check that the request's playlist/collection selections live on the
    /// chosen backend, then swap the caller's proxy credentials for the
    /// backend session's.
    pub(crate) async fn authorize_target(
        &self,
        state: &MediaServices,
        server: Server,
        session: Option<AuthorizationSession>,
    ) -> Result<AuthorizedTarget, ApplicationError> {
        super::containers::validate(
            &state.translation.url_processor,
            self.original_request.url(),
            session.as_ref(),
            self.context.access_scope(),
            server.id,
            self.body_analysis
                .as_ref()
                .map(|analysis| analysis.claims.found_ids.as_slice())
                .unwrap_or_default(),
        )
        .await
        .map_err(routing_error)?;
        let auth = remap_authorization(self.context.authorization(), session.as_ref());
        AuthorizedTarget::new(server, session, auth, self.context.access_scope().cloned()).map_err(
            |error| match error {
                TargetError::AccessDenied | TargetError::ViewerMismatch => {
                    ApplicationError::AccessDenied
                }
                TargetError::UnavailableOwner => ApplicationError::UnavailableOwner,
            },
        )
    }
}

pub(crate) fn routing_error(error: anyhow::Error) -> ApplicationError {
    if error.is::<sqlx::Error>() {
        ApplicationError::Storage(
            error
                .downcast::<sqlx::Error>()
                .expect("checked storage cause"),
        )
    } else if error.is::<super::routing::RoutingError>() {
        error
            .downcast::<super::routing::RoutingError>()
            .expect("checked routing cause")
            .into()
    } else if error.is::<TargetError>() {
        ApplicationError::TargetSelection(
            error
                .downcast::<TargetError>()
                .expect("checked target cause"),
        )
    } else if crate::translation::ProcessingErrors::contains_cause::<sqlx::Error>(error.as_ref()) {
        // Keep the entire aggregate/context tree, not just its first database
        // cause. A validation failure in an earlier field must not hide storage
        // failure in a later one.
        ApplicationError::Internal(error)
    } else {
        ApplicationError::InvalidRouting(error)
    }
}

pub(crate) fn request_body_error(error: anyhow::Error) -> ApplicationError {
    match routing_error(error) {
        ApplicationError::InvalidRouting(cause) => ApplicationError::RequestBody(cause),
        error => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translation::ProcessingErrors;

    fn mixed_failures() -> anyhow::Error {
        anyhow::Error::new(ProcessingErrors {
            causes: vec![
                anyhow::anyhow!("invalid selection"),
                anyhow::Error::new(ProcessingErrors {
                    causes: vec![
                        anyhow::Error::new(sqlx::Error::PoolClosed).context("field lookup")
                    ],
                })
                .context("nested fields"),
            ],
        })
        .context("request analysis")
    }

    #[test]
    fn storage_in_later_nested_fields_keeps_the_entire_aggregate() {
        for classify in [routing_error, request_body_error] {
            let ApplicationError::Internal(error) = classify(mixed_failures()) else {
                panic!("storage failure must not be classified as invalid input");
            };
            let fields = error.downcast_ref::<ProcessingErrors>().unwrap();
            assert_eq!(fields.causes.len(), 2);
            assert!(crate::translation::ProcessingErrors::contains_cause::<
                sqlx::Error,
            >(error.as_ref()));
        }
    }

    #[test]
    fn validation_only_fields_retain_their_input_failure_type() {
        let invalid = || {
            anyhow::Error::new(ProcessingErrors {
                causes: vec![anyhow::anyhow!("invalid selection")],
            })
        };
        assert!(matches!(
            routing_error(invalid()),
            ApplicationError::InvalidRouting(_)
        ));
        assert!(matches!(
            request_body_error(invalid()),
            ApplicationError::RequestBody(_)
        ));
    }
}
