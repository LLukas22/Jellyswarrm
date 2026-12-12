//! Create, list, and enforce permissions for named virtual-user API keys.
use super::*;

impl UserAuthorizationService {
    pub(crate) async fn create_api_key(
        &self,
        issuer: &LocalUser,
        app_name: &str,
    ) -> Result<(VirtualUserApiKey, i64), sqlx::Error> {
        let _changed = super::AuthChange;
        let access_token = generate_token();
        let mut tx = self.pool.begin().await?;
        let key = sqlx::query_as::<_, VirtualUserApiKey>(
            r#"
            INSERT INTO virtual_user_api_keys (user_id, app_name, access_token)
            SELECT user_id, ?, ? FROM client_logins
            WHERE id = ? AND user_id = ? AND token_hash IS NOT NULL
            RETURNING id, user_id, app_name, access_token, created_at
            "#,
        )
        .bind(app_name.trim())
        .bind(access_token)
        .bind(issuer.login_id)
        .bind(&issuer.id)
        .fetch_one(&mut *tx)
        .await?;
        let login_id = sqlx::query_scalar("SELECT id FROM client_logins WHERE api_key_id=?")
            .bind(key.id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((key, login_id))
    }

    pub(crate) async fn list_api_keys(
        &self,
        user_id: &str,
    ) -> Result<Vec<VirtualUserApiKey>, sqlx::Error> {
        sqlx::query_as::<_, VirtualUserApiKey>(
            r#"
            SELECT id, user_id, app_name, access_token, created_at
            FROM virtual_user_api_keys
            WHERE user_id = ?
            ORDER BY id ASC
            "#,
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
    }

    /// The server mappings of an API key's user.
    pub(crate) async fn key_session_bindings(
        &self,
        user_id: &str,
        login_id: i64,
    ) -> Result<std::sync::Arc<[super::KeyBinding]>, sqlx::Error> {
        self.caches
            .key_bindings
            .get_or_load((user_id.to_owned(), login_id), async {
                sqlx::query_as(
                    "SELECT m.id, m.server_id, m.key_password_rejected, a.id IS NOT NULL
                     FROM client_logins l JOIN server_mappings m ON m.user_id=l.user_id
                     LEFT JOIN login_sessions a ON a.login_id=l.id AND a.mapping_id=m.id
                     WHERE l.user_id=? AND l.id=? AND l.api_key_id IS NOT NULL",
                )
                .bind(user_id)
                .bind(login_id)
                .fetch_all(&self.pool)
                .await
                .map(Into::into)
            })
            .await
    }

    pub(crate) async fn is_read_only_api_key(&self, token: &str) -> Result<bool, sqlx::Error> {
        use sha2::{Digest, Sha256};
        let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.caches
            .read_only_keys
            .get_or_load(
                hash,
                sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM virtual_user_api_keys \
                     WHERE access_token = ?)",
                )
                .bind(token)
                .fetch_one(&self.pool),
            )
            .await
    }

    pub(crate) async fn delete_api_key(
        &self,
        user_id: &str,
        token: &str,
    ) -> Result<bool, sqlx::Error> {
        let _changed = super::AuthChange;
        let deleted =
            sqlx::query("DELETE FROM virtual_user_api_keys WHERE user_id=? AND access_token=?")
                .bind(user_id)
                .bind(token)
                .execute(&self.pool)
                .await?
                .rows_affected()
                != 0;
        self.session_changes.send_replace(());
        Ok(deleted)
    }
}
