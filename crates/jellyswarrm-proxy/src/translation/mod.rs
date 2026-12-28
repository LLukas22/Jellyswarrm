//! The virtual server and its backends name the same things differently: items,
//! users, live streams, URLs and credentials. [`Translator`] changes the names in
//! a request on the way to one backend, and in its answer on the way back.
//!
//! ```text
//! to_backend.rs      the whole request: URL, credentials, JSON body
//! to_client.rs       a JSON response
//! delivery_urls.rs   the media URLs in responses and playlists
//! ```
pub(crate) mod delivery_urls;
pub(crate) mod json;
mod to_backend;
mod to_client;
pub(crate) use to_backend::update_posted_guide;
pub(crate) use to_client::media_ids;

use std::sync::Arc;

use jellyswarrm_media::ServerId;

use crate::{
    auth::{service::AuthorizationSession, UserAuthorizationService},
    config::SettingsView,
    domain::user_id::UserId,
    libraries::VirtualLibraryService,
    media::MediaStorageService,
    playback::PlaybackRegistry,
};

pub(crate) struct Translator {
    pub(crate) media: Arc<MediaStorageService>,
    pub(crate) libraries: Arc<VirtualLibraryService>,
    pub(crate) users: Arc<UserAuthorizationService>,
    pub(crate) playback: Arc<PlaybackRegistry>,
    pub(crate) config: SettingsView,
    /// Where clients reach the proxy, without slashes.
    pub(crate) url_prefix: Option<String>,
}

pub(crate) const NO_ACCOUNT_ON_SERVER: &str =
    "Requested user has no mapping on the selected server";
pub(crate) const MIXED_PLAYLIST: &str = "Playlist track or entry is unavailable on the selected server; mixed-server playlists are unsupported";
pub(crate) const MIXED_COLLECTION: &str = "Collection item is unavailable on the selected server; mixed-server collections are unsupported";

impl Translator {
    /// The ID a user has on a server. `None` without an account there.
    pub(crate) async fn backend_user(
        &self,
        user_id: &str,
        session: Option<&AuthorizationSession>,
        server_id: ServerId,
    ) -> Result<Option<String>, sqlx::Error> {
        let user_id = UserId::new(user_id);
        if let Some(session) = session {
            if user_id == session.user_id || user_id == UserId::new(&session.original_user_id) {
                return Ok(Some(session.original_user_id.clone()));
            }
        }
        let mut sessions = self.users.sessions(&user_id, None).await?.into_iter();
        let on_server = sessions.find(|(_, server)| server.id == server_id);
        Ok(on_server.map(|(session, _)| session.original_user_id))
    }
}
