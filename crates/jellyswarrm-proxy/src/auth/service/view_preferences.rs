//! Home-view preferences shared by all devices on a proxy account.
use std::sync::Arc;

use sqlx::types::Json;

use crate::protocol::models::User;

use super::{epochs, UserAuthorizationService, UserId, ViewPreferences};

impl UserAuthorizationService {
    pub(crate) async fn personalize_profile(
        &self,
        user_id: &UserId,
        profile: &mut User,
    ) -> Result<(), sqlx::Error> {
        if let Some(preferences) = self.view_preferences(user_id).await? {
            preferences.apply_to_profile(profile);
        }
        Ok(())
    }

    pub(crate) async fn view_preferences(
        &self,
        user_id: &UserId,
    ) -> Result<Option<Arc<ViewPreferences>>, sqlx::Error> {
        self.caches
            .view_preferences
            .get_or_load(user_id.clone(), async {
                sqlx::query_as(
                    "SELECT ordered_views, my_media_excludes
                     FROM library_view_preferences WHERE user_id = ?",
                )
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .map(|row| row.map(Arc::new))
            })
            .await
    }

    pub(crate) async fn save_view_preferences(
        &self,
        user_id: &UserId,
        preferences: ViewPreferences,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO library_view_preferences (user_id, ordered_views, my_media_excludes)
             VALUES (?, ?, ?)
             ON CONFLICT(user_id) DO UPDATE SET
               ordered_views = COALESCE(excluded.ordered_views, library_view_preferences.ordered_views),
               my_media_excludes = COALESCE(excluded.my_media_excludes, library_view_preferences.my_media_excludes)",
        )
        .bind(user_id)
        .bind(preferences.ordered_views.map(Json))
        .bind(preferences.my_media_excludes.map(Json))
        .execute(&self.pool)
        .await?;
        epochs::VIEW_PREFERENCES.bump();
        Ok(())
    }
}
