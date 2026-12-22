//! Collect the caller context for one client request: read the JSON body's
//! claims, resolve what they refer to and load the authorized, healthy backend
//! sessions. Backend *selection* happens later, in `routing`.
use anyhow::Result;

use crate::application::accounts::RequestIdentity;
use crate::application::{
    media_services::MediaServices,
    request::{context::RequestContext, input::OperationRequest},
};
use crate::auth::service::{AuthorizationSession, CallerCredential, LocalUser};
use crate::libraries::service::VirtualLibraryAccessScope;

use crate::protocol::routes::PlaybackSessionAction;
use crate::servers::storage::Server;

mod body;
#[cfg(test)]
mod tests;

/// `request` is the buffered client request (see `http::incoming`), still
/// addressed to the proxy with virtual IDs and proxy credentials. `identity`
/// was resolved from its headers and URL.
pub(crate) async fn operation(
    request: reqwest::Request,
    identity: RequestIdentity,
    state: &MediaServices,
    playback_session_action: Option<PlaybackSessionAction>,
) -> Result<OperationRequest> {
    // 1. Who is calling?
    let RequestIdentity {
        auth,
        mut user,
        credential,
        device,
    } = identity;

    // 2. Which IDs, users and play sessions does the JSON body reference?
    let body_analysis = match body::parse(&request, playback_session_action)? {
        Some((json, claims)) => {
            let viewer = user.as_ref().map(|user| &user.id);
            let analysis =
                body::resolve(state, json, claims, viewer, playback_session_action).await?;
            if user.is_none() && auth.is_none() {
                user = body::claimed_user(state, &analysis.claims).await?;
            }
            Some(Box::new(analysis))
        }
        None => None,
    };

    // 3. Which backends may this caller use, and which are usable right now?
    let (sessions, access_scope) = match (&auth, &user, credential) {
        (Some(_), Some(user), Some(credential)) => {
            let (sessions, scope) =
                backend_sessions(state, user, credential, request.url()).await?;
            (
                Some(sessions).filter(|sessions| !sessions.is_empty()),
                Some(scope),
            )
        }
        (_, user, _) => (
            None,
            user.as_ref()
                .map(|user| VirtualLibraryAccessScope::new(&user.id, [])),
        ),
    };

    let context = RequestContext::with_device(device, auth, user, sessions, access_scope);
    Ok(OperationRequest {
        original_request: request,
        context,
        body_analysis,
    })
}

/// Return the caller's healthy backend sessions and full mapped access scope.
/// Mapped servers stay in scope while offline or awaiting a key's first login.
async fn backend_sessions(
    state: &MediaServices,
    user: &LocalUser,
    credential: CallerCredential,
    url: &url::Url,
) -> Result<(
    Vec<(AuthorizationSession, Server)>,
    VirtualLibraryAccessScope,
)> {
    let mapped_servers = state
        .user_authorization
        .get_mapped_servers(&user.id)
        .await?;
    let mut sessions = state
        .user_authorization
        .sessions_for_credential(&user.id, credential)
        .await?;
    // The usual path uses only the existing cached session and mapping reads.
    if sessions.len() < mapped_servers.len() {
        let (login_id, library_request) = match credential {
            CallerCredential::Login(id) => (id, crate::application::catalog::is_library_root(url)),
            CallerCredential::ApplicationKey(id) => (id, false),
        };
        state
            .mapping_authenticator
            .ensure_sessions(user, login_id, &state.server_storage, library_request)
            .await?;
        sessions = state
            .user_authorization
            .sessions_for_credential(&user.id, credential)
            .await?;
    }
    let access_scope =
        VirtualLibraryAccessScope::new(&user.id, mapped_servers.iter().map(|server| server.id));

    let mut healthy = Vec::with_capacity(sessions.len());
    for (session, server) in sessions {
        if state
            .server_storage
            .server_status(server.id)
            .await
            .is_healthy()
        {
            healthy.push((session, server));
        }
    }
    Ok((healthy, access_scope))
}
