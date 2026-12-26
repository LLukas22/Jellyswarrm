//! Who sent a request, and which backends they may use.
use http::{HeaderMap, Uri};
use jellyswarrm_media::ServerId;

use crate::{
    auth::{
        service::{AuthorizationSession, CallerCredential, LocalUser},
        UserAuthorizationService,
    },
    error::ApplicationError,
    libraries::service::VirtualLibraryAccessScope,
    protocol::caller::{request_device, Device, JellyfinAuthorization},
    servers::Server,
};

/// The sender as named by headers and URL, with the token looked up.
#[derive(Clone, Default)]
pub(crate) struct Caller {
    pub(crate) auth: Option<JellyfinAuthorization>,
    pub(crate) device: Option<Device>,
    /// `None` unless the proxy issued the token.
    pub(crate) user: Option<LocalUser>,
    pub(crate) credential: Option<CallerCredential>,
}

impl Caller {
    pub(crate) async fn identify(
        headers: &HeaderMap,
        uri: &Uri,
        authorization: &UserAuthorizationService,
    ) -> Result<Self, ApplicationError> {
        let url = request_url(uri)?;
        let auth = JellyfinAuthorization::from_headers_url(headers, &url);
        let device = request_device(headers, &url, auth.as_ref());
        let known = match auth.as_ref().and_then(JellyfinAuthorization::token_ref) {
            Some(token) => authorization.resolve_credential(token).await?,
            None => None,
        };
        let (user, credential) = known.unzip();
        Ok(Self {
            auth,
            device,
            user,
            credential,
        })
    }

    pub(crate) fn token(&self) -> Option<&str> {
        self.auth.as_ref()?.token_ref()
    }

    /// API keys may only read.
    pub(crate) fn is_read_only(&self) -> bool {
        matches!(self.credential, Some(CallerCredential::ApplicationKey(_)))
    }
}

/// Credential parsing reads the query, so give the request URI an absolute form.
fn request_url(uri: &Uri) -> Result<url::Url, ApplicationError> {
    let path_and_query = uri.path_and_query().map_or("/", |path| path.as_str());
    url::Url::parse(&format!("http://localhost{path_and_query}")).map_err(ApplicationError::invalid)
}

/// The caller with their access scope and usable backends.
#[derive(Clone)]
pub(crate) struct RequestContext {
    caller: Caller,
    access_scope: Option<VirtualLibraryAccessScope>,
    /// Healthy backends only; `access_scope` also has the others.
    sessions: Vec<(AuthorizationSession, Server)>,
    /// The caller's entry in the client session list.
    client_session: Option<String>,
}

impl RequestContext {
    /// For requests that did not come through the router.
    pub(crate) fn new(
        request: &reqwest::Request,
        auth: Option<JellyfinAuthorization>,
        user: Option<LocalUser>,
        sessions: Option<Vec<(AuthorizationSession, Server)>>,
        access_scope: Option<VirtualLibraryAccessScope>,
    ) -> Self {
        let caller = Caller {
            device: request_device(request.headers(), request.url(), auth.as_ref()),
            auth,
            user,
            credential: None,
        };
        Self::for_caller(caller, sessions.unwrap_or_default(), access_scope, None)
    }

    pub(super) fn for_caller(
        caller: Caller,
        sessions: Vec<(AuthorizationSession, Server)>,
        access_scope: Option<VirtualLibraryAccessScope>,
        client_session: Option<String>,
    ) -> Self {
        Self {
            caller,
            access_scope,
            sessions,
            client_session,
        }
    }

    pub(crate) fn user(&self) -> Option<&LocalUser> {
        self.caller.user.as_ref()
    }

    pub(crate) fn authorization(&self) -> Option<&JellyfinAuthorization> {
        self.caller.auth.as_ref()
    }

    /// The token the client sent.
    pub(crate) fn token(&self) -> Option<&str> {
        self.caller.token()
    }

    pub(crate) fn device(&self) -> Option<&Device> {
        self.caller.device.as_ref()
    }

    pub(crate) fn client_session(&self) -> Option<&str> {
        self.client_session.as_deref()
    }

    /// Names the viewer in persisted catalog scopes and routes.
    pub(crate) fn viewer_key(&self) -> &str {
        self.access_scope()
            .map_or("anonymous", |scope| scope.user_id())
    }

    pub(crate) fn access_scope(&self) -> Option<&VirtualLibraryAccessScope> {
        self.access_scope.as_ref()
    }

    /// [`Self::access_scope`] of a caller who has to be signed in.
    pub(crate) fn signed_in(&self) -> Result<&VirtualLibraryAccessScope, ApplicationError> {
        self.access_scope()
            .ok_or(ApplicationError::Unauthenticated("caller"))
    }

    pub(crate) fn sessions(&self) -> &[(AuthorizationSession, Server)] {
        &self.sessions
    }

    /// [`Self::sessions`], of which there has to be one.
    pub(crate) fn some_sessions(
        &self,
    ) -> Result<&[(AuthorizationSession, Server)], ApplicationError> {
        match self.sessions() {
            [] => Err(ApplicationError::Unauthenticated(
                "no usable backend session",
            )),
            sessions => Ok(sessions),
        }
    }

    /// The caller's session on one backend, if they can use it right now.
    pub(crate) fn session_on(&self, id: ServerId) -> Option<&(AuthorizationSession, Server)> {
        self.sessions.iter().find(|(_, server)| server.id == id)
    }

    /// Resolve exactly the requested owner. Missing availability never changes
    /// authorization and never selects an authorized sibling.
    pub(crate) fn target(&self, server_id: ServerId) -> Result<AuthorizedTarget, ApplicationError> {
        let scope = self.access_scope();
        if scope.is_some_and(|scope| !scope.allows(server_id)) {
            return Err(ApplicationError::AccessDenied);
        }
        let (session, server) = self
            .session_on(server_id)
            .ok_or(ApplicationError::Unavailable)?;
        self.authorize(server.clone(), Some(session.clone()))
    }

    /// Swap the caller's proxy credentials for the backend session's.
    pub(super) fn authorize(
        &self,
        server: Server,
        session: Option<AuthorizationSession>,
    ) -> Result<AuthorizedTarget, ApplicationError> {
        let auth = remap_authorization(self.authorization(), session.as_ref());
        AuthorizedTarget::new(server, session, auth, self.access_scope.clone())
    }
}

/// The backend session's credentials in the form the client sent its own.
fn remap_authorization(
    auth: Option<&JellyfinAuthorization>,
    session: Option<&AuthorizationSession>,
) -> Option<JellyfinAuthorization> {
    let session = session?;
    let token = || session.jellyfin_token.clone();
    Some(match auth? {
        JellyfinAuthorization::Authorization(_)
        | JellyfinAuthorization::XEmbyToken(_)
        | JellyfinAuthorization::XEmbyAuthorization(_) => {
            JellyfinAuthorization::Authorization(session.to_authorization())
        }
        JellyfinAuthorization::XMediaBrowser(_) => JellyfinAuthorization::XMediaBrowser(token()),
        JellyfinAuthorization::ApiKey(_) => JellyfinAuthorization::ApiKey(token()),
    })
}

/// A concrete, access-checked backend plus opaque, already-remapped credentials.
/// The builder consumes it without consulting a routing/default-server policy.
pub(crate) struct AuthorizedTarget {
    server: Server,
    session: Option<AuthorizationSession>,
    auth: Option<JellyfinAuthorization>,
    access_scope: Option<VirtualLibraryAccessScope>,
}

impl AuthorizedTarget {
    pub(crate) fn new(
        server: Server,
        session: Option<AuthorizationSession>,
        auth: Option<JellyfinAuthorization>,
        access_scope: Option<VirtualLibraryAccessScope>,
    ) -> Result<Self, ApplicationError> {
        if let Some(scope) = &access_scope {
            let viewer = session.as_ref().map(|session| session.user_id.as_str());
            if !scope.allows(server.id) || viewer.is_some_and(|viewer| viewer != scope.user_id()) {
                return Err(ApplicationError::AccessDenied);
            }
        }
        Ok(Self {
            server,
            session,
            auth,
            access_scope,
        })
    }

    pub(crate) fn server(&self) -> &Server {
        &self.server
    }
    pub(crate) fn session(&self) -> Option<&AuthorizationSession> {
        self.session.as_ref()
    }
    pub(crate) fn authorization(&self) -> Option<&JellyfinAuthorization> {
        self.auth.as_ref()
    }
    pub(crate) fn access_scope(&self) -> Option<&VirtualLibraryAccessScope> {
        self.access_scope.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use crate::{config::MediaStreamingMode, test_support::viewer};

    use super::*;

    fn backend(id: i64) -> (AuthorizationSession, Server) {
        let server = Server {
            id: ServerId::new(id),
            name: format!("Backend {id}"),
            url: crate::servers::url::ServerUrl::parse(&format!("http://backend-{id}.example"))
                .unwrap(),
            priority: 100,
            media_streaming_mode: MediaStreamingMode::Redirect,
        };
        let session = AuthorizationSession {
            user_id: "viewer".into(),
            device: Device {
                client: "Test client".into(),
                device: "Test device".into(),
                device_id: format!("device-{id}"),
                version: "1".into(),
            },
            upstream_device_id: None,
            jellyfin_token: format!("backend-token-{id}"),
            original_user_id: format!("backend-viewer-{id}"),
        };
        (session, server)
    }

    fn request() -> reqwest::Request {
        reqwest::Request::new(
            reqwest::Method::GET,
            "http://proxy.example/Items".parse().unwrap(),
        )
    }

    #[test]
    fn selected_owner_unavailable_never_falls_back_to_authorized_sibling() {
        let context = RequestContext::new(
            &request(),
            Some(JellyfinAuthorization::XEmbyToken("proxy-token".into())),
            Some(viewer()),
            Some(vec![backend(2)]),
            Some(VirtualLibraryAccessScope::new(
                "viewer",
                [ServerId::new(1), ServerId::new(2)],
            )),
        );

        assert!(matches!(
            context.target(ServerId::new(1)),
            Err(ApplicationError::Unavailable)
        ));
        assert!(context
            .access_scope
            .as_ref()
            .unwrap()
            .allows(ServerId::new(1)));
        assert_eq!(
            context.target(ServerId::new(2)).unwrap().server().id,
            ServerId::new(2)
        );
    }

    #[test]
    fn access_denial_precedes_backend_availability() {
        for sessions in [None, Some(vec![]), Some(vec![backend(1)])] {
            let context = RequestContext::new(
                &request(),
                None,
                None,
                sessions,
                Some(VirtualLibraryAccessScope::new("viewer", [ServerId::new(2)])),
            );
            assert!(matches!(
                context.target(ServerId::new(1)),
                Err(ApplicationError::AccessDenied)
            ));
        }
    }

    #[test]
    fn exact_target_remaps_credentials_from_its_own_session() {
        let context = RequestContext::new(
            &request(),
            Some(JellyfinAuthorization::XEmbyToken("proxy-token".into())),
            Some(viewer()),
            Some(vec![backend(1), backend(2)]),
            Some(VirtualLibraryAccessScope::new(
                "viewer",
                [ServerId::new(1), ServerId::new(2)],
            )),
        );
        let target = context.target(ServerId::new(2)).unwrap();

        assert_eq!(target.server().id, ServerId::new(2));
        assert_eq!(
            target.session().unwrap().original_user_id,
            "backend-viewer-2"
        );
        assert_eq!(
            target.authorization().unwrap().token_ref(),
            Some("backend-token-2")
        );
        match target.authorization().unwrap() {
            JellyfinAuthorization::Authorization(auth) => assert_eq!(auth.device_id, "device-2"),
            _ => panic!("token authorization must be rebuilt from the selected session"),
        }
    }

    #[test]
    fn authorized_target_rejects_session_for_another_viewer() {
        let (mut session, server) = backend(1);
        session.user_id = "other-viewer".into();
        assert!(matches!(
            AuthorizedTarget::new(
                server,
                Some(session),
                None,
                Some(VirtualLibraryAccessScope::new("viewer", [ServerId::new(1)]))
            ),
            Err(ApplicationError::AccessDenied)
        ));
    }
}
