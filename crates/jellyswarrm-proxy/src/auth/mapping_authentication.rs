//! Authenticate saved backend mappings and select credentials for new client sessions.
use crate::{
    auth::service::{LocalUser, MappingAuth, ServerMapping},
    protocol::models::User,
    servers::storage::Server,
};
use jellyfin_api::{ClientInfo, JellyfinClient};
use std::sync::Arc;

#[derive(thiserror::Error)]
pub(crate) enum MappingAuthenticationError {
    #[error("Mapping does not belong to this user and server")]
    WrongOwner,
    #[error("Not a Quick Connect mapping")]
    WrongKind,
    #[error("Backend account changed; reconnect with Quick Connect")]
    AccountChanged,
    #[error("Mapped server no longer exists")]
    MissingServer,
    #[error("Saved credential could not be decrypted")]
    Credential(#[from] crate::auth::service::MappingCredentialError),
    #[error("Backend authentication failed")]
    Backend(#[from] jellyfin_api::error::Error),
    #[error("Mapping storage failed")]
    Storage(#[from] sqlx::Error),
}
impl std::fmt::Debug for MappingAuthenticationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

pub(crate) struct MappingLogin {
    pub(crate) response: crate::protocol::models::AuthenticateResponse,
    pub(crate) guard: Option<UncommittedLogin>,
    pub(crate) username: String,
    pub(crate) password: Option<crate::domain::security::Password>,
}

/// Own a newly issued password token until its binding commits. Cancellation
/// of the request also retires it. Quick Connect tokens belong to the mapping.
pub(crate) struct UncommittedLogin {
    authorization: Arc<crate::auth::UserAuthorizationService>,
    pub(crate) retirement_id: i64,
}
impl Drop for UncommittedLogin {
    fn drop(&mut self) {
        // A successful binding deletes this reservation in its transaction.
        // Otherwise make cleanup eligible immediately. The durable deadline
        // also covers process exit or cancellation before this task runs.
        let authorization = self.authorization.clone();
        let id = self.retirement_id;
        tokio::spawn(async move {
            if let Err(error) = authorization.release_retirement(id).await {
                tracing::error!(
                    error = &error as &dyn std::error::Error,
                    "Could not advance pending logout"
                );
            }
        });
    }
}

/// Result of an upstream login, retaining the mapping that authorized the request.
pub(crate) struct BackendLogin {
    pub(crate) server: Server,
    pub(crate) mapping: Option<ServerMapping>,
    pub(crate) login: MappingLogin,
}

/// Independent authenticated identity over the shared transport. Each operation
/// gets a fresh client: credentials are never shared by username or mutated in
/// a process-global cache, and dropping this handle never revokes a durable
/// Quick Connect credential. Logout is an explicit session-lifecycle action.
pub(crate) struct AuthenticatedMapping {
    pub(crate) client: Arc<JellyfinClient>,
    pub(crate) user: jellyfin_api::models::User,
    pub(crate) system_info: jellyfin_api::models::PublicSystemInfo,
    credential_owner: CredentialOwner,
}

enum CredentialOwner {
    TemporarySession,
    SavedMapping,
}

impl AuthenticatedMapping {
    /// Finish temporary work explicitly. Durable mapping credentials are not
    /// owned by this operation and must never be revoked here.
    pub(crate) async fn close(self) {
        if matches!(self.credential_owner, CredentialOwner::TemporarySession) {
            if let Err(error) = self.client.logout().await {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "Could not close temporary backend session"
                );
            }
        }
    }
}

/// Owned handles, built once at startup; clones share the same services.
#[derive(Clone)]
pub(crate) struct MappingAuthenticator {
    authorization: Arc<crate::auth::UserAuthorizationService>,
    mapping_locks: moka::future::Cache<i64, Arc<tokio::sync::Mutex<()>>>,
    failed_bindings: moka::future::Cache<(i64, i64, chrono::DateTime<chrono::Utc>), ()>,
    transport: reqwest::Client,
    admin_password: crate::domain::security::Password,
}

impl MappingAuthenticator {
    fn mapped_password(
        &self,
        user: &LocalUser,
        mapping: &ServerMapping,
        verified_password: Option<&crate::domain::security::Password>,
    ) -> Result<crate::domain::security::Password, MappingAuthenticationError> {
        Ok(self.authorization.decrypt_server_mapping_password(
            mapping,
            &user.local_credential.mapping_key(),
            &(&self.admin_password).into(),
            verified_password,
            Some(&self.admin_password),
        )?)
    }

    /// Validate ambiguous legacy credentials remotely before the local password
    /// transaction. Temporary validation sessions are closed even if the later
    /// mapping upgrade fails. Callers must first verify the local password.
    pub(crate) async fn prepare_password_change(
        &self,
        user: &LocalUser,
        servers: &crate::servers::ServerStorageService,
        verified_password: &crate::domain::security::Password,
    ) -> Result<(), MappingAuthenticationError> {
        let mappings = self
            .authorization
            .upgrade_mappings_with_verified_password(
                &user.id,
                verified_password,
                Some(&self.admin_password),
            )
            .await?;
        for mapping in mappings {
            if mapping.credential_format != crate::auth::service::CredentialFormat::Legacy {
                continue;
            }
            let server = servers
                .get_server_by_id(mapping.server_id)
                .await?
                .ok_or(MappingAuthenticationError::MissingServer)?;
            self.validate_owner(user, &server, &mapping)?;
            let password = self.mapped_password(user, &mapping, Some(verified_password))?;
            let client = JellyfinClient::new_with_client(
                server.url.as_str(),
                ClientInfo {
                    device_id: format!("jellyswarrm-validation-{}", uuid::Uuid::new_v4()),
                    ..crate::config::CLIENT_INFO.clone()
                },
                self.transport.clone(),
            )?;
            client
                .authenticate_by_name(mapping.auth.username(), password.as_str())
                .await?;
            if let Err(error) = client.logout().await {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "Could not close temporary credential-validation session"
                );
            }
            self.authorization
                .upgrade_validated_password_mapping(&mapping, &password)
                .await?;
        }
        Ok(())
    }

    /// Change the password on every backend that shares the login password, then
    /// locally. If one step fails, the backends get their previous password back.
    /// Callers must first verify the local password; false means that it was
    /// changed in the meantime.
    pub(crate) async fn change_password(
        &self,
        user: &LocalUser,
        servers: &crate::servers::ServerStorageService,
        current: &crate::domain::security::Password,
        new: &crate::domain::security::Password,
    ) -> Result<bool, MappingAuthenticationError> {
        self.prepare_password_change(user, servers, current).await?;
        let mut locks = Vec::new();
        let mut mapping_ids = Vec::new();
        let mut backends = Vec::new();
        let mut attempted = 0;
        let result = async {
            // Sign in everywhere before changing anything, so an unavailable
            // server stops the change early.
            for mapping in self.authorization.list_server_mappings(&user.id).await? {
                if !matches!(mapping.auth, MappingAuth::Password { .. })
                    || self.mapped_password(user, &mapping, Some(current))? != *current
                {
                    continue;
                }
                let server = servers
                    .get_server_by_id(mapping.server_id)
                    .await?
                    .ok_or(MappingAuthenticationError::MissingServer)?;
                // Automatic logins wait instead of trying the replaced password.
                locks.push(self.mapping_lock(mapping.id).await.lock_owned().await);
                backends.push(self.authenticate(user, &server, &mapping).await?);
                mapping_ids.push(mapping.id);
            }
            for backend in &backends {
                attempted += 1;
                backend
                    .client
                    .change_password(current.as_str(), new.as_str())
                    .await?;
            }
            let credential = crate::auth::service::LocalCredential::from_password(new).await?;
            Ok(self
                .authorization
                .update_user_password_if_current(
                    user,
                    current,
                    &credential,
                    &self.admin_password,
                    new,
                    &mapping_ids,
                )
                .await?)
        }
        .await;
        if !matches!(result, Ok(true)) {
            for backend in &backends[..attempted] {
                match backend
                    .client
                    .change_password(new.as_str(), current.as_str())
                    .await
                {
                    // Forbidden: this backend still has its previous password.
                    Ok(()) | Err(jellyfin_api::error::Error::Forbidden) => {}
                    Err(error) => tracing::error!(
                        error = &error as &dyn std::error::Error,
                        server = backend.system_info.server_name,
                        "Could not restore the previous password"
                    ),
                }
            }
        }
        for backend in backends {
            backend.close().await;
        }
        result
    }

    pub(crate) async fn authenticate_password(
        &self,
        server: &Server,
        username: &str,
        password: &crate::domain::security::Password,
        client_info: ClientInfo,
    ) -> Result<MappingLogin, MappingAuthenticationError> {
        let client = JellyfinClient::new_with_client(
            server.url.as_str(),
            client_info,
            self.transport.clone(),
        )?;
        let response: crate::protocol::models::AuthenticateResponse = client
            .authenticate_by_name_typed(username, password.as_str())
            .await?;
        // Jellyfin issues the token before SQLite can record it. Once this write
        // commits, retirement survives a process exit even before binding.
        let retirement_id = match self
            .authorization
            .reserve_retirement(server.url.as_str(), &response.access_token)
            .await
        {
            Ok(id) => id,
            Err(error) => {
                client.with_token(response.access_token).await;
                if client.logout().await.is_err() {
                    tracing::warn!("Could not retire password login after storage failure");
                }
                return Err(error.into());
            }
        };
        Ok(MappingLogin {
            guard: Some(UncommittedLogin {
                authorization: self.authorization.clone(),
                retirement_id,
            }),
            response,
            username: username.to_owned(),
            password: Some(password.clone()),
        })
    }
    pub(crate) fn new(
        authorization: Arc<crate::auth::UserAuthorizationService>,
        transport: reqwest::Client,
        admin_password: crate::domain::security::Password,
    ) -> Self {
        Self {
            authorization,
            mapping_locks: moka::future::Cache::builder()
                .time_to_idle(std::time::Duration::from_secs(3600))
                .build(),
            failed_bindings: moka::future::Cache::builder()
                .time_to_live(std::time::Duration::from_secs(600))
                .build(),
            transport,
            admin_password,
        }
    }

    /// The lock that serializes password attempts for one mapping.
    async fn mapping_lock(&self, mapping_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.mapping_locks
            .get_with(mapping_id, async { Default::default() })
            .await
    }

    /// Let automatic logins wait for an explicit sign-in on this mapping. A
    /// sign-in itself never waits here: the holder may be another device whose
    /// login hangs.
    pub(crate) async fn try_lock_mapping(
        &self,
        mapping_id: i64,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.mapping_lock(mapping_id).await.try_lock_owned().ok()
    }

    pub(crate) async fn logout_login(&self, token: &str) -> Result<(), sqlx::Error> {
        self.authorization.revoke_login(token).await
    }

    pub(crate) async fn logout_worker(&self) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        let mut changed = self.authorization.session_changes.subscribe();
        loop {
            tokio::select! {_=tick.tick()=>{},_=changed.changed()=>{}}
            if let Err(error) = self.drain_logouts().await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Failed to process upstream logouts"
                );
            }
        }
    }

    pub(crate) async fn drain_logouts(&self) -> Result<(), sqlx::Error> {
        let pool = &self.authorization.pool;
        // Even a zero-row DELETE or UPDATE competes for SQLite's writer slot.
        // Leave an empty queue or a queue in backoff entirely read-only.
        let (cleanup, due): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM pending_upstream_logouts
                    WHERE created_at < unixepoch()-604800
                       OR NOT EXISTS (SELECT 1 FROM servers WHERE url=server_url)),
                    EXISTS(SELECT 1 FROM pending_upstream_logouts WHERE next_attempt<=unixepoch())",
        )
        .fetch_one(pool)
        .await?;
        if cleanup {
            sqlx::query(
                "DELETE FROM pending_upstream_logouts WHERE created_at < unixepoch()-604800
                 OR NOT EXISTS (SELECT 1 FROM servers WHERE url=server_url)",
            )
            .execute(pool)
            .await?;
        }
        if !due {
            return Ok(());
        }
        loop {
            // Claim the entry before network I/O. A lost acknowledgement or a
            // stopped worker leaves it eligible for another idempotent attempt.
            let row: Option<(i64, String, String)> = sqlx::query_as(
                "UPDATE pending_upstream_logouts SET attempts=attempts+1,
                    next_attempt=unixepoch()+min(3600,60*(1 << min(attempts,6)))
                 WHERE id=(SELECT id FROM pending_upstream_logouts
                           WHERE next_attempt<=unixepoch() ORDER BY id LIMIT 1)
                 RETURNING id,server_url,encrypted_token",
            )
            .fetch_optional(pool)
            .await?;
            let Some((id, url, encrypted)) = row else {
                break;
            };
            let token = match self.authorization.decrypt_session_token(encrypted) {
                Ok(token) => token,
                Err(_) => {
                    tracing::warn!(logout_id = id, "Could not decrypt queued logout");
                    continue;
                }
            };
            let client = match JellyfinClient::new_with_client(
                &url,
                crate::config::CLIENT_INFO.clone(),
                self.transport.clone(),
            ) {
                Ok(client) => client,
                Err(_) => {
                    tracing::warn!(logout_id = id, "Invalid queued logout URL");
                    continue;
                }
            };
            client.with_token(token).await;
            match client.logout().await {
                Ok(()) | Err(jellyfin_api::error::Error::Unauthorized) => {
                    sqlx::query("DELETE FROM pending_upstream_logouts WHERE id=?")
                        .bind(id)
                        .execute(pool)
                        .await?;
                }
                Err(error) => {
                    let error = &error as &dyn std::error::Error;
                    tracing::warn!(logout_id = id, url, error, "Will retry upstream logout")
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn ensure_key_sessions(
        &self,
        user: &LocalUser,
        login_id: i64,
        servers: &crate::servers::ServerStorageService,
    ) -> Result<(), sqlx::Error> {
        self.ensure_sessions(user, login_id, servers, false).await
    }

    pub(crate) async fn ensure_sessions(
        &self,
        user: &LocalUser,
        login_id: i64,
        servers: &crate::servers::ServerStorageService,
        library_request: bool,
    ) -> Result<(), sqlx::Error> {
        use crate::domain::ids::ServerId;
        let bindings = self
            .authorization
            .session_bindings(&user.id, login_id)
            .await?;
        let mut usable = false;
        let mut missing = Vec::new();
        for &(mapping_id, server_id, rejected, bound, updated_at) in bindings.iter() {
            if servers
                .server_status(ServerId::new(server_id))
                .await
                .is_healthy()
            {
                usable |= bound;
                if !bound
                    && !rejected
                    && !self
                        .failed_bindings
                        .contains_key(&(login_id, mapping_id, updated_at))
                {
                    missing.push(mapping_id);
                }
            }
        }

        // Give a library refresh one shared budget to include fast new servers.
        // Existing playback never waits for another server to sign in.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        for mapping_id in missing {
            // Serialize password attempts across logins for this mapping.
            let lock = self.mapping_lock(mapping_id).await;
            let guard = if usable && !library_request {
                let Ok(guard) = lock.clone().try_lock_owned() else {
                    continue;
                };
                Some(guard)
            } else {
                None
            };
            let service = self.clone();
            let user = user.clone();
            // Finish recording a rejection even if the initiating request disconnects.
            let task = tokio::spawn(async move {
                // Even if the request times out, each device gets its turn.
                let _guard = match guard {
                    Some(guard) => guard,
                    None => lock.lock_owned().await,
                };
                service
                    .bind_mapping(&user, login_id, mapping_id)
                    .await
                    .inspect_err(|error| {
                        tracing::warn!(
                            error = error as &dyn std::error::Error,
                            mapping_id,
                            "Failed to bind mapped server"
                        );
                    })
            });
            if !usable {
                task.await.map_err(|_| sqlx::Error::WorkerCrashed)??;
            } else if library_request {
                // Dropping a timed-out handle detaches the login so it can finish.
                let _ = tokio::time::timeout_at(deadline, task).await;
            }
        }
        Ok(())
    }

    async fn bind_mapping(
        &self,
        user: &LocalUser,
        login_id: i64,
        mapping_id: i64,
    ) -> Result<(), sqlx::Error> {
        let _changed = crate::auth::service::AuthChange;
        use sqlx::{FromRow, Row};
        let pool = &self.authorization.pool;
        // Recheck under the mapping lock. Another login may have observed a rejection.
        let row = sqlx::query(
            "SELECT m.*, l.device_id, l.client, l.device, l.version, l.api_key_id, s.name AS server_name,
                    s.url AS server_url_full, s.priority, s.media_streaming_mode,
                    s.created_at AS server_created_at,s.updated_at AS server_updated_at
             FROM client_logins l JOIN server_mappings m ON m.user_id=l.user_id
             JOIN servers s ON s.id=m.server_id
             WHERE l.user_id=? AND l.id=?
             AND m.id=? AND NOT m.key_password_rejected
             AND NOT EXISTS(SELECT 1 FROM login_sessions a WHERE a.login_id=l.id AND a.mapping_id=m.id)")
            .bind(&user.id)
            .bind(login_id)
            .bind(mapping_id)
            .fetch_optional(pool)
            .await?;
        let Some(row) = row else { return Ok(()) };
        let mapping = ServerMapping::from_row(&row)?;
        let server = Server::from_session_join_row(&row)?;
        // Use the original login metadata, never headers from a later request.
        let device = crate::protocol::authorization::Authorization {
            client: row.try_get("client")?,
            device: row.try_get("device")?,
            device_id: row.try_get("device_id")?,
            version: row.try_get("version")?,
            token: None,
        };
        let player = row.try_get::<Option<i64>, _>("api_key_id")?.is_none();
        let _device_guard = if player {
            self.authorization.lock_preserved_device(&device).await
        } else {
            None
        };
        if _device_guard.is_some()
            && !self
                .authorization
                .login_exists(&user.id, Some(login_id))
                .await?
        {
            return Ok(());
        }
        let device = if player {
            self.authorization.upstream_login_device(&device)
        } else {
            device
        };
        let info = ClientInfo {
            device_id: device.device_id.clone(),
            client: device.client,
            device: device.device,
            version: device.version,
        };
        let Some(login) = self
            .automatic_login(user, &server, &mapping, info, login_id)
            .await?
        else {
            return Ok(());
        };
        let backend = BackendLogin {
            server,
            mapping: Some(mapping),
            login,
        };
        self.authorization
            .attach_backend(user, login_id, &device.device_id, &backend)
            .await?;
        Ok(())
    }

    async fn automatic_login(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
        info: ClientInfo,
        login_id: i64,
    ) -> Result<Option<MappingLogin>, sqlx::Error> {
        let mapping_id = mapping.id;
        let attempt = (login_id, mapping_id, mapping.updated_at);
        if self.failed_bindings.contains_key(&attempt) {
            return Ok(None);
        }
        match self
            .authenticate_login(user, server, mapping, None, info)
            .await
        {
            Ok(login) => Ok(Some(login)),
            Err(MappingAuthenticationError::Storage(error)) => Err(error),
            Err(MappingAuthenticationError::Backend(
                jellyfin_api::error::Error::AuthenticationFailed(_),
            )) => {
                if let MappingAuth::Password { username, password } = &mapping.auth {
                    // A response for a superseded credential must not block its replacement.
                    let updated = sqlx::query(
                        "UPDATE server_mappings SET key_password_rejected=TRUE
                         WHERE id=? AND auth_method='password' AND mapped_username=? AND mapped_password=?",
                    )
                    .bind(mapping_id)
                    .bind(username)
                    .bind(password.as_str())
                    .execute(&self.authorization.pool)
                    .await?;
                    if updated.rows_affected() > 0 {
                        drop(crate::auth::service::AuthChange);
                        tracing::warn!(mapping_id, "Jellyfin rejected the saved password. Update the mapping to resume automatic sign-in");
                    }
                }
                Ok(None)
            }
            Err(_) => {
                self.failed_bindings.insert(attempt, ()).await;
                Ok(None)
            }
        }
    }

    /// The catalog owns its temporary Jellyfin login. Never mint a proxy login
    /// or share the device ID (and therefore logout) of an interactive player.
    pub(crate) async fn index_login(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
    ) -> Result<
        Option<(
            crate::auth::service::AuthorizationSession,
            Option<UncommittedLogin>,
        )>,
        sqlx::Error,
    > {
        let lock = self.mapping_lock(mapping.id).await;
        let _guard = lock.lock().await;
        let current = sqlx::query_as::<_, ServerMapping>(
            "SELECT m.* FROM server_mappings m JOIN servers s ON s.id=m.server_id
             WHERE m.id=? AND m.user_id=? AND m.server_id=? AND s.url=? AND NOT m.key_password_rejected"
        ).bind(mapping.id).bind(&user.id).bind(server.id.as_i64()).bind(server.url.as_str())
          .fetch_optional(&self.authorization.pool).await?;
        if !current.is_some_and(|m| m.auth == mapping.auth) {
            return Ok(None);
        }
        let info = ClientInfo {
            device_id: match mapping.auth {
                MappingAuth::QuickConnect { .. } => mapping_device_id(server, &user.id),
                MappingAuth::Password { .. } => format!("catalog-{}", uuid::Uuid::new_v4()),
            },
            ..crate::config::CLIENT_INFO.clone()
        };
        let Some(login) = self
            .automatic_login(user, server, mapping, info.clone(), 0)
            .await?
        else {
            return Ok(None);
        };
        let session = crate::auth::service::AuthorizationSession {
            user_id: user.id.clone(),
            device: crate::protocol::device::Device {
                client: info.client,
                device: info.device,
                device_id: info.device_id,
                version: info.version,
            },
            upstream_device_id: None,
            jellyfin_token: login.response.access_token,
            original_user_id: login.response.user.id,
        };
        Ok(Some((session, login.guard)))
    }

    fn validate_owner(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
    ) -> Result<(), MappingAuthenticationError> {
        if mapping.user_id != user.id || mapping.server_id != server.id {
            return Err(MappingAuthenticationError::WrongOwner);
        }
        Ok(())
    }

    async fn validated_token(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
    ) -> Result<(String, User), MappingAuthenticationError> {
        self.validate_owner(user, server, mapping)?;
        let MappingAuth::QuickConnect {
            backend_user_id, ..
        } = &mapping.auth
        else {
            return Err(MappingAuthenticationError::WrongKind);
        };
        let token = self
            .authorization
            .decrypt_mapping_token(
                mapping,
                &user.local_credential.mapping_key(),
                &(&self.admin_password).into(),
            )
            .map_err(MappingAuthenticationError::Credential)?;
        let client = JellyfinClient::new_with_client(
            server.url.as_str(),
            ClientInfo {
                device_id: mapping_device_id(server, &user.id),
                ..crate::config::CLIENT_INFO.clone()
            },
            self.transport.clone(),
        )
        .map_err(MappingAuthenticationError::Backend)?;
        client.with_token(token.clone()).await;
        let remote: User = client
            .get_me_typed()
            .await
            .map_err(MappingAuthenticationError::Backend)?;
        if remote.id != *backend_user_id {
            return Err(MappingAuthenticationError::AccountChanged);
        }
        Ok((token, remote))
    }

    /// The caller must have verified the local credential before supplying its
    /// plaintext as a legacy decryption candidate. This operation authenticates
    /// remotely but leaves local session registration to the application.
    pub(crate) async fn authenticate_login(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
        verified_password: Option<&crate::domain::security::Password>,
        client_info: ClientInfo,
    ) -> Result<MappingLogin, MappingAuthenticationError> {
        self.validate_owner(user, server, mapping)?;
        if matches!(mapping.auth, MappingAuth::QuickConnect { .. }) {
            let (token, remote) = self.validated_token(user, server, mapping).await?;
            return Ok(MappingLogin {
                guard: None,
                username: mapping.auth.username().to_owned(),
                password: None,
                response: crate::protocol::models::AuthenticateResponse {
                    server_id: remote.server_id.clone(),
                    session_info: crate::protocol::models::SessionInfo {
                        user_id: remote.id.clone(),
                        user_name: remote.name.clone(),
                        server_id: remote.server_id.clone(),
                        extra: Default::default(),
                    },
                    user: remote,
                    access_token: token,
                },
            });
        }
        let password = self.mapped_password(user, mapping, verified_password)?;
        self.authenticate_password(server, mapping.auth.username(), &password, client_info)
            .await
    }

    pub(crate) async fn authenticate(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
    ) -> Result<AuthenticatedMapping, MappingAuthenticationError> {
        self.validate_owner(user, server, mapping)?;
        let client = Arc::new(
            JellyfinClient::new_with_client(
                server.url.as_str(),
                ClientInfo {
                    device_id: match mapping.auth {
                        MappingAuth::Password { .. } => format!(
                            "{}-{}",
                            mapping_device_id(server, &user.id),
                            uuid::Uuid::new_v4()
                        ),
                        MappingAuth::QuickConnect { .. } => mapping_device_id(server, &user.id),
                    },
                    ..crate::config::CLIENT_INFO.clone()
                },
                self.transport.clone(),
            )
            .map_err(MappingAuthenticationError::Backend)?,
        );
        let system_info = client
            .get_public_system_info()
            .await
            .map_err(MappingAuthenticationError::Backend)?;
        let remote_user = match &mapping.auth {
            MappingAuth::QuickConnect { .. } => {
                let (token, remote_user) = self.validated_token(user, server, mapping).await?;
                client.with_token(token).await;
                jellyfin_api::models::User {
                    id: remote_user.id,
                    name: remote_user.name,
                    server_id: Some(remote_user.server_id),
                    policy: None,
                }
            }
            MappingAuth::Password { .. } => {
                let password = self.mapped_password(user, mapping, None)?;
                let remote_user = client
                    .authenticate_by_name(mapping.auth.username(), password.as_str())
                    .await
                    .map_err(MappingAuthenticationError::Backend)?;
                if mapping.credential_format == crate::auth::service::CredentialFormat::Legacy {
                    if let Err(error) = self
                        .authorization
                        .upgrade_validated_password_mapping(mapping, &password)
                        .await
                    {
                        let _ = client.logout().await;
                        return Err(MappingAuthenticationError::Storage(error));
                    }
                }
                remote_user
            }
        };
        Ok(AuthenticatedMapping {
            client,
            user: remote_user,
            system_info,
            credential_owner: match mapping.auth {
                MappingAuth::Password { .. } => CredentialOwner::TemporarySession,
                MappingAuth::QuickConnect { .. } => CredentialOwner::SavedMapping,
            },
        })
    }
}

pub(crate) fn mapping_device_id(server: &Server, user_id: &str) -> String {
    format!("jellyswarrm-{}-{}", server.id, user_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::service::UserAuthorizationService, config::AppConfig, persistence::MIGRATOR,
    };
    use std::sync::Arc;
    use wiremock::{
        matchers::{header_regex, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn logout_backoff_needs_no_writer_and_still_retires_expired_entries() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let auth = MappingAuthenticator::new(
            Arc::new(UserAuthorizationService::new(pool.clone())),
            reqwest::Client::new(),
            AppConfig::default().password,
        );
        sqlx::query("INSERT INTO servers(name,url) VALUES('Backend','http://example.test')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO pending_upstream_logouts(server_url, encrypted_token, next_attempt)
            VALUES('http://example.test','token',unixepoch()+3600)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("PRAGMA query_only=ON")
            .execute(&pool)
            .await
            .unwrap();
        auth.drain_logouts().await.unwrap();
        sqlx::query("PRAGMA query_only=OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE pending_upstream_logouts SET created_at=0")
            .execute(&pool)
            .await
            .unwrap();
        auth.drain_logouts().await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_upstream_logouts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn client_login_accepts_verified_legacy_password_without_registering_a_session() {
        use crate::{
            auth::service::CredentialFormat,
            domain::security::{encrypt_password, HashedPassword},
        };
        use wiremock::matchers::body_json;
        let backend = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let authorization = UserAuthorizationService::new(pool.clone());
        let local_password = "local-password".into();
        let user = authorization
            .create_user("local", &local_password)
            .await
            .unwrap();
        let server = Server::from_row(
            sqlx::query(
                "INSERT INTO servers (name, url, priority) VALUES ('Backend', ?, 100) RETURNING *",
            )
            .bind(backend.uri())
            .fetch_one(&pool)
            .await
            .unwrap(),
        )
        .unwrap();
        // Historic mappings could use raw local-password key material, rather
        // than the stored verifier. Only a verified login may supply that key.
        let mapping = ServerMapping {
            id: 1,
            user_id: user.id.clone(),
            server_id: server.id,
            server_url: backend.uri(),
            auth: MappingAuth::Password {
                username: "Remote".into(),
                password: encrypt_password(
                    &"remote-password".into(),
                    &HashedPassword::from_hashed("local-password".into()),
                )
                .unwrap(),
            },
            credential_format: CredentialFormat::Legacy,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        Mock::given(method("POST")).and(path("/Users/AuthenticateByName"))
            .and(body_json(serde_json::json!({"Username":"Remote", "Pw":"remote-password"})))
            .and(header_regex("authorization", "DeviceId=\\\"client-device\\\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "User":{"Id":"remote-id", "Name":"Remote", "ServerId":"backend", "Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}},
                "AccessToken":"new-client-token", "ServerId":"backend", "SessionInfo":{"UserId":"remote-id","UserName":"Remote","ServerId":"backend"}
            }))).expect(1).mount(&backend).await;
        let authenticator = MappingAuthenticator::new(
            Arc::new(authorization.clone()),
            reqwest::Client::new(),
            "admin".into(),
        );
        let login = authenticator
            .authenticate_login(
                &user,
                &server,
                &mapping,
                Some(&local_password),
                ClientInfo {
                    device_id: "client-device".into(),
                    ..ClientInfo::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(login.response.access_token, "new-client-token");
        assert_eq!(login.username, "Remote");
        assert_eq!(login.password.unwrap().as_str(), "remote-password");
        assert!(authorization
            .list_server_mappings(&user.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(backend.received_requests().await.unwrap().len(), 1);
        backend.verify().await;
    }

    #[test]
    fn authentication_errors_keep_credential_causes_without_exposing_them() {
        use std::error::Error;
        let error = MappingAuthenticationError::Credential(
            crate::auth::service::MappingCredentialError::Encryption(
                crate::domain::security::EncryptionError::PasswordDecryptionFailed,
            ),
        );
        let cause = error.source().unwrap();
        assert!(cause
            .downcast_ref::<crate::auth::service::MappingCredentialError>()
            .is_some());
        assert!(cause
            .source()
            .unwrap()
            .downcast_ref::<crate::domain::security::EncryptionError>()
            .is_some());
        assert_eq!(error.to_string(), "Saved credential could not be decrypted");
    }

    #[tokio::test]
    async fn validates_token_and_original_backend_account() {
        let upstream = MockServer::start().await;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let config = AppConfig::default();
        let mapping_key =
            crate::domain::security::MappingEncryptionKey::from_session_key(&config.session_key)
                .unwrap();
        let authorization = UserAuthorizationService::with_mapping_key(
            pool.clone(),
            mapping_key,
            (&config.password).into(),
        );
        let authenticator = MappingAuthenticator::new(
            Arc::new(authorization.clone()),
            reqwest::Client::new(),
            config.password,
        );
        let server = Server::from_row(
            sqlx::query(
                "INSERT INTO servers (name, url, priority) VALUES ('Backend', ?, 100) RETURNING *",
            )
            .bind(upstream.uri())
            .fetch_one(&pool)
            .await
            .unwrap(),
        )
        .unwrap();
        let local = authorization
            .create_user("local", &"password".into())
            .await
            .unwrap();
        authorization
            .add_quick_connect_mapping(
                &local.id,
                &server,
                "Remote",
                "backend-id",
                "saved-token",
                &local.local_credential.mapping_key(),
            )
            .await
            .unwrap();
        let mapping = authorization
            .get_server_mapping(&local.id, &server)
            .await
            .unwrap()
            .unwrap();

        Mock::given(method("GET"))
            .and(path("/Users/Me"))
            .and(header_regex("authorization", "Token=\\\"saved-token\\\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Id": "backend-id", "Name": "Remote", "ServerId": "upstream",
                "Policy": { "IsAdministrator": false, "SyncPlayAccess": "None" }
            })))
            .mount(&upstream)
            .await;
        let (token, remote) = authenticator
            .validated_token(&local, &server, &mapping)
            .await
            .unwrap();
        assert_eq!(token, "saved-token");
        assert_eq!(remote.id, "backend-id");

        Mock::given(method("GET"))
            .and(path("/System/Info/Public"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&upstream)
            .await;
        let first = authenticator
            .authenticate(&local, &server, &mapping)
            .await
            .unwrap();
        let second = authenticator
            .authenticate(&local, &server, &mapping)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&first.client, &second.client));
        first.client.with_token("changed-token".into()).await;
        assert_eq!(
            second.client.get_token().await.as_deref(),
            Some("saved-token")
        );
        first.close().await;
        second.close().await;
        assert!(upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.url.path() != "/Sessions/Logout"));
        let mut wrong_owner = local.clone();
        wrong_owner.id = "another-local-user".into();
        let before = upstream.received_requests().await.unwrap().len();
        assert!(authenticator
            .authenticate(&wrong_owner, &server, &mapping)
            .await
            .is_err());
        assert_eq!(upstream.received_requests().await.unwrap().len(), before);

        upstream.reset().await;
        Mock::given(method("GET"))
            .and(path("/Users/Me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Id": "different-id", "Name": "Different", "ServerId": "upstream",
                "Policy": { "IsAdministrator": false, "SyncPlayAccess": "None" }
            })))
            .mount(&upstream)
            .await;
        assert!(authenticator
            .validated_token(&local, &server, &mapping)
            .await
            .is_err());

        upstream.reset().await;
        authorization
            .add_server_mapping(
                &local.id,
                &server,
                "Remote",
                &"password".into(),
                Some(&local.local_credential.mapping_key()),
            )
            .await
            .unwrap();
        let mapping = authorization
            .get_server_mapping(&local.id, &server)
            .await
            .unwrap()
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/System/Info/Public"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&upstream)
            .await;
        Mock::given(method("POST")).and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"AccessToken":"temporary", "User":{"Id":"backend-id", "Name":"Remote"}})))
            .mount(&upstream).await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&upstream)
            .await;
        let first = authenticator
            .authenticate(&local, &server, &mapping)
            .await
            .unwrap();
        let second = authenticator
            .authenticate(&local, &server, &mapping)
            .await
            .unwrap();
        let requests = upstream.received_requests().await.unwrap();
        let logins: Vec<_> = requests
            .iter()
            .filter(|request| request.url.path() == "/Users/AuthenticateByName")
            .collect();
        assert_eq!(logins.len(), 2);
        assert_ne!(
            logins[0].headers["authorization"],
            logins[1].headers["authorization"]
        );
        first.close().await;
        second.close().await;
    }
}
