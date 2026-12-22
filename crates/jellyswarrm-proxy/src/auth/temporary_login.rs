//! Short-lived sign-ins on a backend, to check a password or to act as the
//! administrator saved for a server. They never share a device with a client's
//! session, so closing one signs nobody else out.
use std::sync::Arc;

use jellyfin_api::{error::Error as BackendError, models::User, ClientInfo, JellyfinClient};

use crate::{
    domain::security::{decrypt_password, EncryptionError, HashedPassword, Password},
    servers::{Server, ServerStorageService},
};

/// Close it when done: the backend keeps the session otherwise.
pub(crate) struct TemporaryLogin {
    pub(crate) client: JellyfinClient,
    pub(crate) user: User,
}

/// A client for `server` that is not signed in. `purpose` names the device.
pub(crate) fn temporary_client(
    transport: &reqwest::Client,
    server: &Server,
    purpose: &str,
) -> Result<JellyfinClient, BackendError> {
    JellyfinClient::new_with_client(
        server.url.as_str(),
        ClientInfo {
            device_id: format!("jellyswarrm-{purpose}-{}", uuid::Uuid::new_v4()),
            ..crate::config::CLIENT_INFO.clone()
        },
        transport.clone(),
    )
}

impl TemporaryLogin {
    pub(crate) async fn open(
        transport: &reqwest::Client,
        server: &Server,
        purpose: &str,
        username: &str,
        password: &Password,
    ) -> Result<Self, BackendError> {
        let client = temporary_client(transport, server, purpose)?;
        let user = client
            .authenticate_by_name(username, password.as_str())
            .await?;
        Ok(Self { client, user })
    }

    pub(crate) fn is_administrator(&self) -> bool {
        let policy = self.user.policy.as_ref();
        policy.is_some_and(|policy| policy.is_administrator)
    }

    pub(crate) async fn close(self) {
        if let Err(error) = self.client.logout().await {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "Could not close a temporary backend session"
            );
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AdminLoginError {
    #[error("Failed to get admin creds: {0}")]
    Storage(#[from] sqlx::Error),
    #[error("No admin credentials")]
    NotConfigured,
    #[error("Failed to decrypt admin password")]
    Decryption(#[from] EncryptionError),
    #[error("Admin auth failed: {0}")]
    Backend(#[from] BackendError),
}

/// Signs in with the administrator account saved for a server.
#[derive(Clone)]
pub(crate) struct AdminLogins {
    servers: Arc<ServerStorageService>,
    key: HashedPassword,
    pub(crate) transport: reqwest::Client,
}

impl AdminLogins {
    pub(crate) fn new(
        servers: Arc<ServerStorageService>,
        key: HashedPassword,
        transport: reqwest::Client,
    ) -> Self {
        Self {
            servers,
            key,
            transport,
        }
    }

    pub(crate) async fn open(
        &self,
        server: &Server,
        purpose: &str,
    ) -> Result<TemporaryLogin, AdminLoginError> {
        let admin = self
            .servers
            .get_server_admin(server.id)
            .await?
            .ok_or(AdminLoginError::NotConfigured)?;
        let password = decrypt_password(&admin.password, &self.key)?;
        Ok(
            TemporaryLogin::open(&self.transport, server, purpose, &admin.username, &password)
                .await?,
        )
    }
}
