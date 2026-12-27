//! Short-lived sign-ins on a backend, to check a password or to act as the
//! administrator saved for a server. They never share a device with a client's
//! session, so closing one signs nobody else out.
use std::sync::Arc;

use jellyfin_api::{error::Error as BackendError, models::User, ClientInfo, JellyfinClient};
use jellyswarrm_media::ServerId;

use crate::{
    auth::service::CredentialFormat,
    domain::security::{EncryptionError, EncryptionKey, HashedPassword, Password},
    servers::{storage::ServerAdmin, Server, ServerStorageService},
};

/// A client for a server that is not signed in, known there as `device_id`.
pub(crate) fn backend_client(
    transport: &reqwest::Client,
    server_url: &str,
    device_id: String,
) -> Result<JellyfinClient, BackendError> {
    let info = ClientInfo {
        device_id,
        ..crate::config::CLIENT_INFO.clone()
    };
    JellyfinClient::new_with_client(server_url, info, transport.clone())
}

/// Like [`backend_client`], as a device of its own. `purpose` names it.
pub(crate) fn temporary_client(
    transport: &reqwest::Client,
    server: &Server,
    purpose: &str,
) -> Result<JellyfinClient, BackendError> {
    let device_id = format!("jellyswarrm-{purpose}-{}", uuid::Uuid::new_v4());
    backend_client(transport, server.url.as_str(), device_id)
}

/// Close it when done: the backend keeps the session otherwise.
pub(crate) struct TemporaryLogin {
    pub(crate) client: JellyfinClient,
    pub(crate) user: User,
    /// A saved Quick Connect token belongs to its mapping and must stay valid.
    pub(super) keeps_token: bool,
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
        Ok(Self {
            client,
            user,
            keeps_token: false,
        })
    }

    pub(crate) fn is_administrator(&self) -> bool {
        let policy = self.user.policy.as_ref();
        policy.is_some_and(|policy| policy.is_administrator)
    }

    pub(crate) async fn close(self) {
        if self.keeps_token {
            return;
        }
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

/// The administrator account saved for each server.
#[derive(Clone)]
pub(crate) struct AdminLogins {
    pub(super) servers: Arc<ServerStorageService>,
    admin_key: EncryptionKey,
    legacy_hash_key: EncryptionKey,
    legacy_raw_key: EncryptionKey,
    pub(super) transport: reqwest::Client,
}

impl AdminLogins {
    pub(crate) fn new(
        servers: Arc<ServerStorageService>,
        session_key: &[u8],
        admin_password: &Password,
        transport: reqwest::Client,
    ) -> Self {
        let admin_key = Self::key_from_session(session_key)
            .expect("persistent session_key must be at least 32 bytes");
        Self {
            servers,
            admin_key,
            legacy_hash_key: EncryptionKey::from_password(
                HashedPassword::from(admin_password).as_str(),
            ),
            legacy_raw_key: EncryptionKey::from_password(admin_password.as_str()),
            transport,
        }
    }

    /// Purpose-separated key encrypting saved backend admin accounts.
    pub(crate) fn key_from_session(session_key: &[u8]) -> Result<EncryptionKey, EncryptionError> {
        EncryptionKey::for_server_admins(session_key)
    }

    #[cfg(test)]
    pub(crate) fn key(session_key: &[u8]) -> EncryptionKey {
        Self::key_from_session(session_key).expect("valid test session key")
    }

    pub(crate) async fn decrypt_server_admin(
        &self,
        admin: &ServerAdmin,
    ) -> Result<Password, EncryptionError> {
        if admin.credential_format == CredentialFormat::SessionV1 {
            return self.admin_key.decrypt(&admin.password);
        }
        let plaintext = self
            .legacy_hash_key
            .decrypt(&admin.password)
            .or_else(|_| self.legacy_raw_key.decrypt(&admin.password))
            .or_else(|_| self.admin_key.decrypt(&admin.password))?;
        if let Ok(reencrypted) = self.admin_key.encrypt(&plaintext) {
            let _ = self
                .servers
                .upgrade_server_admin_credential(admin, &reencrypted)
                .await;
        }
        Ok(plaintext)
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
        let password = self.decrypt_server_admin(&admin).await?;
        Ok(
            TemporaryLogin::open(&self.transport, server, purpose, &admin.username, &password)
                .await?,
        )
    }

    /// Save an administrator account once the backend accepts it as one.
    pub(crate) async fn save(
        &self,
        server_id: ServerId,
        username: &str,
        password: &Password,
    ) -> Result<(), SaveAdminError> {
        let server = self.servers.get_server_by_id(server_id).await?;
        let server = server.ok_or(SaveAdminError::NotFound)?;
        let login =
            TemporaryLogin::open(&self.transport, &server, "admin-check", username, password)
                .await
                .map_err(SaveAdminError::Authentication)?;
        let is_administrator = login.is_administrator();
        login.close().await;
        if !is_administrator {
            return Err(SaveAdminError::NotAdministrator);
        }
        let encrypted = self.admin_key.encrypt(password)?;
        let servers = &self.servers;
        servers
            .add_server_admin(server_id, username, &encrypted)
            .await?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SaveAdminError {
    #[error("Server not found")]
    NotFound,
    #[error("User is not an administrator on this server")]
    NotAdministrator,
    #[error("Backend authentication failed")]
    Authentication(#[source] BackendError),
    #[error("Credential encryption failed")]
    Encryption(#[from] EncryptionError),
    #[error("Credential storage failed")]
    Storage(#[from] sqlx::Error),
}

#[cfg(test)]
mod tests {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use crate::{config::MediaStreamingMode, persistence::MIGRATOR};

    use super::*;

    #[tokio::test]
    async fn administrator_credentials_are_verified_encrypted_and_failure_atomic() {
        let upstream = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let registry = Arc::new(ServerStorageService::new(pool));
        let id = registry
            .add_server("Backend", &upstream.uri(), 100, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let master = "master-password".into();
        let session_key = [17u8; 64];
        let operation = AdminLogins::new(
            registry.clone(),
            &session_key,
            &master,
            reqwest::Client::new(),
        );
        Mock::given(method("POST")).and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken":"temporary-admin-token", "User":{"Id":"admin", "Name":"Admin", "Policy":{"IsAdministrator":true}}
            }))).expect(1).mount(&upstream).await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&upstream)
            .await;
        operation
            .save(id, "admin", &"saved-password".into())
            .await
            .unwrap();
        let saved = registry.get_server_admin(id).await.unwrap().unwrap();
        assert_eq!(saved.username, "admin");
        assert_eq!(
            AdminLogins::key(&session_key)
                .decrypt(&saved.password)
                .unwrap(),
            Password::from("saved-password")
        );
        upstream.verify().await;

        for policy in [
            serde_json::json!({"IsAdministrator":false}),
            serde_json::Value::Null,
        ] {
            upstream.reset().await;
            Mock::given(method("POST")).and(path("/Users/AuthenticateByName"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "AccessToken":"unprivileged-token", "User":{"Id":"ordinary", "Name":"User", "Policy":policy}
                }))).expect(1).mount(&upstream).await;
            Mock::given(method("POST"))
                .and(path("/Sessions/Logout"))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&upstream)
                .await;
            assert!(matches!(
                operation.save(id, "ordinary", &"wrong".into()).await,
                Err(SaveAdminError::NotAdministrator)
            ));
            let retained = registry.get_server_admin(id).await.unwrap().unwrap();
            assert_eq!(retained.username, "admin");
            assert_eq!(retained.password, saved.password);
            upstream.verify().await;
        }
        upstream.reset().await;
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&upstream)
            .await;
        let error = operation
            .save(id, "invalid", &"wrong".into())
            .await
            .unwrap_err();
        assert!(matches!(error, SaveAdminError::Authentication(_)));
        assert!(std::error::Error::source(&error)
            .unwrap()
            .is::<jellyfin_api::error::Error>());
        assert_eq!(
            registry
                .get_server_admin(id)
                .await
                .unwrap()
                .unwrap()
                .password,
            saved.password
        );
        assert!(registry.delete_server_admin(id).await.unwrap());
        assert!(!registry.delete_server_admin(id).await.unwrap());
        assert!(registry.get_server_admin(id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn missing_server_is_rejected_before_any_authentication() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let registry = Arc::new(ServerStorageService::new(pool));
        let operation = AdminLogins::new(
            registry,
            &[17u8; 64],
            &"master".into(),
            reqwest::Client::new(),
        );
        assert!(matches!(
            operation
                .save(ServerId::new(999), "admin", &"password".into())
                .await,
            Err(SaveAdminError::NotFound)
        ));
    }
}
