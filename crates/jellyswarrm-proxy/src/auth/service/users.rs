//! Local user creation, login lookup, password changes, and credential upgrades.
use super::*;
use crate::domain::user_id::UserId;

#[derive(Debug, thiserror::Error)]
pub(crate) enum LoginScreenError {
    #[error("This username cannot be displayed safely on client login screens")]
    UnsafeName,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl UserAuthorizationService {
    /// Create or get a user by username without changing an existing credential.
    #[cfg(any(test, debug_assertions))]
    pub(crate) async fn get_or_create_user(
        &self,
        username: &str,
        password: &Password,
    ) -> Result<LocalUser, sqlx::Error> {
        match self.get_user_by_username(username).await? {
            Some(user) => Ok(user),
            None => self.create_user(username, password).await,
        }
    }

    /// Resolve an existing login identity or create it after upstream authentication.
    /// A concurrent creator is accepted only when it used the same local credential.
    pub(crate) async fn resolve_or_create_login_user(
        &self,
        username: &str,
        password: &Password,
    ) -> Result<Option<LocalUser>, sqlx::Error> {
        if self.get_user_by_username(username).await?.is_none() {
            match self.create_user(username, password).await {
                Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {}
                created => return created.map(Some),
            }
        }
        self.get_user_by_credentials(username, password).await
    }

    /// Create a new user. Fails if a user with the same normalized username already exists.
    pub(crate) async fn create_user(
        &self,
        username: &str,
        password: &Password,
    ) -> Result<LocalUser, sqlx::Error> {
        let _changed = super::AuthChange;
        let local_credential = LocalCredential::from_password(password).await?;
        let user = sqlx::query_as(
            "INSERT INTO users
                 (id, virtual_key, original_username, original_password_hash,
                  local_credential_kind, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) RETURNING *",
        )
        .bind(generate_token())
        .bind(generate_token())
        .bind(username.trim())
        .bind(local_credential.stored_hash())
        .bind(local_credential.kind())
        .bind(chrono::Utc::now())
        .fetch_one(&self.pool)
        .await?;
        info!("Created user {username}");
        Ok(user)
    }

    /// Get user by username (case-insensitive, trimmed)
    pub(crate) async fn get_user_by_username(
        &self,
        username: &str,
    ) -> Result<Option<LocalUser>, sqlx::Error> {
        sqlx::query_as("SELECT * FROM users WHERE lower(trim(original_username)) = lower(trim(?))")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
    }

    pub(crate) async fn resolve_credential(
        &self,
        token: &str,
    ) -> Result<Option<(LocalUser, CallerCredential)>, sqlx::Error> {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::Ordering;
        let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let cached = self
            .caches
            .credentials
            .get_or_load(hash, self.load_credential(token, &hash))
            .await?;
        let Some(cached) = cached else {
            return Ok(None);
        };
        if let CallerCredential::Login(id) = cached.credential {
            let now = chrono::Utc::now().timestamp();
            let last_used_at = cached.last_used_at.load(Ordering::Acquire);
            if last_used_at <= now - 600
                && cached
                    .last_used_at
                    .compare_exchange(last_used_at, now, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                sqlx::query("UPDATE client_logins SET last_used_at=unixepoch() WHERE id=? AND last_used_at<=unixepoch()-600").bind(id).execute(&self.pool).await?;
            }
        }
        Ok(Some((cached.user, cached.credential)))
    }

    async fn load_credential(
        &self,
        token: &str,
        hash: &[u8; 32],
    ) -> Result<Option<super::CachedCredential>, sqlx::Error> {
        use sqlx::FromRow;
        let row = sqlx::query(
            "SELECT u.*, c.login_id, c.api_key,c.last_used_at FROM users u JOIN (
                SELECT user_id, id AS login_id, 0 AS api_key,last_used_at FROM client_logins WHERE token_hash = ?
                UNION ALL SELECT k.user_id, l.id, 1,l.last_used_at FROM virtual_user_api_keys k
                JOIN client_logins l ON l.api_key_id = k.id WHERE k.access_token = ?
            ) c ON c.user_id = u.id",
        )
        .bind(hash.to_vec())
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let login_id = row.try_get("login_id")?;
            let credential = if row.try_get("api_key")? {
                CallerCredential::ApplicationKey(login_id)
            } else {
                CallerCredential::Login(login_id)
            };
            let mut user = LocalUser::from_row(&row)?;
            user.login_id = Some(login_id);
            let last_used_at: i64 = row.try_get("last_used_at")?;
            Ok(super::CachedCredential {
                user,
                credential,
                last_used_at: std::sync::Arc::new(last_used_at.into()),
            })
        })
        .transpose()
    }

    /// Get user by virtual ID, accepting equivalent UUID formats.
    pub(crate) async fn get_user_by_id(&self, id: &str) -> Result<Option<LocalUser>, sqlx::Error> {
        sqlx::query_as("SELECT * FROM users WHERE id = ?")
            .bind(UserId::new(id))
            .fetch_optional(&self.pool)
            .await
    }

    pub(crate) async fn get_user_by_credentials(
        &self,
        username: &str,
        password: &Password,
    ) -> Result<Option<LocalUser>, sqlx::Error> {
        match self.get_user_by_username(username).await? {
            Some(user) if user.local_credential.verify_async(password).await? => self
                .upgrade_local_password_hash(user, password)
                .await
                .map(Some),
            _ => Ok(None),
        }
    }

    async fn upgrade_local_password_hash(
        &self,
        user: LocalUser,
        password: &Password,
    ) -> Result<LocalUser, sqlx::Error> {
        let LocalCredential::Password(old_hash) = &user.local_credential else {
            return Ok(user);
        };
        // Legacy mapping ciphertext may depend on this exact SHA-256 verifier.
        // Upgrade mappings first, and retain the old verifier if any mapping
        // cannot yet be decrypted or validated against the backend.
        let mappings = self.list_upgraded_mappings(&user.id, Some(password));
        let legacy =
            |mapping: &ServerMapping| mapping.credential_format == CredentialFormat::Legacy;
        if mappings.await?.iter().any(legacy) {
            return Ok(user);
        }
        let _changed = super::AuthChange;
        let updated = LocalCredential::from_password(password).await?;
        sqlx::query(
            "UPDATE users SET original_password_hash = ?, local_credential_kind = ?, updated_at = CURRENT_TIMESTAMP
             WHERE id = ? AND local_credential_kind = 'password' AND original_password_hash = ?",
        )
        .bind(updated.stored_hash())
        .bind(updated.kind())
        .bind(&user.id)
        .bind(old_hash)
        .execute(&self.pool)
        .await?;
        let current = self.get_user_by_id(&user.id).await?;
        let current = current.ok_or(sqlx::Error::RowNotFound)?;
        if current.local_credential != updated
            && !current.local_credential.verify_async(password).await?
        {
            return Err(sqlx::Error::Protocol(
                "local credentials changed during login".into(),
            ));
        }
        Ok(current)
    }

    pub(crate) async fn list_users(&self) -> Result<Vec<LocalUser>, sqlx::Error> {
        sqlx::query_as("SELECT * FROM users ORDER BY original_username COLLATE NOCASE")
            .fetch_all(&self.pool)
            .await
    }

    /// Only accounts with a mapping to this server can contribute sightings.
    pub(crate) async fn mapped_users(
        &self,
        server: ServerId,
    ) -> Result<Vec<LocalUser>, sqlx::Error> {
        sqlx::query_as(
            "SELECT u.* FROM users u JOIN server_mappings m ON m.user_id = u.id
             WHERE m.server_id = ? ORDER BY u.original_username COLLATE NOCASE",
        )
        .bind(server.as_i64())
        .fetch_all(&self.pool)
        .await
    }

    /// Users an administrator chose to show as profile tiles on client login screens.
    pub(crate) async fn list_login_screen_users(&self) -> Result<Vec<LocalUser>, sqlx::Error> {
        let mut users: Vec<LocalUser> = sqlx::query_as(
            "SELECT * FROM users WHERE show_on_login_screen
             ORDER BY original_username COLLATE NOCASE",
        )
        .fetch_all(&self.pool)
        .await?;
        users.retain(LocalUser::supports_login_tile);
        Ok(users)
    }

    pub(crate) async fn is_shown_on_login_screen(
        &self,
        user_id: &UserId,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT show_on_login_screen FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_one(&self.pool)
            .await
    }

    /// Returns false when the user does not exist.
    pub(crate) async fn set_shown_on_login_screen(
        &self,
        user_id: &str,
        shown: bool,
    ) -> Result<bool, LoginScreenError> {
        let _changed = super::AuthChange;
        if shown {
            let Some(user) = self.get_user_by_id(user_id).await? else {
                return Ok(false);
            };
            if !user.supports_login_tile() {
                return Err(LoginScreenError::UnsafeName);
            }
        }
        let res = sqlx::query(
            "UPDATE users SET show_on_login_screen = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?",
        )
        .bind(shown)
        .bind(UserId::new(user_id))
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Delete a user
    pub(crate) async fn delete_user(&self, user_id: &str) -> Result<bool, sqlx::Error> {
        let _changed = super::AuthChange;
        let res = sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        self.session_changes.send_replace(());
        Ok(res.rows_affected() > 0)
    }

    /// Returns false if `old_password` is not the user's password (any more).
    pub(crate) async fn update_user_password(
        &self,
        user_id: &str,
        old_password: &Password,
        new_password: &Password,
    ) -> Result<bool, sqlx::Error> {
        // Verification in the UI may predate slow backend validation. Capture
        // and verify a fresh credential here, then compare it atomically when
        // committing so neither that wait nor Argon2 work permits a stale write.
        let Some(user) = self.get_user_by_id(user_id).await? else {
            return Ok(false);
        };
        if !user.local_credential.verify_async(old_password).await? {
            return Ok(false);
        }
        let credential = LocalCredential::from_password(new_password).await?;
        self.replace_credential(&user, old_password, new_password, &credential, &[])
            .await
    }

    /// Unless another writer replaced the credential of `user` meanwhile.
    /// The backend accounts of `mappings` already have the new password.
    pub(crate) async fn replace_credential(
        &self,
        user: &LocalUser,
        old_password: &Password,
        new_password: &Password,
        credential: &LocalCredential,
        mappings: &[ServerMapping],
    ) -> Result<bool, sqlx::Error> {
        let changed = super::AuthChange;
        let mut transaction = self.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE users
             SET original_password_hash = ?, local_credential_kind = ?, updated_at = ?
             WHERE id = ? AND original_password_hash = ? AND local_credential_kind = ?",
        )
        .bind(credential.stored_hash())
        .bind(credential.kind())
        .bind(chrono::Utc::now())
        .bind(&user.id)
        .bind(user.local_credential.stored_hash())
        .bind(user.local_credential.kind())
        .execute(&mut *transaction)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(false);
        }
        // Old mappings may be readable only with the password that goes away.
        let legacy: Vec<ServerMapping> = sqlx::query_as(
            "SELECT * FROM server_mappings WHERE user_id = ? AND credential_format = 'legacy'",
        )
        .bind(&user.id)
        .fetch_all(&mut *transaction)
        .await?;
        for mapping in legacy {
            let saved = self.decrypt_mapping(user, &mapping, Some(old_password))?;
            if !saved.certain {
                return Err(sqlx::Error::Protocol(format!(
                    "Ambiguous legacy mapping {}; reconnect before changing password",
                    mapping.id
                )));
            }
            self.upgrade_mapping(&mut *transaction, &mapping, &saved.secret)
                .await?;
        }
        self.replace_backend_password(&mut transaction, mappings, new_password)
            .await?;
        transaction.commit().await?;
        drop(changed);
        if !mappings.is_empty() {
            self.announce_ended_sessions(mappings);
        }
        Ok(true)
    }

    pub(crate) async fn verify_user_password(
        &self,
        user_id: &str,
        password: &Password,
    ) -> Result<bool, sqlx::Error> {
        match self.get_user_by_id(user_id).await? {
            Some(user) => user.local_credential.verify_async(password).await,
            None => Ok(false),
        }
    }
}
