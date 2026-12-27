//! Persist and revoke per-login backend credentials.
use std::collections::HashMap;

use super::*;
use crate::{
    auth::mapping_authentication::{mapping_device_id, BackendLogin},
    domain::user_id::UserId,
};
use sha2::{Digest, Sha256};

impl UserAuthorizationService {
    /// Finish a one-time SQL migration, which could not encrypt the old tokens
    /// it queued for logout.
    pub(crate) async fn retire_plaintext_sessions(&self) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let staging: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='retiring_plaintext_sessions')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !staging {
            return Ok(());
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT server_url, token FROM retiring_plaintext_sessions")
                .fetch_all(&mut *tx)
                .await?;
        for (url, token) in rows {
            sqlx::query(
                "INSERT INTO pending_upstream_logouts(server_url, encrypted_token) VALUES(?,?)",
            )
            .bind(url)
            .bind(self.encrypt_session_token(&token)?)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("DROP TABLE retiring_plaintext_sessions")
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }

    pub(crate) fn encrypt_session_token(
        &self,
        token: &str,
    ) -> Result<EncryptedPassword, EncryptionError> {
        self.session_key.encrypt(&token.into())
    }

    pub(crate) fn decrypt_session_token(
        &self,
        token: &EncryptedPassword,
    ) -> Result<String, EncryptionError> {
        self.session_key.decrypt(token).map(Password::into_inner)
    }

    /// Queue the logout of a new backend token, in an hour unless a login claims it.
    pub(crate) async fn reserve_retirement(
        &self,
        url: &str,
        token: &str,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO pending_upstream_logouts(server_url,encrypted_token,next_attempt)
             VALUES(?,?,unixepoch()+3600) RETURNING id",
        )
        .bind(url)
        .bind(self.encrypt_session_token(token)?)
        .fetch_one(&self.pool)
        .await
    }
    /// Put the logout of a token in use off for another hour.
    pub(crate) async fn postpone_retirement(&self, id: i64) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE pending_upstream_logouts
             SET created_at=unixepoch(), next_attempt=unixepoch()+3600
             WHERE id=? AND attempts=0",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn release_retirement(&self, id: i64) -> Result<(), sqlx::Error> {
        let released = sqlx::query(
            "UPDATE pending_upstream_logouts SET next_attempt=0 WHERE id=? AND attempts=0",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        if released.rows_affected() > 0 {
            self.session_changes.send_replace(());
        }
        Ok(())
    }
    /// Publish the bearer token and all successful backend bindings in one commit.
    pub(crate) async fn create_login(
        &self,
        user: &LocalUser,
        auth: &Authorization,
        upstream_device_id: &str,
        backends: &[BackendLogin],
    ) -> Result<(String, usize, i64), sqlx::Error> {
        let _changed = super::AuthChange;
        if backends.is_empty() {
            return Err(sqlx::Error::RowNotFound);
        }
        let token = generate_token();
        let mut tx = self.pool.begin().await?;
        let login_id: i64 =sqlx::query_scalar("INSERT INTO client_logins(user_id,token_hash,client,device,device_id,version) VALUES(?,?,?,?,?,?) RETURNING id")
            .bind(&user.id)
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .bind(&auth.client)
            .bind(&auth.device)
            .bind(&auth.device_id)
            .bind(&auth.version)
            .fetch_one(&mut *tx)
            .await?;
        let mut first = None;
        for (index, backend) in backends.iter().enumerate() {
            if self
                .insert_backend(&mut tx, user, login_id, upstream_device_id, backend)
                .await?
            {
                first.get_or_insert(index);
            }
        }
        let first = first.ok_or(sqlx::Error::RowNotFound)?;
        let mut replaced = false;
        if Device::has_known_device_id(&normalize_device(&auth.device_id)) {
            // Android TV 0.20 renamed the app. Other clients can legitimately share a device ID.
            let android_tv = matches!(
                normalize_device(&auth.client).as_str(),
                "jellyfin android tv" | "jellyfin for android tv"
            );
            replaced = sqlx::query(
                "DELETE FROM client_logins
                 WHERE user_id=? AND device_id=? AND token_hash IS NOT NULL AND id<>?
                 AND (client=? OR (? AND lower(replace(trim(client), '+', ' ')) IN
                     ('jellyfin android tv', 'jellyfin for android tv')))",
            )
            .bind(&user.id)
            .bind(&auth.device_id)
            .bind(login_id)
            .bind(&auth.client)
            .bind(android_tv)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                > 0;
        }
        tx.commit().await?;
        if replaced {
            self.session_changes.send_replace(());
        }
        Ok((token, first, login_id))
    }

    /// Add a backend to a stored login and tell its clients. Returns whether it
    /// was added: not if the login ended or already uses that mapping.
    pub(crate) async fn attach_backend(
        &self,
        user: &LocalUser,
        login_id: i64,
        device_id: &str,
        backend: &BackendLogin,
    ) -> Result<bool, sqlx::Error> {
        let changed = super::AuthChange;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if !self
            .insert_backend(&mut tx, user, login_id, device_id, backend)
            .await?
        {
            return Ok(false);
        }
        tx.commit().await?;
        drop(changed);
        let _ = self
            .library_changes
            .send((user.id.to_string(), Some(login_id)));
        Ok(true)
    }

    pub(crate) async fn insert_backend(
        &self,
        tx: &mut sqlx::SqliteConnection,
        user: &LocalUser,
        login_id: i64,
        device_id: &str,
        backend: &BackendLogin,
    ) -> Result<bool, sqlx::Error> {
        let Some(mapping_id) = self.validated_login_mapping(tx, user, backend).await? else {
            return Ok(false);
        };
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM client_logins WHERE user_id=? AND id=?)
             AND NOT EXISTS(SELECT 1 FROM login_sessions WHERE login_id=? AND mapping_id=?)",
        )
        .bind(&user.id)
        .bind(login_id)
        .bind(login_id)
        .bind(mapping_id)
        .fetch_one(&mut *tx)
        .await?;
        if !open {
            return Ok(false);
        }
        if let Some(guard) = &backend.login.guard {
            let claimed =
                sqlx::query("DELETE FROM pending_upstream_logouts WHERE id=? AND attempts=0")
                    .bind(guard.retirement_id)
                    .execute(&mut *tx)
                    .await?;
            if claimed.rows_affected() == 0 {
                return Ok(false);
            }
        }
        let owned = backend.login.password.is_some();
        let device_id = if owned {
            device_id.to_owned()
        } else {
            mapping_device_id(&backend.server, &user.id)
        };
        sqlx::query("INSERT INTO login_sessions(user_id,login_id,mapping_id,server_url,upstream_device_id,jellyfin_token,owned,original_user_id)
            VALUES (?,?,?,?,?,?,?,?)")
            .bind(&user.id)
            .bind(login_id)
            .bind(mapping_id)
            .bind(backend.server.url.as_str())
            .bind(device_id)
            .bind(self.encrypt_session_token(&backend.login.response.access_token)?)
            .bind(owned)
            .bind(&backend.login.response.user.id)
            .execute(tx)
            .await?;
        Ok(true)
    }
    /// Re-check the backend identity while holding the login transaction's writer lock.
    /// A relink or removal during upstream authentication invalidates that result.
    async fn validated_login_mapping(
        &self,
        tx: &mut sqlx::SqliteConnection,
        user: &LocalUser,
        backend: &BackendLogin,
    ) -> Result<Option<i64>, sqlx::Error> {
        let server = &backend.server;
        let login = &backend.login;
        if let (None, Some(password)) = (&backend.mapping, &login.password) {
            sqlx::query(
                "INSERT INTO server_mappings
                     (user_id, server_id, server_url, mapped_username, mapped_password,
                      auth_method, credential_format)
                 SELECT ?, id, url, ?, ?, 'password', 'session_v1' FROM servers
                 WHERE id = ? AND url = ?
                 ON CONFLICT(user_id, server_id) DO NOTHING",
            )
            .bind(&user.id)
            .bind(&login.username)
            .bind(self.mapping_key.encrypt(password)?)
            .bind(server.id.as_i64())
            .bind(server.url.as_str())
            .execute(&mut *tx)
            .await?;
        }
        let current: Option<ServerMapping> = sqlx::query_as(
            "SELECT m.* FROM server_mappings m JOIN servers s ON s.id = m.server_id
             WHERE m.user_id = ? AND m.server_id = ? AND s.url = ?",
        )
        .bind(&user.id)
        .bind(server.id.as_i64())
        .bind(server.url.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            return Ok(None);
        };
        let same_login = match (&backend.mapping, &login.password, &current.auth) {
            (Some(original), ..) if original.id != current.id => false,
            (Some(original), _, auth) if original.auth == *auth => true,
            // A password-hash upgrade can re-encrypt an unchanged mapping while
            // the upstream login is in flight. Accept it if the credential still matches.
            (_, Some(password), _) => self.uses_password(user, &current, &login.username, password),
            (
                _,
                None,
                MappingAuth::QuickConnect {
                    backend_user_id, ..
                },
            ) => {
                let saved = self.decrypt_mapping(user, &current, None);
                *backend_user_id == login.response.user.id
                    && saved.is_ok_and(|saved| saved.secret.as_str() == login.response.access_token)
            }
            _ => false,
        };
        if !same_login {
            return Ok(None);
        }
        if let (CredentialFormat::Legacy, Some(password)) =
            (current.credential_format, &login.password)
        {
            self.upgrade_mapping(tx, &current, password).await?;
        }
        Ok(Some(current.id))
    }

    pub(crate) async fn revoke_login(&self, token: &str) -> Result<(), sqlx::Error> {
        let _changed = super::AuthChange;
        sqlx::query("DELETE FROM client_logins WHERE token_hash=?")
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .execute(&self.pool)
            .await?;
        self.session_changes.send_replace(());
        Ok(())
    }
    pub(crate) async fn expire_idle_logins(&self, days: u32) -> Result<(), sqlx::Error> {
        let _changed = super::AuthChange;
        if days > 0 {
            sqlx::query("DELETE FROM client_logins WHERE token_hash IS NOT NULL AND last_used_at<unixepoch()-?")
                .bind(i64::from(days)*86400)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn login_exists(
        &self,
        user: &str,
        login: Option<i64>,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM client_logins WHERE user_id=? AND id=?)")
            .bind(user)
            .bind(login)
            .fetch_one(&self.pool)
            .await
    }

    /// Most recently used login on one backend, whoever owns it.
    pub(crate) async fn latest_session(
        &self,
        server_id: ServerId,
    ) -> Result<Option<(AuthorizationSession, Server)>, sqlx::Error> {
        let Some(user) = sqlx::query_scalar::<_, String>(
            "SELECT a.user_id FROM login_sessions a JOIN server_mappings m ON m.id = a.mapping_id
             WHERE m.server_id = ? AND (a.expires_at IS NULL OR a.expires_at > ?)
             ORDER BY a.updated_at DESC, a.id DESC LIMIT 1",
        )
        .bind(server_id.as_i64())
        .bind(chrono::Utc::now())
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let sessions = self.sessions(&user, None).await?;
        Ok(sessions
            .into_iter()
            .find(|(_, server)| server.id == server_id))
    }

    /// Everybody's logins on one server, the most recently used first.
    pub(crate) async fn sessions_on(
        &self,
        server_id: ServerId,
    ) -> Result<Vec<AuthorizationSession>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT
                 auth.user_id AS auth_user_id, auth.upstream_device_id, auth.jellyfin_token,
                 auth.original_user_id,
                 l.client, l.device, l.device_id, l.version
             FROM login_sessions auth JOIN client_logins l ON l.id = auth.login_id
             JOIN server_mappings m ON m.id = auth.mapping_id
             WHERE m.server_id = ? AND (auth.expires_at IS NULL OR auth.expires_at > ?)
             ORDER BY l.last_used_at DESC, auth.id DESC",
        )
        .bind(server_id.as_i64())
        .bind(chrono::Utc::now())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|row| self.session_from_row(row)).collect()
    }

    fn session_from_row(
        &self,
        row: &sqlx::sqlite::SqliteRow,
    ) -> Result<AuthorizationSession, sqlx::Error> {
        let mut session = AuthorizationSession::from_user_sessions_row(row)?;
        let token = EncryptedPassword::from_raw(session.jellyfin_token);
        session.jellyfin_token = self.decrypt_session_token(&token)?;
        Ok(session)
    }

    /// Mapped servers and bindings for one player or integration login.
    pub(crate) async fn session_bindings(
        &self,
        user_id: &str,
        login_id: i64,
    ) -> Result<std::sync::Arc<[super::SessionBinding]>, sqlx::Error> {
        self.caches
            .bindings
            .get_or_load((user_id.to_owned(), login_id), async {
                sqlx::query_as(
                    "SELECT m.id AS mapping_id, m.server_id, m.key_password_rejected AS rejected,
                         a.id IS NOT NULL AS bound, m.updated_at
                     FROM client_logins l JOIN server_mappings m ON m.user_id=l.user_id
                     LEFT JOIN login_sessions a ON a.login_id=l.id AND a.mapping_id=m.id
                     WHERE l.user_id=? AND l.id=?",
                )
                .bind(user_id)
                .bind(login_id)
                .fetch_all(&self.pool)
                .await
                .map(Into::into)
            })
            .await
    }

    /// The user's backend sessions with their servers, best server first: those
    /// of one login, or of all.
    pub(crate) async fn sessions(
        &self,
        user_id: &str,
        login: Option<i64>,
    ) -> Result<Vec<(AuthorizationSession, Server)>, sqlx::Error> {
        let user_id = UserId::new(user_id);
        let key = (user_id.to_string(), login);
        let cache = &self.caches.sessions;
        let now = chrono::Utc::now();
        if let Some(cached) = cache.get(&key) {
            if cached.expires_at.is_none_or(|expires_at| expires_at > now) {
                return Ok(cached.sessions.to_vec());
            }
        }
        let stamp = cache.stamp();
        let cached = self.load_sessions(&user_id, login).await?;
        let sessions = cached.sessions.to_vec();
        cache.insert(key, stamp, cached);
        Ok(sessions)
    }

    async fn load_sessions(
        &self,
        user_id: &str,
        login: Option<i64>,
    ) -> Result<super::CachedSessions, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT
                 auth.user_id AS auth_user_id, auth.upstream_device_id, auth.jellyfin_token,
                 auth.original_user_id, auth.expires_at,
                 l.client, l.device, l.device_id, l.version,
                 s.id AS server_id, s.name AS server_name, s.url AS server_url_full,
                 s.priority, s.media_streaming_mode
             FROM login_sessions auth JOIN client_logins l ON l.id = auth.login_id
             JOIN server_mappings sm ON auth.mapping_id = sm.id
             JOIN servers s ON sm.server_id = s.id
             WHERE l.user_id = ?1 AND (?2 IS NULL OR l.id = ?2)
                 AND (auth.expires_at IS NULL OR auth.expires_at > ?3)
             ORDER BY s.priority DESC, s.name ASC, auth.updated_at DESC, auth.id DESC",
        )
        .bind(user_id)
        .bind(login)
        .bind(chrono::Utc::now())
        .fetch_all(&self.pool)
        .await?;

        let mut expires_at = None::<chrono::DateTime<chrono::Utc>>;
        let sessions: std::sync::Arc<[(AuthorizationSession, Server)]> = rows
            .into_iter()
            .map(|row| {
                if let Some(expiry) =
                    row.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("expires_at")?
                {
                    expires_at = Some(expires_at.map_or(expiry, |earliest| earliest.min(expiry)));
                }
                Ok((
                    self.session_from_row(&row)?,
                    Server::from_session_join_row(&row)?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?;

        debug!("Found {} sessions for user_id: {}", sessions.len(), user_id);

        Ok(super::CachedSessions {
            sessions,
            expires_at,
        })
    }

    /// How many sessions the user has on each server, by its URL.
    pub(crate) async fn session_counts_by_server(
        &self,
        user_id: &str,
    ) -> Result<HashMap<i64, i64>, sqlx::Error> {
        let counts = sqlx::query_as(
            "SELECT sm.server_id, COUNT(*) FROM login_sessions auth
             JOIN server_mappings sm ON auth.mapping_id = sm.id
             WHERE auth.user_id = ? GROUP BY sm.server_id",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(counts.into_iter().collect())
    }

    /// Delete all authorization sessions for a given user.
    pub(crate) async fn delete_all_sessions_for_user(
        &self,
        user_id: &str,
    ) -> Result<u64, sqlx::Error> {
        let _changed = super::AuthChange;
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query("DELETE FROM login_sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM client_logins WHERE user_id = ? AND token_hash IS NOT NULL")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.session_changes.send_replace(());
        Ok(res.rows_affected())
    }
}
