//! Maintain backend account mappings and migrate or decrypt stored credentials.
use super::*;

/// A mapping's credential as the backend gets it.
pub(crate) struct SavedCredential {
    pub(crate) secret: Password,
    /// False for an old value that may be an unencrypted password or a
    /// ciphertext nobody can read. Only the backend can tell.
    pub(crate) certain: bool,
}

impl UserAuthorizationService {
    /// Directory lookups only need names, never mapping credentials.
    pub(crate) async fn mapped_usernames(
        &self,
        server_id: ServerId,
    ) -> Result<Vec<(String, String)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT m.mapped_username, u.original_username FROM server_mappings m
             JOIN users u ON u.id = m.user_id WHERE m.server_id = ?
             ORDER BY u.original_username COLLATE NOCASE",
        )
        .bind(server_id.as_i64())
        .fetch_all(&self.pool)
        .await
    }

    /// Whether `mapping` already signs in with this name and password.
    pub(crate) fn uses_password(
        &self,
        user: &LocalUser,
        mapping: &ServerMapping,
        username: &str,
        password: &Password,
    ) -> bool {
        let MappingAuth::Password { username: name, .. } = &mapping.auth else {
            return false;
        };
        let saved = self.decrypt_mapping(user, mapping, None);
        name.trim().eq_ignore_ascii_case(username.trim())
            && saved.is_ok_and(|saved| saved.secret == *password)
    }

    /// Everybody's mappings that sign in to a server with this name and password.
    pub(crate) async fn mappings_with_password(
        &self,
        server: ServerId,
        username: &str,
        password: &Password,
    ) -> Result<Vec<ServerMapping>, sqlx::Error> {
        let mut found = Vec::new();
        for mapping in self.mappings_on(server).await? {
            let Some(user) = self.get_user_by_id(&mapping.user_id).await? else {
                continue;
            };
            if self.uses_password(&user, &mapping, username, password) {
                found.push(self.upgraded(mapping, None).await?);
            }
        }
        Ok(found)
    }

    /// Save the password that a backend account has now. Its sessions end, like
    /// Jellyfin ended them. Mappings that another writer changed since they were
    /// read stay as they are.
    pub(crate) async fn save_backend_password(
        &self,
        mappings: &[ServerMapping],
        password: &Password,
    ) -> Result<(), sqlx::Error> {
        let changed = super::AuthChange;
        let mut tx = self.pool.begin().await?;
        for mapping in mappings {
            let updated = sqlx::query(
                "UPDATE server_mappings
                 SET mapped_password = ?, credential_format = 'session_v1', updated_at = ?
                 WHERE id = ? AND auth_method = 'password' AND mapped_password = ?",
            )
            .bind(self.mapping_key.encrypt(password)?)
            .bind(chrono::Utc::now())
            .bind(mapping.id)
            .bind(mapping.auth.secret())
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() > 0 {
                sqlx::query("DELETE FROM login_sessions WHERE mapping_id = ?")
                    .bind(mapping.id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        drop(changed);
        self.session_changes.send_replace(());
        for mapping in mappings {
            let _ = self
                .library_changes
                .send((mapping.user_id.to_string(), None));
        }
        Ok(())
    }

    /// Link a backend account by name and password. Saving the same
    /// credentials again keeps the sessions that use them.
    pub(crate) async fn add_server_mapping(
        &self,
        user_id: &str,
        server: &Server,
        username: &str,
        password: &Password,
    ) -> Result<i64, sqlx::Error> {
        let mut unchanged = false;
        if let Some(mapping) = self.get_server_mapping(user_id, server.id).await? {
            let user = self.get_user_by_id(user_id).await?;
            let user = user.ok_or(sqlx::Error::RowNotFound)?;
            unchanged = self.uses_password(&user, &mapping, username, password);
        }
        let auth = MappingAuth::Password {
            username: username.to_owned(),
            password: self.mapping_key.encrypt(password)?,
        };
        self.save_mapping(user_id, server, &auth, unchanged).await
    }

    /// Persist a Quick Connect credential independently of client-device sessions.
    pub(crate) async fn add_quick_connect_mapping(
        &self,
        user_id: &str,
        server: &Server,
        username: &str,
        backend_user_id: &str,
        token: &str,
    ) -> Result<i64, sqlx::Error> {
        let auth = MappingAuth::QuickConnect {
            username: username.to_owned(),
            backend_user_id: backend_user_id.to_owned(),
            token: self.mapping_key.encrypt(&token.into())?,
        };
        self.save_mapping(user_id, server, &auth, false).await
    }

    /// Unless the credentials are `unchanged`, sessions that may refer to
    /// another backend account end.
    async fn save_mapping(
        &self,
        user_id: &str,
        server: &Server,
        auth: &MappingAuth,
        unchanged: bool,
    ) -> Result<i64, sqlx::Error> {
        let changed = super::AuthChange;
        let (method, password, backend_user_id, token) = match auth {
            MappingAuth::Password { password, .. } => ("password", password.as_str(), None, None),
            MappingAuth::QuickConnect {
                backend_user_id,
                token,
                ..
            } => ("quick_connect", "", Some(backend_user_id), Some(token)),
        };
        let mut tx = self.pool.begin().await?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO server_mappings
                 (user_id, server_id, server_url, mapped_username, mapped_password, auth_method,
                  backend_user_id, encrypted_token, credential_format, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'session_v1', ?9, ?9)
             ON CONFLICT(user_id, server_id) DO UPDATE SET
                 server_url = excluded.server_url,
                 mapped_username = excluded.mapped_username,
                 mapped_password = excluded.mapped_password,
                 auth_method = excluded.auth_method,
                 backend_user_id = excluded.backend_user_id,
                 encrypted_token = excluded.encrypted_token,
                 credential_format = excluded.credential_format,
                 updated_at = excluded.updated_at
             RETURNING id",
        )
        .bind(user_id)
        .bind(server.id.as_i64())
        .bind(server.url.as_str())
        .bind(auth.username())
        .bind(password)
        .bind(method)
        .bind(backend_user_id)
        .bind(token)
        .bind(chrono::Utc::now())
        .fetch_one(&mut *tx)
        .await?;
        if !unchanged {
            sqlx::query("DELETE FROM login_sessions WHERE mapping_id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        drop(changed);
        self.session_changes.send_replace(());
        if !unchanged {
            let _ = self.library_changes.send((user_id.to_owned(), None));
        }
        info!(
            "Saved the mapping of user {user_id} on server {}",
            server.url
        );
        Ok(id)
    }

    /// Leave user-keyed and ambiguous values for the existing sign-in migration.
    pub(crate) async fn migrate_admin_mappings(
        &self,
        legacy: &[EncryptionKey],
    ) -> Result<(), sqlx::Error> {
        if legacy.is_empty() {
            return Ok(());
        }
        let rows: Vec<ServerMapping> =
            sqlx::query_as("SELECT * FROM server_mappings WHERE credential_format = 'legacy'")
                .fetch_all(&self.pool)
                .await?;
        for mapping in rows {
            if let Some(password) = legacy
                .iter()
                .find_map(|k| k.decrypt(mapping.auth.secret()).ok())
            {
                self.upgrade_mapping(&self.pool, &mapping, &password)
                    .await?;
            }
        }
        Ok(())
    }

    /// Read a mapping's credential. Old installations keyed it by the user's or
    /// the administrator's password or its hash, or did not encrypt it at all.
    /// `verified` is the user's password, if the caller just proved it.
    pub(crate) fn decrypt_mapping(
        &self,
        user: &LocalUser,
        mapping: &ServerMapping,
        verified: Option<&Password>,
    ) -> Result<SavedCredential, EncryptionError> {
        let saved = mapping.auth.secret();
        let (secret, certain) = if mapping.credential_format == CredentialFormat::SessionV1 {
            (self.mapping_key.decrypt(saved)?, true)
        } else {
            let hash = user.local_credential.stored_hash();
            let decrypt = |key: &str| EncryptionKey::from_password(key).decrypt(saved).ok();
            let secret = decrypt(hash.as_str()).or_else(|| {
                verified.and_then(|password| {
                    decrypt(HashedPassword::from(password).as_str())
                        .or_else(|| decrypt(password.as_str()))
                })
            });
            match (secret, &mapping.auth) {
                (Some(secret), _) => (secret, true),
                (None, MappingAuth::Password { .. }) => {
                    (saved.as_str().into(), saved.is_plaintext())
                }
                (None, MappingAuth::QuickConnect { .. }) => return Err(EncryptionError::Decrypt),
            }
        };
        Ok(SavedCredential { secret, certain })
    }

    /// Re-encrypt an old mapping with the configured secret, unless another
    /// writer changed it since it was read. Returns whether it did.
    pub(super) async fn upgrade_mapping(
        &self,
        db: impl sqlx::SqliteExecutor<'_>,
        mapping: &ServerMapping,
        secret: &Password,
    ) -> Result<bool, sqlx::Error> {
        let _changed = super::AuthChange;
        let column = match mapping.auth {
            MappingAuth::Password { .. } => "mapped_password",
            MappingAuth::QuickConnect { .. } => "encrypted_token",
        };
        // Only the two column literals above enter the statement. Values are bound.
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE server_mappings
             SET {column} = ?, credential_format = 'session_v1', updated_at = CURRENT_TIMESTAMP
             WHERE id = ? AND credential_format = 'legacy' AND {column} = ?"
        )))
        .bind(self.mapping_key.encrypt(secret)?)
        .bind(mapping.id)
        .bind(mapping.auth.secret())
        .execute(db)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    /// The mapping, upgraded if its credential can be read for certain.
    async fn upgraded(
        &self,
        mapping: ServerMapping,
        verified: Option<&Password>,
    ) -> Result<ServerMapping, sqlx::Error> {
        if mapping.credential_format != CredentialFormat::Legacy {
            return Ok(mapping);
        }
        let user = self.get_user_by_id(&mapping.user_id).await?;
        let user = user.ok_or(sqlx::Error::RowNotFound)?;
        match self.decrypt_mapping(&user, &mapping, verified) {
            Ok(saved) if saved.certain => {
                let upgraded = self.upgrade_mapping(&self.pool, &mapping, &saved.secret);
                upgraded.await?;
                sqlx::query_as("SELECT * FROM server_mappings WHERE id = ?")
                    .bind(mapping.id)
                    .fetch_one(&self.pool)
                    .await
            }
            _ => Ok(mapping),
        }
    }

    pub(crate) async fn get_server_mapping(
        &self,
        user_id: &str,
        server: ServerId,
    ) -> Result<Option<ServerMapping>, sqlx::Error> {
        let mapping =
            sqlx::query_as("SELECT * FROM server_mappings WHERE user_id = ? AND server_id = ?")
                .bind(user_id)
                .bind(server.as_i64())
                .fetch_optional(&self.pool)
                .await?;
        match mapping {
            Some(mapping) => self.upgraded(mapping, None).await.map(Some),
            None => Ok(None),
        }
    }

    pub(crate) async fn get_server_mapping_by_id(
        &self,
        mapping_id: i64,
    ) -> Result<Option<ServerMapping>, sqlx::Error> {
        let mapping = sqlx::query_as("SELECT * FROM server_mappings WHERE id = ?")
            .bind(mapping_id)
            .fetch_optional(&self.pool)
            .await?;
        match mapping {
            Some(mapping) => self.upgraded(mapping, None).await.map(Some),
            None => Ok(None),
        }
    }

    pub(crate) async fn set_mapping_backend_admin(
        &self,
        mapping_id: i64,
        is_backend_admin: bool,
    ) -> Result<(), sqlx::Error> {
        let _changed = super::AuthChange;
        sqlx::query("UPDATE server_mappings SET is_backend_admin = ? WHERE id = ?")
            .bind(is_backend_admin)
            .bind(mapping_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn sync_backend_admin_flags(
        &self,
        server_id: ServerId,
        admin_usernames: &[String],
        non_admin_usernames: &[String],
    ) -> Result<usize, sqlx::Error> {
        let mut updated = 0usize;
        let admin_set: std::collections::HashSet<String> = admin_usernames
            .iter()
            .map(|u| u.trim().to_ascii_lowercase())
            .filter(|u| !u.is_empty())
            .collect();
        let non_admin_set: std::collections::HashSet<String> = non_admin_usernames
            .iter()
            .map(|u| u.trim().to_ascii_lowercase())
            .filter(|u| !u.is_empty() && !admin_set.contains(u))
            .collect();

        for name in &admin_set {
            let res = sqlx::query(
                "UPDATE server_mappings SET is_backend_admin = TRUE \
                 WHERE server_id = ? AND lower(trim(mapped_username)) = ? AND is_backend_admin = FALSE",
            )
            .bind(server_id.as_i64())
            .bind(name)
            .execute(&self.pool)
            .await?;
            updated += res.rows_affected() as usize;
        }

        for name in &non_admin_set {
            let res = sqlx::query(
                "UPDATE server_mappings SET is_backend_admin = FALSE \
                 WHERE server_id = ? AND lower(trim(mapped_username)) = ? AND is_backend_admin = TRUE",
            )
            .bind(server_id.as_i64())
            .bind(name)
            .execute(&self.pool)
            .await?;
            updated += res.rows_affected() as usize;
        }

        if updated > 0 {
            let _changed = super::AuthChange;
        }
        Ok(updated)
    }

    /// Constant-time offline check against a mapped backend administrator's
    /// stored `SessionV1` password (used only when the backend server is
    /// unreachable, never on HTTP 401).
    pub(crate) async fn verify_backend_admin_mapping_password(
        &self,
        server_id: ServerId,
        username: &str,
        candidate: &str,
    ) -> Result<bool, sqlx::Error> {
        let wanted = username.trim();
        for mapping in self.mappings_on(server_id).await? {
            if !mapping.is_backend_admin
                || mapping.credential_format != CredentialFormat::SessionV1
                || !mapping.auth.username().trim().eq_ignore_ascii_case(wanted)
            {
                continue;
            }
            let Some(user) = self.get_user_by_id(&mapping.user_id).await? else {
                continue;
            };
            if let Ok(saved) = self.decrypt_mapping(&user, &mapping, None) {
                if crate::domain::security::constant_time_eq_secret(
                    candidate,
                    saved.secret.as_str(),
                ) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) async fn list_server_mappings(
        &self,
        user_id: &str,
    ) -> Result<Vec<ServerMapping>, sqlx::Error> {
        self.list_upgraded_mappings(user_id, None).await
    }

    /// Everybody's mappings to one server.
    pub(crate) async fn mappings_on(
        &self,
        server_id: ServerId,
    ) -> Result<Vec<ServerMapping>, sqlx::Error> {
        sqlx::query_as("SELECT * FROM server_mappings WHERE server_id = ? ORDER BY id")
            .bind(server_id.as_i64())
            .fetch_all(&self.pool)
            .await
    }

    /// With the user's `verified` password, more old credentials can be read.
    pub(crate) async fn list_upgraded_mappings(
        &self,
        user_id: &str,
        verified: Option<&Password>,
    ) -> Result<Vec<ServerMapping>, sqlx::Error> {
        let mut mappings: Vec<ServerMapping> =
            sqlx::query_as("SELECT * FROM server_mappings WHERE user_id = ? ORDER BY server_url")
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?;
        for mapping in &mut mappings {
            *mapping = self.upgraded(mapping.clone(), verified).await?;
        }
        Ok(mappings)
    }

    /// Persist an old password once the backend accepted it.
    pub(crate) async fn upgrade_validated_mapping(
        &self,
        mapping: &ServerMapping,
        password: &Password,
    ) -> Result<(), sqlx::Error> {
        if mapping.credential_format == CredentialFormat::Legacy
            && !self.upgrade_mapping(&self.pool, mapping, password).await?
        {
            return Err(sqlx::Error::Protocol(
                "mapping changed during validation; please retry".into(),
            ));
        }
        Ok(())
    }

    /// Resolve a backend account only when it identifies one virtual user on
    /// this server. Multiple devices are fine; ambiguous account aliases aren't.
    pub(crate) async fn virtual_user_id_for_backend(
        &self,
        server_id: ServerId,
        original_user_id: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT auth.user_id FROM login_sessions auth \
             JOIN server_mappings sm ON auth.mapping_id = sm.id \
             JOIN users u ON auth.user_id = u.id \
             WHERE sm.server_id = ? AND auth.original_user_id = ? \
             AND (auth.expires_at IS NULL OR auth.expires_at > ?) LIMIT 2",
        )
        .bind(server_id.as_i64())
        .bind(original_user_id)
        .bind(chrono::Utc::now())
        .fetch_all(&self.pool)
        .await?;
        Ok((ids.len() == 1).then(|| ids[0].clone()))
    }

    /// Delete a mapping and the sessions that use it. Returns whether it existed.
    pub(crate) async fn delete_server_mapping(&self, mapping_id: i64) -> Result<bool, sqlx::Error> {
        let changed = super::AuthChange;
        let owner: Option<String> =
            sqlx::query_scalar("DELETE FROM server_mappings WHERE id = ? RETURNING user_id")
                .bind(mapping_id)
                .fetch_optional(&self.pool)
                .await?;
        drop(changed);
        self.session_changes.send_replace(());
        let deleted = owner.is_some();
        if let Some(user_id) = owner {
            let _ = self.library_changes.send((user_id, None));
        }
        Ok(deleted)
    }

    /// Get all servers mapped to a user, sorted by priority
    pub(crate) async fn get_mapped_servers(
        &self,
        user_id: &str,
    ) -> Result<Vec<Server>, sqlx::Error> {
        Ok(self
            .caches
            .mapped_servers
            .get_or_load(user_id.to_owned(), self.load_mapped_servers(user_id))
            .await?
            .to_vec())
    }

    async fn load_mapped_servers(
        &self,
        user_id: &str,
    ) -> Result<std::sync::Arc<[Server]>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT s.* FROM servers s JOIN server_mappings sm ON s.id = sm.server_id
             WHERE sm.user_id = ? ORDER BY s.priority DESC, s.name ASC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(Server::from_row).collect()
    }
}
