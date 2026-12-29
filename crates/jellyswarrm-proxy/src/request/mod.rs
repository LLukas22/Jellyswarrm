//! Step 1 of every client request: find out what it is, before anything acts on it.
//!
//! ```text
//! analyze            who sent it (Caller), what its path means (Route)
//!    |  router.rs picks the handler
//! ClientRequest      + what the JSON body names (body.rs)
//!    |               + the backends the caller may use
//! resolve_target     the one backend it belongs to (backend.rs)
//! ```
//!
//! Handlers take a [`ClientRequest`] (or [`SignedIn`], [`CatalogRequest`]) as an
//! argument, so the second step runs before their first line. Nothing in here
//! sends a request to a backend's API or writes a response.
pub(crate) mod backend;
pub(crate) mod body;
pub(crate) mod caller;
pub(crate) mod route;
#[cfg(test)]
mod tests;
use anyhow::anyhow;
use axum::{
    body::Body,
    extract::{FromRequest, FromRequestParts, OriginalUri, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use http::{header, request::Parts, Method, StatusCode};
use http_body_util::BodyExt;
use jellyswarrm_catalog::{CatalogEndpoint, CatalogQuery};

use crate::{
    auth::{
        service::{AuthorizationSession, CallerCredential, LocalUser},
        UserAuthorizationService,
    },
    error::ApplicationError,
    libraries::service::VirtualLibraryAccessScope,
    protocol::url::{has_query_key, remove_query},
    request::{body::BodyClaims, caller::*, route::Route},
    response::starting,
    servers::Server,
    services::Services,
};

/// What [`analyze`] learned from the request line and headers.
#[derive(Clone)]
pub(crate) struct Incoming {
    pub(crate) caller: Caller,
    pub(crate) route: Route,
}

/// Runs before the handler of every route. Rejects writes with a read-only API key.
pub(crate) async fn analyze(
    State(state): State<Services>,
    mut request: Request,
    next: Next,
) -> Response {
    let (method, uri, headers) = (request.method(), request.uri(), request.headers());
    let incoming = match Incoming::of(method, uri, headers, &state.user_authorization).await {
        Ok(incoming) => incoming,
        Err(error) => return error.into_response(),
    };
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    if incoming.caller.is_read_only() && !reads {
        return StatusCode::FORBIDDEN.into_response();
    }
    request.extensions_mut().insert(incoming);
    next.run(request).await
}

/// Nobody gets half an answer: clients wait until all servers that are online
/// were read, as they do while Jellyfin starts. The management pages do not.
pub(crate) async fn await_index(
    State(state): State<Services>,
    request: Request,
    next: Next,
) -> Response {
    if state.indexer.is_ready() {
        next.run(request).await
    } else {
        starting()
    }
}

/// Apply the catch-all's access policy to a route with its own handler.
pub(crate) async fn require_forwarding_access(request: Request) -> Result<Request, StatusCode> {
    let incoming = request
        .extensions()
        .get::<Incoming>()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    match incoming.refusal() {
        Some(status) => Err(status),
        None => Ok(request),
    }
}

impl Incoming {
    async fn of(
        method: &Method,
        uri: &http::Uri,
        headers: &http::HeaderMap,
        users: &UserAuthorizationService,
    ) -> Result<Self, ApplicationError> {
        Ok(Self {
            caller: Caller::identify(headers, uri, users).await?,
            route: Route::of(method, uri.path()),
        })
    }

    fn take(extensions: &mut http::Extensions) -> Result<Self, ApplicationError> {
        extensions
            .remove()
            .ok_or_else(|| ApplicationError::internal(anyhow!("request was not analyzed")))
    }

    /// How to answer a request that must not reach a backend. Merely carrying a
    /// token is not enough, or a scanner could send any string. Clients with a
    /// stale token sign in again on 401, as they would with Jellyfin.
    pub(crate) fn refusal(&self) -> Option<StatusCode> {
        if self.caller.user.is_some() || self.route.is_public() {
            return None;
        }
        let has_token = self
            .caller
            .token()
            .is_some_and(|token| !token.trim().is_empty());
        Some(if has_token {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::NOT_FOUND
        })
    }
}

/// A client request with everything known about it. It is still addressed to
/// the proxy, with virtual IDs and proxy credentials.
pub(crate) struct ClientRequest {
    pub(crate) http: reqwest::Request,
    pub(crate) route: Route,
    pub(crate) context: RequestContext,
    /// What the JSON body names. Boxed: most requests have none and move through
    /// many futures.
    pub(crate) body: Option<Box<BodyClaims>>,
}

impl ClientRequest {
    /// A request without a JSON body, such as the index's own reads.
    pub(crate) fn new(http: reqwest::Request, context: RequestContext) -> Self {
        Self {
            route: Route::of(http.method(), http.url().path()),
            http,
            context,
            body: None,
        }
    }

    /// Read the body and look up what the caller may use.
    pub(crate) async fn collect(
        req: Request,
        Incoming { caller, route }: Incoming,
        state: &Services,
    ) -> Result<Self, ApplicationError> {
        let (mut http, body) = split_body(req)?;
        // Before the body: the caller can log out while it uploads, and must not
        // get a client session back afterwards.
        let client_session = match (&caller.user, caller.token()) {
            (Some(user), Some(token)) => {
                let device = caller.device.as_ref();
                Some(state.client_sessions.ensure(user, token, device).await)
            }
            _ => None,
        };
        let body = body.collect().await.map_err(ApplicationError::invalid)?;
        *http.body_mut() = Some(body.to_bytes().into());
        let body = BodyClaims::of(&http, &route)?;
        let (sessions, scope) = match (&caller.user, caller.credential) {
            (Some(user), Some(credential)) => {
                let (sessions, scope) =
                    backend_sessions(state, user, credential, http.url()).await?;
                (sessions, Some(scope))
            }
            _ => Default::default(),
        };
        Ok(Self {
            http,
            route,
            context: RequestContext::for_caller(caller, sessions, scope, client_session),
            body,
        })
    }

    /// A conditional, ranged or cache-controlled request needs the
    /// upstream's status and headers, even when a JSON page is available.
    pub(crate) fn can_reuse_read(&self) -> bool {
        let empty = |body: &reqwest::Body| body.as_bytes() == Some(&[]);
        self.http.method() == Method::GET
            && self.http.body().is_none_or(empty)
            && ![
                header::IF_NONE_MATCH,
                header::IF_MODIFIED_SINCE,
                header::RANGE,
                header::CACHE_CONTROL,
            ]
            .iter()
            .any(|key| self.http.headers().contains_key(key))
    }

    /// What the URL asks of the catalog. Always read from the current URL, so
    /// the two cannot disagree after a rewrite.
    pub(crate) fn catalog_query(&self) -> CatalogQuery {
        CatalogQuery::from_url(self.http.url())
    }

    pub(crate) async fn validate_catalog(&self, state: &Services) -> Result<(), ApplicationError> {
        let url = self.http.url();
        if CatalogEndpoint::from_url(url) != CatalogEndpoint::Items || !has_query_key(url, &["Ids"])
        {
            return self.validate_access(state, url).await;
        }
        // The index authorizes each batch ID individually and omits forbidden entries.
        let mut access_url = url.clone();
        remove_query(&mut access_url, &["Ids"]);
        self.validate_access(state, &access_url).await
    }
}

/// The caller's healthy backend sessions and full mapped access scope. Mapped
/// servers stay in scope while offline, awaiting a key's first login, or being
/// read for the first time.
async fn backend_sessions(
    state: &Services,
    user: &LocalUser,
    credential: CallerCredential,
    url: &url::Url,
) -> Result<
    (
        Vec<(AuthorizationSession, Server)>,
        VirtualLibraryAccessScope,
    ),
    ApplicationError,
> {
    let users = &state.user_authorization;
    let mapped = users.get_mapped_servers(&user.id).await?;
    let login_id = credential.login_id();
    let mut sessions = users.sessions(&user.id, Some(login_id)).await?;
    // The usual path uses only the existing cached session and mapping reads.
    if sessions.len() < mapped.len() {
        let is_player = matches!(credential, CallerCredential::Login(_));
        let listing_request = is_player && reads_listing(url);
        state
            .mapping_authenticator
            .ensure_sessions(user, login_id, &state.server_storage, listing_request)
            .await?;
        sessions = users.sessions(&user.id, Some(login_id)).await?;
    }
    let mut healthy = Vec::with_capacity(sessions.len());
    for (session, server) in sessions {
        if state.server_storage.is_online(server.id).await {
            healthy.push((session, server));
        }
    }
    let healthy = state.indexer.admit(healthy, reads_listing(url)).await;
    let healthy = healthy.ok_or(ApplicationError::Unavailable)?;
    let limits = state.virtual_library_service.library_limits(&user.id);
    let scope = VirtualLibraryAccessScope::new(&user.id, mapped.iter().map(|server| server.id))
        .limited_to(limits.await?);
    Ok((healthy, scope))
}

/// A home page asks for its rows and libraries at once. None of them may miss a
/// server that was just linked, as clients do not ask again.
fn reads_listing(url: &url::Url) -> bool {
    CatalogEndpoint::from_url(url) != CatalogEndpoint::Other
}

/// Separate a request from its unread body. Restores the full original URI
/// (including the URL prefix, which `Router::nest` strips from `req.uri()`) on a
/// `localhost` base.
fn split_body(req: Request) -> Result<(reqwest::Request, Body), ApplicationError> {
    let path_and_query = req
        .extensions()
        .get::<OriginalUri>()
        .and_then(|uri| uri.path_and_query().cloned())
        .ok_or(ApplicationError::InvalidInput("missing request URI"))?;
    let (parts, body) = req.into_parts();
    let mut head = http::Request::from_parts(parts, reqwest::Body::default());
    *head.uri_mut() = http::Uri::builder()
        .scheme("http")
        .authority("localhost")
        .path_and_query(path_and_query)
        .build()
        .map_err(ApplicationError::invalid)?;
    let request = head.try_into().map_err(ApplicationError::invalid)?;
    Ok((request, body))
}

impl<S: Send + Sync> FromRequestParts<S> for Incoming {
    type Rejection = ApplicationError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApplicationError> {
        Self::take(&mut parts.extensions)
    }
}

/// The user of a login token. API keys cannot manage API keys.
pub(crate) struct LoginUser(pub(crate) LocalUser);

impl<S: Send + Sync> FromRequestParts<S> for LoginUser {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, StatusCode> {
        let Incoming { caller, .. } =
            Incoming::take(&mut parts.extensions).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let is_key = caller.is_read_only();
        let user = caller.user.ok_or(StatusCode::UNAUTHORIZED)?;
        if is_key {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(Self(user))
    }
}

/// Any caller. The handler checks access when it picks a backend.
impl FromRequest<Services> for ClientRequest {
    type Rejection = ApplicationError;

    async fn from_request(mut req: Request, state: &Services) -> Result<Self, ApplicationError> {
        let incoming = Incoming::take(req.extensions_mut())?;
        Self::collect(req, incoming, state).await
    }
}

/// A user the proxy knows. Everyone else gets a 401 before the body is read.
pub(crate) struct SignedIn(pub(crate) ClientRequest);

impl FromRequest<Services> for SignedIn {
    type Rejection = ApplicationError;

    async fn from_request(mut req: Request, state: &Services) -> Result<Self, ApplicationError> {
        let incoming = Incoming::take(req.extensions_mut())?;
        if incoming.caller.user.is_none() {
            return Err(ApplicationError::Unauthenticated("caller"));
        }
        ClientRequest::collect(req, incoming, state).await.map(Self)
    }
}

/// A listing whose selected media and backends were checked.
pub(crate) struct CatalogRequest(pub(crate) ClientRequest);

impl FromRequest<Services> for CatalogRequest {
    type Rejection = ApplicationError;

    async fn from_request(req: Request, state: &Services) -> Result<Self, ApplicationError> {
        let request = ClientRequest::from_request(req, state).await?;
        request.validate_catalog(state).await?;
        Ok(Self(request))
    }
}
