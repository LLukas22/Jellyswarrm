//! Link a local user to a backend account, with its password or by Quick Connect.
use jellyswarrm_media::ServerId;
use std::sync::Arc;

use jellyfin_api::JellyfinClient;
use uuid::Uuid;

use crate::{
    auth::{
        mapping_authentication::mapping_device_id,
        quick_connect::pending::{PendingConnect, PendingConnects},
        temporary_login::TemporaryLogin,
        UserAuthorizationService,
    },
    domain::{
        security::{HashedPassword, Password},
        user_id::UserId,
    },
    servers::{Server, ServerStorageService},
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
    servers: Arc<ServerStorageService>,
    authorization: Arc<UserAuthorizationService>,
    transport: reqwest::Client,
    encryption_key: HashedPassword,
    pending: PendingConnects,
}

impl ServerMappings {
    pub(crate) fn new(
        servers: Arc<ServerStorageService>,
        authorization: Arc<UserAuthorizationService>,
        transport: reqwest::Client,
        encryption_key: HashedPassword,
    ) -> Self {
        Self {
            servers,
            authorization,
            transport,
            encryption_key,
            pending: PendingConnects::default(),
        }
    }

    /// Save a password mapping once the backend accepts it. `key` encrypts it.
    pub(crate) async fn connect(
        &self,
        user_id: &str,
        server_id: ServerId,
        username: &str,
        password: &Password,
        key: &HashedPassword,
    ) -> Result<Server, ServerMappingError> {
        let server = self
            .servers
            .get_server_by_id(server_id)
            .await?
            .ok_or(ServerMappingError::MissingServer)?;
        TemporaryLogin::open(&self.transport, &server, "validation", username, password)
            .await?
            .close()
            .await;
        self.authorization
            .add_server_mapping(user_id, &server, username, password, Some(key))
            .await?;
        Ok(server)
    }

    pub(crate) async fn initiate(
        &self,
        user: UserId,
        server_id: ServerId,
    ) -> Result<ConnectRequest, ServerMappingError> {
        // Admins do not have a row in the local user table and cannot own mappings.
        if self.authorization.get_user_by_id(&user).await?.is_none() {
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
        self.authorization
            .add_quick_connect_mapping(
                user,
                &server,
                &login.user.name,
                &login.user.id,
                &login.access_token,
                &self.encryption_key,
            )
            .await?;
        Ok(true)
    }

    /// The server and a client that identifies as this user's mapping on it.
    async fn backend(
        &self,
        user: &UserId,
        server_id: ServerId,
    ) -> Result<(Server, JellyfinClient), ServerMappingError> {
        let server = self
            .servers
            .get_server_by_id(server_id)
            .await?
            .ok_or(ServerMappingError::MissingServer)?;
        let client = JellyfinClient::new_with_client(
            server.url.as_str(),
            jellyfin_api::ClientInfo {
                device_id: mapping_device_id(&server, user),
                ..crate::config::CLIENT_INFO.clone()
            },
            self.transport.clone(),
        )?;
        Ok((server, client))
    }
}
