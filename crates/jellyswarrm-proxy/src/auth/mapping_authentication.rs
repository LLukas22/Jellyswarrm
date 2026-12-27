//! Authenticate saved backend mappings and select credentials for new client sessions.
use std::sync::Arc;

use jellyfin_api::{ClientInfo, JellyfinClient};

use crate::{
    auth::{
        service::{
            AuthChange, AuthorizationSession, CredentialFormat, LocalCredential, LocalUser,
            MappingAuth, ServerMapping, SessionBinding, UserAuthorizationService,
        },
        temporary_login::{backend_client, TemporaryLogin},
    },
    domain::security::{EncryptedPassword, EncryptionError, Password},
    error::ApplicationError,
    protocol::{
        authorization::Authorization,
        caller::Device,
        models::{AuthenticateResponse, SessionInfo, User},
    },
    servers::{storage::Server, ServerStorageService},
};

#[derive(thiserror::Error)]
pub(crate) enum MappingAuthenticationError {
    #[error("No mapping found for user on this server")]
    NotMapped,
    #[error("Mapping does not belong to this user and server")]
    WrongOwner,
    #[error("Backend account changed; reconnect with Quick Connect")]
    AccountChanged,
    #[error("Mapped server no longer exists")]
    MissingServer,
    #[error("Saved credential could not be decrypted")]
    Credential(#[from] EncryptionError),
    #[error("Backend authentication failed")]
    Backend(#[from] jellyfin_api::error::Error),
    #[error("Mapping storage failed")]
    Storage(#[from] sqlx::Error),
}
crate::domain::debug_as_display!(MappingAuthenticationError);

/// An accepted login that is not stored yet.
pub(crate) struct MappingLogin {
    pub(crate) response: AuthenticateResponse,
    pub(crate) guard: Option<UncommittedLogin>,
    pub(crate) username: String,
    /// None for Quick Connect.
    pub(crate) password: Option<Password>,
}

/// Own a newly issued password token until its binding commits. Cancellation
/// of the request also retires it. Quick Connect tokens belong to the mapping.
pub(crate) struct UncommittedLogin {
    authorization: Arc<UserAuthorizationService>,
    pub(crate) retirement_id: i64,
}
impl UncommittedLogin {
    /// Keep a login that belongs to no client signed in. Without this it ends
    /// after an hour, also if the proxy is killed.
    pub(crate) async fn stay_signed_in(&self) -> Result<(), sqlx::Error> {
        self.authorization
            .postpone_retirement(self.retirement_id)
            .await
    }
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

/// A backend account during a password change.
struct ChangingAccount {
    server: Server,
    client: JellyfinClient,
    /// Dropping it queues the logout, which is retried while the server is down.
    _guard: Option<UncommittedLogin>,
    step: ChangeStep,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeStep {
    SignedIn,
    /// Until the backend answers, it can have either password.
    Requested,
    Changed,
}

/// Signs in with saved backend mappings. Built once at startup; clones share
/// the same services.
#[derive(Clone)]
pub(crate) struct MappingAuthenticator {
    authorization: Arc<UserAuthorizationService>,
    mapping_locks: moka::future::Cache<i64, Arc<tokio::sync::Mutex<()>>>,
    failed_bindings: moka::future::Cache<(i64, i64, chrono::DateTime<chrono::Utc>), ()>,
    transport: reqwest::Client,
}

impl MappingAuthenticator {
    pub(crate) fn new(
        authorization: Arc<UserAuthorizationService>,
        transport: reqwest::Client,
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
        }
    }

    /// Validate ambiguous legacy credentials remotely before the local password
    /// transaction. Callers must first verify the local password.
    pub(crate) async fn prepare_password_change(
        &self,
        user_id: &str,
        servers: &ServerStorageService,
        verified_password: &Password,
    ) -> Result<(), MappingAuthenticationError> {
        let users = &self.authorization;
        let mappings = users.list_upgraded_mappings(user_id, Some(verified_password));
        for mapping in mappings.await? {
            if mapping.credential_format == CredentialFormat::Legacy {
                let server = servers.get_server_by_id(mapping.server_id).await?;
                let server = server.ok_or(MappingAuthenticationError::MissingServer)?;
                let login = self.authenticate(&server, &mapping, Some(verified_password));
                login.await?.close().await;
            }
        }
        Ok(())
    }

    /// Change the password on every backend that shares the login password, then
    /// locally. If a step fails, the backends get their previous password back.
    /// Callers must first verify the local password; false means that it was
    /// changed in the meantime.
    pub(crate) async fn change_password(
        &self,
        user: &LocalUser,
        servers: &ServerStorageService,
        current: &Password,
        new: &Password,
    ) -> Result<bool, MappingAuthenticationError> {
        self.prepare_password_change(&user.id, servers, current)
            .await?;
        let users = &self.authorization;
        let mut own = users.list_server_mappings(&user.id).await?;
        own.retain(|own| users.uses_password(user, own, own.auth.username(), current));
        // Other users can have linked the same backend accounts.
        let mut mappings = Vec::new();
        for own in &own {
            let shared = users.mappings_with_password(own.server_id, own.auth.username(), current);
            mappings.extend(shared.await?);
        }
        // Automatic logins wait instead of trying the replaced password. The
        // order keeps two changes from waiting for each other.
        mappings.sort_unstable_by_key(|mapping| mapping.id);
        let mut locks = Vec::with_capacity(mappings.len());
        for mapping in &mappings {
            locks.push(self.mapping_lock(mapping.id).await.lock_owned().await);
        }

        let mut accounts = Vec::with_capacity(own.len());
        let result = async {
            // Sign in everywhere before changing anything, so an unavailable
            // server stops the change early.
            for own in &own {
                let server = servers.get_server_by_id(own.server_id).await?;
                let server = server.ok_or(MappingAuthenticationError::MissingServer)?;
                let account = self.start_password_change(server, own.auth.username(), current);
                accounts.push(account.await?);
            }
            for account in &mut accounts {
                account.step = ChangeStep::Requested;
                let changed = account
                    .client
                    .change_password(current.as_str(), new.as_str());
                changed.await?;
                account.step = ChangeStep::Changed;
            }
            let credential = LocalCredential::from_password(new).await?;
            let changed = users.replace_credential(user, current, new, &credential, &mappings);
            Ok(changed.await?)
        }
        .await;
        if !matches!(result, Ok(true)) {
            for account in &accounts {
                self.undo_password_change(account, &mappings, current, new)
                    .await;
            }
        }
        result
    }

    async fn start_password_change(
        &self,
        server: Server,
        username: &str,
        password: &Password,
    ) -> Result<ChangingAccount, MappingAuthenticationError> {
        let info = ClientInfo {
            device_id: format!("jellyswarrm-password-{}", uuid::Uuid::new_v4()),
            ..crate::config::CLIENT_INFO.clone()
        };
        let (url, transport) = (server.url.as_str(), self.transport.clone());
        let client = JellyfinClient::new_with_client(url, info.clone(), transport)?;
        let login = self.authenticate_password(&server, username, password, info);
        let login = login.await?;
        client.with_token(login.response.access_token).await;
        Ok(ChangingAccount {
            server,
            client,
            _guard: login.guard,
            step: ChangeStep::SignedIn,
        })
    }

    /// Give a backend account its previous password back. Where that fails, the
    /// mappings get the new one, so that they keep working.
    async fn undo_password_change(
        &self,
        account: &ChangingAccount,
        mappings: &[ServerMapping],
        current: &Password,
        new: &Password,
    ) {
        use jellyfin_api::error::Error::Forbidden;
        if account.step == ChangeStep::SignedIn {
            return;
        }
        let client = &account.client;
        let restored = client.change_password(new.as_str(), current.as_str()).await;
        let password = match &restored {
            Ok(()) => current,
            Err(_) if account.step == ChangeStep::Changed => new,
            // The new password is wrong: the backend never accepted it.
            Err(Forbidden) => return,
            Err(_) => current,
        };
        if let Err(error) = &restored {
            tracing::error!(
                error = error as &dyn std::error::Error,
                server = %account.server.name,
                changed = account.step == ChangeStep::Changed,
                "Could not restore the previous password"
            );
        }
        let mut mappings = mappings.to_vec();
        mappings.retain(|mapping| mapping.server_id == account.server.id);
        let saved = self
            .authorization
            .save_backend_password(&mappings, password);
        if let Err(error) = saved.await {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                server = %account.server.name,
                "Could not save the password that the server has now"
            );
        }
    }

    /// Sign in with a name and password.
    pub(crate) async fn authenticate_password(
        &self,
        server: &Server,
        username: &str,
        password: &Password,
        client_info: ClientInfo,
    ) -> Result<MappingLogin, MappingAuthenticationError> {
        let url = server.url.as_str();
        let client = JellyfinClient::new_with_client(url, client_info, self.transport.clone())?;
        let response: AuthenticateResponse = client
            .authenticate_by_name_typed(username, password.as_str())
            .await?;
        // Jellyfin issues the token before SQLite can record it. Once this write
        // commits, retirement survives a process exit even before binding.
        let reserved = self
            .authorization
            .reserve_retirement(url, &response.access_token);
        let retirement_id = match reserved.await {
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
            let row: Option<(i64, String, EncryptedPassword)> = sqlx::query_as(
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
            let Ok(token) = self.authorization.decrypt_session_token(&encrypted) else {
                tracing::warn!(logout_id = id, "Could not decrypt queued logout");
                continue;
            };
            let device_id = crate::config::CLIENT_INFO.device_id.clone();
            let Ok(client) = backend_client(&self.transport, &url, device_id) else {
                tracing::warn!(logout_id = id, "Invalid queued logout URL");
                continue;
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

    /// Sign a login in on mapped servers it has no session on. The caller waits
    /// for the first one, and briefly for the rest if it is a `listing_request`.
    pub(crate) async fn ensure_sessions(
        &self,
        user: &LocalUser,
        login_id: i64,
        servers: &ServerStorageService,
        listing_request: bool,
    ) -> Result<(), sqlx::Error> {
        let bindings = self
            .authorization
            .session_bindings(&user.id, login_id)
            .await?;
        let mut usable = false;
        let mut missing = Vec::new();
        for binding in bindings.iter() {
            let &SessionBinding {
                mapping_id,
                updated_at,
                ..
            } = binding;
            if !servers.is_online(binding.server_id).await {
                continue;
            }
            usable |= binding.bound;
            let failed = (login_id, mapping_id, updated_at);
            if !binding.bound && !binding.rejected && !self.failed_bindings.contains_key(&failed) {
                missing.push(mapping_id);
            }
        }

        // Give a listing one shared budget to include fast new servers.
        // Existing playback never waits for another server to sign in.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        for mapping_id in missing {
            // Serialize password attempts across logins for this mapping.
            let lock = self.mapping_lock(mapping_id).await;
            let guard = if usable && !listing_request {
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
            } else if listing_request {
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
        let mut device = Authorization {
            client: row.try_get("client")?,
            device: row.try_get("device")?,
            device_id: row.try_get("device_id")?,
            version: row.try_get("version")?,
            token: None,
        };
        let users = &self.authorization;
        let mut _device_guard = None;
        // Only a player's device can also be signed in elsewhere.
        if row.try_get::<Option<i64>, _>("api_key_id")?.is_none() {
            _device_guard = users.lock_preserved_device(&device).await;
            if _device_guard.is_some() && !users.login_exists(&user.id, Some(login_id)).await? {
                return Ok(());
            }
            device = users.upstream_login_device(&device);
        }
        let info = device.client_info();
        let login = self.automatic_login(user, &server, &mapping, info, login_id);
        let login = match login.await {
            Ok(Some(login)) => login,
            Err(MappingAuthenticationError::Storage(error)) => return Err(error),
            Ok(None) | Err(_) => return Ok(()),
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

    /// `None` if the backend refused the saved login, or it failed before.
    async fn automatic_login(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
        info: ClientInfo,
        login_id: i64,
    ) -> Result<Option<MappingLogin>, MappingAuthenticationError> {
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
            Err(error @ MappingAuthenticationError::Storage(_)) => Err(error),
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
                        drop(AuthChange);
                        tracing::warn!(mapping_id, "Jellyfin rejected the saved password. Update the mapping to resume automatic sign-in");
                    }
                }
                Ok(None)
            }
            Err(error) => {
                self.failed_bindings.insert(attempt, ()).await;
                Err(error)
            }
        }
    }

    /// The catalog owns its temporary Jellyfin login. Never mint a proxy login
    /// or share the device ID (and therefore logout) of an interactive player.
    /// An error means that others would not get in now either.
    pub(crate) async fn index_login(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
    ) -> Result<Option<(AuthorizationSession, Option<UncommittedLogin>)>, ApplicationError> {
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
        let login = self.automatic_login(user, server, mapping, info.clone(), 0);
        let login = match login.await {
            Ok(Some(login)) => login,
            Err(MappingAuthenticationError::Storage(error)) => return Err(error.into()),
            Err(MappingAuthenticationError::Backend(jellyfin_api::error::Error::Network(
                error,
            ))) => {
                return Err(ApplicationError::transport(error));
            }
            Ok(None) | Err(_) => return Ok(None),
        };
        let session = AuthorizationSession {
            user_id: user.id.clone(),
            device: Device {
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

    /// A client with a mapping's Quick Connect token, once the backend confirms
    /// that it still belongs to the same account.
    async fn quick_connect(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
        backend_user_id: &str,
    ) -> Result<(JellyfinClient, String, User), MappingAuthenticationError> {
        let saved = self.authorization.decrypt_mapping(user, mapping, None)?;
        let token = saved.secret.into_inner();
        let device_id = mapping_device_id(server, &user.id);
        let client = backend_client(&self.transport, server.url.as_str(), device_id)?;
        client.with_token(token.clone()).await;
        let remote: User = client.get_me_typed().await?;
        if remote.id != backend_user_id {
            return Err(MappingAuthenticationError::AccountChanged);
        }
        Ok((client, token, remote))
    }

    /// The caller must have verified the local credential before supplying its
    /// plaintext as a legacy decryption candidate. This operation authenticates
    /// remotely but leaves local session registration to the application.
    pub(crate) async fn authenticate_login(
        &self,
        user: &LocalUser,
        server: &Server,
        mapping: &ServerMapping,
        verified_password: Option<&Password>,
        client_info: ClientInfo,
    ) -> Result<MappingLogin, MappingAuthenticationError> {
        if mapping.user_id != user.id || mapping.server_id != server.id {
            return Err(MappingAuthenticationError::WrongOwner);
        }
        let backend_user_id = match &mapping.auth {
            MappingAuth::Password { username, .. } => {
                let users = &self.authorization;
                let saved = users.decrypt_mapping(user, mapping, verified_password)?;
                let login =
                    self.authenticate_password(server, username, &saved.secret, client_info);
                return login.await;
            }
            MappingAuth::QuickConnect {
                backend_user_id, ..
            } => backend_user_id,
        };
        let login = self.quick_connect(user, server, mapping, backend_user_id);
        let (_, access_token, user) = login.await?;
        Ok(MappingLogin {
            guard: None,
            username: mapping.auth.username().to_owned(),
            password: None,
            response: AuthenticateResponse {
                server_id: user.server_id.clone(),
                session_info: SessionInfo {
                    user_id: user.id.clone(),
                    user_name: user.name.clone(),
                    server_id: user.server_id.clone(),
                    extra: Default::default(),
                },
                user,
                access_token,
            },
        })
    }

    /// Sign in with the account `user_id` linked to `server`, for pages that
    /// query it live. Close the login when done.
    pub(crate) async fn sign_in(
        &self,
        user_id: &str,
        server: &Server,
    ) -> Result<TemporaryLogin, MappingAuthenticationError> {
        let mapping = self.authorization.get_server_mapping(user_id, server.id);
        let mapping = mapping.await?;
        let mapping = mapping.ok_or(MappingAuthenticationError::NotMapped)?;
        self.authenticate(server, &mapping, None).await
    }

    /// Like [`Self::sign_in`], with a mapping of `server` at hand.
    pub(crate) async fn authenticate(
        &self,
        server: &Server,
        mapping: &ServerMapping,
        verified_password: Option<&Password>,
    ) -> Result<TemporaryLogin, MappingAuthenticationError> {
        let users = &self.authorization;
        let user = users.get_user_by_id(&mapping.user_id).await?;
        let user = user.filter(|_| mapping.server_id == server.id);
        let user = user.ok_or(MappingAuthenticationError::WrongOwner)?;
        let username = match &mapping.auth {
            MappingAuth::Password { username, .. } => username,
            MappingAuth::QuickConnect {
                backend_user_id, ..
            } => {
                let login = self.quick_connect(&user, server, mapping, backend_user_id);
                let (client, _, remote) = login.await?;
                return Ok(TemporaryLogin {
                    client,
                    user: jellyfin_api::models::User {
                        id: remote.id,
                        name: remote.name,
                        server_id: Some(remote.server_id),
                        policy: None,
                    },
                    keeps_token: true,
                });
            }
        };
        let password = users
            .decrypt_mapping(&user, mapping, verified_password)?
            .secret;
        let login = TemporaryLogin::open(&self.transport, server, "linked", username, &password);
        let login = login.await?;
        if let Err(error) = users.upgrade_validated_mapping(mapping, &password).await {
            login.close().await;
            return Err(error.into());
        }
        Ok(login)
    }
}

pub(crate) fn mapping_device_id(server: &Server, user_id: &str) -> String {
    format!("jellyswarrm-{}-{}", server.id, user_id)
}

#[cfg(test)]
mod tests {
    use wiremock::{
        matchers::{header_regex, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use crate::{
        domain::security::EncryptionKey,
        persistence::MIGRATOR,
        test_support::{viewer, MediaFixture},
    };

    use super::*;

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
        use wiremock::matchers::body_json;
        let backend = MockServer::start().await;
        let f = MediaFixture::in_memory().await;
        let users = &f.user_authorization;
        let local_password = "local-password".into();
        let user = users.create_user("local", &local_password).await.unwrap();
        let server = f.add_server("Backend", &backend.uri(), 100).await;
        // Historic mappings could use raw local-password key material, rather
        // than the stored verifier. Only a verified login may supply that key.
        let key = EncryptionKey::from_password("local-password");
        let mapping = ServerMapping {
            id: 1,
            user_id: user.id.clone(),
            server_id: server.id,
            auth: MappingAuth::Password {
                username: "Remote".into(),
                password: key.encrypt(&"remote-password".into()).unwrap(),
            },
            credential_format: CredentialFormat::Legacy,
            updated_at: chrono::Utc::now(),
        };
        Mock::given(method("POST")).and(path("/Users/AuthenticateByName"))
            .and(body_json(serde_json::json!({"Username":"Remote", "Pw":"remote-password"})))
            .and(header_regex("authorization", "DeviceId=\\\"client-device\\\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "User":{"Id":"remote-id", "Name":"Remote", "ServerId":"backend", "Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}},
                "AccessToken":"new-client-token", "ServerId":"backend", "SessionInfo":{"UserId":"remote-id","UserName":"Remote","ServerId":"backend"}
            }))).expect(1).mount(&backend).await;
        let client = ClientInfo {
            device_id: "client-device".into(),
            ..ClientInfo::default()
        };
        let authenticator = &f.mapping_authenticator;
        let login = authenticator
            .authenticate_login(&user, &server, &mapping, Some(&local_password), client)
            .await
            .unwrap();
        assert_eq!(login.response.access_token, "new-client-token");
        assert_eq!(login.username, "Remote");
        assert_eq!(login.password.unwrap().as_str(), "remote-password");
        assert!(users
            .list_server_mappings(&user.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(backend.received_requests().await.unwrap().len(), 1);

        let client = ClientInfo::default();
        assert!(matches!(
            authenticator
                .authenticate_login(&viewer(), &server, &mapping, None, client)
                .await,
            Err(MappingAuthenticationError::WrongOwner)
        ));
        assert_eq!(backend.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn authentication_errors_keep_credential_causes_without_exposing_them() {
        let error = MappingAuthenticationError::from(EncryptionError::Decrypt);
        assert!(std::error::Error::source(&error)
            .unwrap()
            .is::<EncryptionError>());
        assert_eq!(error.to_string(), "Saved credential could not be decrypted");
    }

    #[tokio::test]
    async fn quick_connect_logins_check_the_account_and_never_end_its_token() {
        let upstream = MockServer::start().await;
        let me = |id: &str| {
            Mock::given(method("GET"))
                .and(path("/Users/Me"))
                .and(header_regex("authorization", "Token=\\\"saved-token\\\""))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "Id": id, "Name": "Remote", "ServerId": "upstream",
                    "Policy": { "IsAdministrator": false, "SyncPlayAccess": "None" }
                })))
        };
        let f = MediaFixture::in_memory().await;
        let users = &f.user_authorization;
        let server = f.add_server("Backend", &upstream.uri(), 100).await;
        let local = users
            .create_user("local", &"password".into())
            .await
            .unwrap();
        let sign_in = || f.mapping_authenticator.sign_in(&local.id, &server);
        assert!(matches!(
            sign_in().await,
            Err(MappingAuthenticationError::NotMapped)
        ));
        users
            .add_quick_connect_mapping(&local.id, &server, "Remote", "backend-id", "saved-token")
            .await
            .unwrap();

        me("backend-id").mount(&upstream).await;
        let first = sign_in().await.unwrap();
        let second = sign_in().await.unwrap();
        assert_eq!(first.user.id, "backend-id");
        first.client.with_token("changed-token".into()).await;
        let token = second.client.get_token().await;
        assert_eq!(token.as_deref(), Some("saved-token"));
        first.close().await;
        second.close().await;
        let requests = upstream.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|request| request.url.path() == "/Users/Me"));

        upstream.reset().await;
        me("different-id").mount(&upstream).await;
        assert!(matches!(
            sign_in().await,
            Err(MappingAuthenticationError::AccountChanged)
        ));
    }

    #[tokio::test]
    async fn password_logins_have_their_own_device_and_end_when_closed() {
        let upstream = MockServer::start().await;
        let f = MediaFixture::in_memory().await;
        let users = &f.user_authorization;
        let server = f.add_server("Backend", &upstream.uri(), 100).await;
        let local = users
            .create_user("local", &"password".into())
            .await
            .unwrap();
        users
            .add_server_mapping(&local.id, &server, "Remote", &"password".into())
            .await
            .unwrap();
        Mock::given(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken":"temporary", "User":{"Id":"backend-id", "Name":"Remote"}
            })))
            .mount(&upstream)
            .await;
        Mock::given(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&upstream)
            .await;
        let sign_in = || f.mapping_authenticator.sign_in(&local.id, &server);
        let first = sign_in().await.unwrap();
        let second = sign_in().await.unwrap();
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_ne!(
            requests[0].headers["authorization"],
            requests[1].headers["authorization"]
        );
        first.close().await;
        second.close().await;
    }
}
