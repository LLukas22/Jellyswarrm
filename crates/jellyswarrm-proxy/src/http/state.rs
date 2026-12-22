//! Service handles for the client API handlers, built at startup.
use crate::{
    application::{
        accounts::AuthenticationService, client_sessions::SessionOperations,
        media_services::MediaServices, syncplay::SyncPlayOperations,
    },
    auth::quick_connect::QuickConnectStorage,
};
use axum::extract::FromRef;
use std::sync::Arc;

/// Cheap to clone: axum clones the state of the matched route for every request.
#[derive(Clone)]
pub(crate) struct AppState(Arc<AppStateParts>);

struct AppStateParts {
    media: MediaServices,
    sessions: SessionOperations,
    syncplay: SyncPlayOperations,
    authentication: AuthenticationService,
    quick_connect: QuickConnectStorage,
}

impl AppState {
    pub(crate) fn new(
        media: MediaServices,
        sessions: SessionOperations,
        syncplay: SyncPlayOperations,
        authentication: AuthenticationService,
        quick_connect: QuickConnectStorage,
    ) -> Self {
        Self(Arc::new(AppStateParts {
            media,
            sessions,
            syncplay,
            authentication,
            quick_connect,
        }))
    }
}

macro_rules! state_parts {
    ($($field:ident: $type:ty),* $(,)?) => {
        $(impl FromRef<AppState> for $type {
            fn from_ref(state: &AppState) -> Self {
                state.0.$field.clone()
            }
        })*
    };
}

state_parts! {
    media: MediaServices,
    sessions: SessionOperations,
    syncplay: SyncPlayOperations,
    authentication: AuthenticationService,
    quick_connect: QuickConnectStorage,
}

impl FromRef<AppState> for std::sync::Arc<crate::auth::UserAuthorizationService> {
    fn from_ref(state: &AppState) -> Self {
        state.0.media.user_authorization.clone()
    }
}
impl FromRef<AppState> for std::sync::Arc<crate::servers::ServerStorageService> {
    fn from_ref(state: &AppState) -> Self {
        state.0.media.server_storage.clone()
    }
}
