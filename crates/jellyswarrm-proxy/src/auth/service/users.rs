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

#[derive(Debug, thiserror::Error)]
pub(crate) enum AdminUpdateUserError {
    #[error("User not found")]
    NotFound,
    #[error("Username cannot be empty")]
    EmptyUsername,
    #[error("A user with that username already exists")]
    UsernameTaken,
    #[error(
        "Cannot change password while legacy-encrypted server mappings exist; reconnect them first"
    )]
    LegacyMappingsRequireReconnect,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MergeUsersReport {
    pub(crate) moved_mappings: usize,
    pub(crate) skipped_conflicts: usize,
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
        self.replace_credential(&user, old_password, &credential)
            .await
    }

    /// Unless another writer replaced the credential of `user` meanwhile.
    pub(super) async fn replace_credential(
        &self,
        user: &LocalUser,
        old_password: &Password,
        credential: &LocalCredential,
    ) -> Result<bool, sqlx::Error> {
        let _changed = super::AuthChange;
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
        let mappings: Vec<ServerMapping> = sqlx::query_as(
            "SELECT * FROM server_mappings WHERE user_id = ? AND credential_format = 'legacy'",
        )
        .bind(&user.id)
        .fetch_all(&mut *transaction)
        .await?;
        for mapping in mappings {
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
        transaction.commit().await?;
        Ok(true)
    }

    #[cfg(test)]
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

    /// Update a local user's username and/or password from the admin UI.
    /// Returns `true` if the password was changed.
    pub(crate) async fn admin_update_user_account(
        &self,
        user_id: &str,
        new_username: Option<&str>,
        new_password: Option<&Password>,
    ) -> Result<bool, AdminUpdateUserError> {
        let _changed = super::AuthChange;
        let Some(existing) = self.get_user_by_id(user_id).await? else {
            return Err(AdminUpdateUserError::NotFound);
        };

        let updated_username = if let Some(username) = new_username {
            let trimmed = username.trim();
            if trimmed.is_empty() {
                return Err(AdminUpdateUserError::EmptyUsername);
            }
            if let Some(conflict) = self.get_user_by_username(trimmed).await? {
                if conflict.id != existing.id {
                    return Err(AdminUpdateUserError::UsernameTaken);
                }
            }
            trimmed.to_string()
        } else {
            existing.original_username.clone()
        };

        let mut password_changed = false;
        let updated_credential = if let Some(password) = new_password {
            let legacy_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM server_mappings \
                 WHERE user_id = ? AND credential_format != 'session_v1'",
            )
            .bind(&existing.id)
            .fetch_one(&self.pool)
            .await?;
            if legacy_count > 0 {
                return Err(AdminUpdateUserError::LegacyMappingsRequireReconnect);
            }
            password_changed = true;
            LocalCredential::from_password(password).await?
        } else {
            existing.local_credential.clone()
        };

        let now = chrono::Utc::now();
        let res = sqlx::query(
            "UPDATE users \
             SET original_username = ?, original_password_hash = ?, local_credential_kind = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(&updated_username)
        .bind(updated_credential.stored_hash())
        .bind(updated_credential.kind())
        .bind(now)
        .bind(&existing.id)
        .execute(&self.pool)
        .await?;

        if res.rows_affected() == 0 {
            return Err(AdminUpdateUserError::NotFound);
        }
        self.session_changes.send_replace(());
        Ok(password_changed)
    }

    /// Merge `source_user_id`'s non-conflicting server mappings into `target_user_id`
    /// and delete `source_user_id`.
    pub(crate) async fn merge_local_users(
        &self,
        target_user_id: &str,
        source_user_id: &str,
    ) -> Result<Option<MergeUsersReport>, sqlx::Error> {
        let _changed = super::AuthChange;
        let target_id = UserId::new(target_user_id);
        let source_id = UserId::new(source_user_id);
        if target_id == source_id {
            return Ok(None);
        }
        let mut tx = self.pool.begin().await?;
        let target_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?)")
                .bind(&target_id)
                .fetch_one(&mut *tx)
                .await?;
        let source_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?)")
                .bind(&source_id)
                .fetch_one(&mut *tx)
                .await?;
        if !target_exists || !source_exists {
            return Ok(None);
        }

        let source_mappings: Vec<(i64, i64)> =
            sqlx::query_as("SELECT id, server_id FROM server_mappings WHERE user_id = ?")
                .bind(&source_id)
                .fetch_all(&mut *tx)
                .await?;

        let mut moved_mappings = 0usize;
        let mut skipped_conflicts = 0usize;
        for (mapping_id, server_id) in source_mappings {
            let already_mapped: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM server_mappings WHERE user_id = ? AND server_id = ?)",
            )
            .bind(&target_id)
            .bind(server_id)
            .fetch_one(&mut *tx)
            .await?;
            if already_mapped {
                skipped_conflicts += 1;
                continue;
            }
            sqlx::query("UPDATE server_mappings SET user_id = ? WHERE id = ?")
                .bind(&target_id)
                .bind(mapping_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT OR IGNORE INTO user_library_limits (user_id, server_id, library_ids) \
                 SELECT ?, server_id, library_ids FROM user_library_limits \
                 WHERE user_id = ? AND server_id = ?",
            )
            .bind(&target_id)
            .bind(&source_id)
            .bind(server_id)
            .execute(&mut *tx)
            .await?;
            moved_mappings += 1;
        }

        sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(&source_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        crate::persistence::epochs::LIBRARIES.bump();
        self.session_changes.send_replace(());
        let _ = self.library_changes.send((target_id.to_string(), None));
        let _ = self.library_changes.send((source_id.to_string(), None));
        Ok(Some(MergeUsersReport {
            moved_mappings,
            skipped_conflicts,
        }))
    }
}
