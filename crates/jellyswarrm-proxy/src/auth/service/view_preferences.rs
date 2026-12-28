//! Home-view preferences belong to the proxy account and are read uncached.
use sqlx::types::Json;

use crate::{libraries::view_preferences::ViewPreferences, protocol::models::User};

use super::UserAuthorizationService;

impl UserAuthorizationService {
    pub(crate) async fn personalize_profile(
        &self,
        user_id: &str,
        profile: &mut User,
    ) -> Result<(), sqlx::Error> {
        if let Some(preferences) = self.view_preferences(user_id).await? {
            preferences.apply_to_profile(profile);
        }
        Ok(())
    }

    pub(crate) async fn view_preferences(
        &self,
        user_id: &str,
    ) -> Result<Option<ViewPreferences>, sqlx::Error> {
        type Ids = Option<Json<Vec<String>>>;
        let row: Option<(Ids, Ids)> = sqlx::query_as(
            "SELECT ordered_views, my_media_excludes FROM library_view_preferences WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(order, excluded)| ViewPreferences {
            ordered_views: order.map(|Json(ids)| ids),
            my_media_excludes: excluded.map(|Json(ids)| ids),
        }))
    }

    pub(crate) async fn save_view_preferences(
        &self,
        user_id: &str,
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
        Ok(())
    }
}
