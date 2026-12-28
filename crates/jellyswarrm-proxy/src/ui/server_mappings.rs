//! Link a local user to a backend account, with its password or by Quick Connect.
use jellyfin_api::JellyfinClient;
use jellyswarrm_media::ServerId;
use uuid::Uuid;

use crate::{
    auth::{
        mapping_authentication::mapping_device_id,
        quick_connect::pending::{PendingConnect, PendingConnects},
        temporary_login::{backend_client, TemporaryLogin},
    },
    domain::{security::Password, user_id::UserId},
    servers::Server,
    services::Services,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ServerMappingError {
    #[error("Only local users can own server mappings")]
    NotLocalUser,
    #[error("Server not found")]
    MissingServer,
    #[error("Quick Connect request is unknown, expired or already used")]
    MissingRequest,
    #[error("Quick Connect is disabled on this server")]
    Disabled,
    #[error("Backend request failed")]
    Backend(#[from] jellyfin_api::error::Error),
    #[error("Backend returned an incomplete login")]
    IncompleteLogin,
    #[error("Mapping storage failed")]
    Storage(#[from] sqlx::Error),
}

/// A code for the user to approve on the backend.
pub(crate) struct ConnectRequest {
    pub(crate) id: String,
    pub(crate) code: String,
}

#[derive(Clone)]
pub(crate) struct ServerMappings {
    services: Services,
    pending: PendingConnects,
}

impl ServerMappings {
    pub(crate) fn new(services: Services) -> Self {
        Self {
            services,
            pending: PendingConnects::default(),
        }
    }

    /// Save a password mapping once the backend accepts it.
    pub(crate) async fn connect(
        &self,
        user_id: &str,
        server_id: ServerId,
        username: &str,
        password: &Password,
    ) -> Result<Server, ServerMappingError> {
        let server = self.server(server_id).await?;
        let login = TemporaryLogin::open(
            &self.services.reqwest_client,
            &server,
            "validation",
            username,
            password,
        )
        .await?;
        let is_admin = login.is_administrator();
        login.close().await;
        let is_server_admin = self
            .services
            .server_storage
            .get_server_admin(server.id)
            .await
            .ok()
            .flatten()
            .is_some_and(|a| username.trim().eq_ignore_ascii_case(a.username.trim()));
        let mapping_id = self
            .services
            .user_authorization
            .add_server_mapping(user_id, &server, username, password)
            .await?;
        if is_admin || is_server_admin {
            let _ = self
                .services
                .user_authorization
                .set_mapping_backend_admin(mapping_id, true)
                .await;
        }
        Ok(server)
    }

    pub(crate) async fn initiate(
        &self,
        user: UserId,
        server_id: ServerId,
    ) -> Result<ConnectRequest, ServerMappingError> {
        // Admins do not have a row in the local user table and cannot own mappings.
        if self
            .services
            .user_authorization
            .get_user_by_id(&user)
            .await?
            .is_none()
        {
            return Err(ServerMappingError::NotLocalUser);
        }
        let (_, client) = self.backend(&user, server_id).await?;
        if !client.quick_connect_enabled().await? {
            return Err(ServerMappingError::Disabled);
        }
        let started = client.initiate_quick_connect().await?;
        let id = Uuid::new_v4().to_string();
        self.pending
            .insert(
                id.clone(),
                PendingConnect {
                    user_id: user,
                    server_id,
                    secret: started.secret,
                },
            )
            .await;
        Ok(ConnectRequest {
            id,
            code: started.code,
        })
    }

    /// Save the mapping once the backend approved the request. Returns whether
    /// it did; an unapproved request can be polled again.
    pub(crate) async fn finish(
        &self,
        user: &UserId,
        server_id: ServerId,
        request_id: &str,
    ) -> Result<bool, ServerMappingError> {
        let secret = self
            .pending
            .get(request_id, user, server_id)
            .await
            .ok_or(ServerMappingError::MissingRequest)?;
        let (server, client) = self.backend(user, server_id).await?;
        if !client.quick_connect_state(&secret).await?.authenticated {
            return Ok(false);
        }
        // The request ID is one-use, including when redemption fails. Retrying requires
        // a new approval rather than racing two token writes for the same mapping.
        if !self.pending.claim(request_id).await {
            return Err(ServerMappingError::MissingRequest);
        }
        let login: jellyfin_api::models::AuthResponse =
            client.authenticate_with_quick_connect(&secret).await?;
        if login.access_token.is_empty() || login.user.id.is_empty() {
            return Err(ServerMappingError::IncompleteLogin);
        }
        let is_server_admin = self
            .services
            .server_storage
            .get_server_admin(server.id)
            .await
            .ok()
            .flatten()
            .is_some_and(|a| {
                login
                    .user
                    .name
                    .trim()
                    .eq_ignore_ascii_case(a.username.trim())
            });
        let is_backend_admin =
            login.user.policy.is_some_and(|p| p.is_administrator) || is_server_admin;
        let mapping_id = self
            .services
            .user_authorization
            .add_quick_connect_mapping(
                user,
                &server,
                &login.user.name,
                &login.user.id,
                &login.access_token,
            )
            .await?;
        if is_backend_admin {
            let _ = self
                .services
                .user_authorization
                .set_mapping_backend_admin(mapping_id, true)
                .await;
        }
        Ok(true)
    }

    async fn server(&self, id: ServerId) -> Result<Server, ServerMappingError> {
        let server = self.services.server_storage.get_server_by_id(id).await?;
        server.ok_or(ServerMappingError::MissingServer)
    }

    /// The server and a client that identifies as this user's mapping on it.
    async fn backend(
        &self,
        user: &UserId,
        server_id: ServerId,
    ) -> Result<(Server, JellyfinClient), ServerMappingError> {
        let server = self.server(server_id).await?;
        let device_id = mapping_device_id(&server, user);
        let client = backend_client(
            &self.services.reqwest_client,
            server.url.as_str(),
            device_id,
        )?;
        Ok((server, client))
    }
}
