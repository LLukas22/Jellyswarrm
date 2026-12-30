//! Management UI reads are authorized by the current local mapping. Only
//! short-lived display data is shared across requests, never login handles.
use std::{sync::Arc, time::Duration};

use futures_util::{stream, StreamExt};
use jellyfin_api::models::{IncludeItemTypes, ItemsResponse, MediaFolder};
use jellyswarrm_media::ServerId;
use moka::future::Cache;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::{
    auth::{
        service::{MappingAuth, ServerMapping},
        temporary_login::TemporaryLogin,
    },
    libraries::service::{normalize_library_id, DiscoveredLibrary, VirtualLibraryAccessScope},
    servers::Server,
    services::Services,
};

pub(crate) const PAGE_SIZE: i32 = 20;
pub(crate) const WINDOW: Duration = Duration::from_secs(30);

#[derive(Clone, Hash, PartialEq, Eq)]
struct ViewKey {
    user: String,
    server: ServerId,
    url: String,
    mapping: i64,
    credential: [u8; 32],
    revision: u64,
}

#[derive(Clone)]
pub(crate) struct Folder {
    pub(crate) media: MediaFolder,
    pub(crate) count: Option<i32>,
}

impl Folder {
    fn needs_count(&self) -> bool {
        self.visible() && self.count.is_none()
    }

    fn visible(&self) -> bool {
        !self
            .media
            .collection_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("playlists"))
            && !self.media.name.eq_ignore_ascii_case("playlists")
    }
}

// One inventory per authorized mapping. Counts belong to that inventory, so
// replacing it cannot leave a second cache serving the previous folder list.
type Inventory = Arc<Mutex<Option<Vec<Folder>>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    Discovery,
    Force,
    MyMedia,
}

#[derive(Clone)]
pub(crate) struct MediaCard {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) has_image: bool,
}

#[derive(Clone)]
pub(crate) struct Page {
    pub(crate) items: Vec<MediaCard>,
    pub(crate) total_record_count: i32,
}

impl From<ItemsResponse> for Page {
    fn from(response: ItemsResponse) -> Self {
        Self {
            total_record_count: response.total_record_count,
            items: response
                .items
                .into_iter()
                .map(|item| MediaCard {
                    id: item.id,
                    name: item.name,
                    has_image: item
                        .image_tags
                        .is_some_and(|tags| tags.contains_key("Primary")),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ViewError {
    Access,
    Upstream,
    Storage,
}

#[derive(Clone)]
pub(crate) struct LibraryViews {
    services: Services,
    inventory: Cache<ViewKey, Inventory>,
    pages: Cache<(ViewKey, String, i32), Page>,
}

impl LibraryViews {
    pub(crate) fn new(services: Services) -> Self {
        Self {
            services,
            inventory: Cache::builder()
                .max_capacity(256)
                .time_to_live(WINDOW)
                .build(),
            pages: Cache::builder()
                .max_capacity(512)
                .time_to_live(WINDOW)
                .build(),
        }
    }

    pub(crate) async fn watch(&self, user: &str) {
        if let Ok(sessions) = self.services.user_authorization.sessions(user, None).await {
            for (session, server) in sessions {
                self.services.indexer.account(&session, &server, true);
            }
        }
    }

    async fn authorize(
        &self,
        user: &str,
        server: &Server,
    ) -> Result<(ViewKey, ServerMapping), ViewError> {
        let mapping = self
            .services
            .user_authorization
            .get_server_mapping(user, server.id)
            .await
            .map_err(|_| ViewError::Storage)?
            .ok_or(ViewError::Access)?;
        Ok((self.key(server, &mapping), mapping))
    }

    /// What an administrator lets `user` see.
    async fn scope(&self, user: &str) -> Result<VirtualLibraryAccessScope, ViewError> {
        let limits = self.services.virtual_library_service.library_limits(user);
        let limits = limits.await.map_err(|_| ViewError::Storage)?;
        Ok(VirtualLibraryAccessScope::new(user, []).limited_to(limits))
    }

    pub(crate) fn revision(&self, server: ServerId) -> u64 {
        self.services.indexer.library_revision(server)
    }

    fn key(&self, server: &Server, mapping: &ServerMapping) -> ViewKey {
        // Mapping edits can preserve the row ID. Fence even same-second edits
        // without keeping the mapped password or Quick Connect token.
        let mut digest = Sha256::new();
        digest.update(mapping.auth.label());
        digest.update(mapping.auth.username());
        digest.update([0]);
        match &mapping.auth {
            MappingAuth::Password { password, .. } => digest.update(password.as_str()),
            MappingAuth::QuickConnect {
                backend_user_id,
                token,
                ..
            } => {
                digest.update(backend_user_id);
                digest.update([0]);
                digest.update(token.as_str());
            }
        }
        ViewKey {
            user: mapping.user_id.to_string(),
            server: server.id,
            url: server.url.as_str().to_owned(),
            mapping: mapping.id,
            credential: digest.finalize().into(),
            revision: self.services.indexer.library_revision(server.id),
        }
    }

    /// Recheck current mappings before including any cached HTML data in
    /// the initial page. A cold server still loads independently via HTMX.
    pub(crate) async fn cached_folders(
        &self,
        user: &str,
        servers: &[Server],
    ) -> std::collections::HashMap<ServerId, Vec<Folder>> {
        let mut cached = std::collections::HashMap::new();
        let Ok(mappings) = self
            .services
            .user_authorization
            .list_server_mappings(user)
            .await
        else {
            return cached;
        };
        let by_id = servers
            .iter()
            .map(|s| (s.id, s))
            .collect::<std::collections::HashMap<_, _>>();
        let Ok(scope) = self.scope(user).await else {
            return cached;
        };
        for mapping in mappings {
            let Some(server) = by_id.get(&mapping.server_id) else {
                continue;
            };
            let Some(slot) = self.inventory.get(&self.key(server, &mapping)).await else {
                continue;
            };
            // Rendering the shell must never wait for a backend request.
            let Ok(guard) = slot.try_lock() else { continue };
            if let Some(folders) = guard.as_ref() {
                if !folders.iter().any(Folder::needs_count) {
                    cached.insert(
                        server.id,
                        folders
                            .iter()
                            .filter(|f| f.visible() && scope.allows_library(server.id, &f.media.id))
                            .cloned()
                            .collect(),
                    );
                }
            }
        }
        cached
    }

    pub(crate) async fn refresh_mapped_inventory(
        &self,
        user: &str,
        server: &Server,
        force: bool,
    ) -> Result<(), ViewError> {
        let read = if force { Read::Force } else { Read::Discovery };
        self.read(user, server, read).await.map(|_| ())
    }

    pub(crate) async fn folders(
        &self,
        user: &str,
        server: &Server,
    ) -> Result<Vec<Folder>, ViewError> {
        let mut folders = self.read(user, server, Read::MyMedia).await?;
        let scope = self.scope(user).await?;
        folders.retain(|f| f.visible() && scope.allows_library(server.id, &f.media.id));
        Ok(folders)
    }

    async fn read(
        &self,
        user: &str,
        server: &Server,
        read: Read,
    ) -> Result<Vec<Folder>, ViewError> {
        let (key, mapping) = self.authorize(user, server).await?;
        let slot = self
            .inventory
            .get_with(key, async { Inventory::default() })
            .await;
        let mut local = slot.lock().await;
        if let Some(folders) = local.as_ref() {
            if read == Read::Discovery
                || (read == Read::MyMedia && !folders.iter().any(Folder::needs_count))
            {
                return Ok(folders.clone());
            }
        }
        let login = self.login(server, &mapping).await?;
        let result = async {
            if local.is_none() || read == Read::Force {
                let generation = self
                    .services
                    .virtual_library_service
                    .begin_viewer_inventory()
                    .await
                    .map_err(|_| ViewError::Storage)?;
                let folders = login
                    .client
                    .get_media_folders(Some(&login.user.id))
                    .await
                    .map_err(|_| ViewError::Upstream)?;
                let observed: Vec<_> = folders
                    .iter()
                    .cloned()
                    .filter_map(|f| discovered(server.id, f))
                    .collect();
                self.services
                    .virtual_library_service
                    .record_viewer_libraries(
                        user,
                        server.id,
                        generation,
                        crate::libraries::service::Inventory::Complete,
                        &observed,
                    )
                    .await
                    .map_err(|_| ViewError::Storage)?;
                *local = Some(
                    folders
                        .into_iter()
                        .map(|media| Folder { media, count: None })
                        .collect(),
                );
            }
            let folders = local.as_mut().expect("inventory loaded");
            if read == Read::MyMedia {
                stream::iter(folders.iter_mut().filter(|f| f.needs_count()))
                    .for_each_concurrent(4, |folder| async {
                        folder.count = items(&login, &folder.media.id, None)
                            .await
                            .ok()
                            .map(|r| r.total_record_count);
                    })
                    .await;
            }
            Ok(folders.clone())
        }
        .await;
        login.close().await;
        result
    }

    /// Sign in with the account `user` linked to `server`. Close it when done.
    pub(crate) async fn sign_in(
        &self,
        user: &str,
        server: &Server,
    ) -> Result<TemporaryLogin, ViewError> {
        let (_, mapping) = self.authorize(user, server).await?;
        self.login(server, &mapping).await
    }

    async fn login(
        &self,
        server: &Server,
        mapping: &ServerMapping,
    ) -> Result<TemporaryLogin, ViewError> {
        self.services
            .mapping_authenticator
            .authenticate(server, mapping)
            .await
            .map_err(|error| {
                let user = mapping.auth.username();
                tracing::warn!(error = &error as &dyn std::error::Error, server = %server.name, user, "Could not sign in with a linked account");
                ViewError::Access
            })
    }

    pub(crate) async fn page(
        &self,
        user: &str,
        server: &Server,
        library: &str,
        offset: i32,
    ) -> Result<Page, ViewError> {
        let (key, mapping) = self.authorize(user, server).await?;
        if !self.scope(user).await?.allows_library(server.id, library) {
            return Err(ViewError::Access);
        }
        self.pages
            .try_get_with((key, library.to_owned(), offset), async {
                let login = self.login(server, &mapping).await?;
                let result = items(&login, library, Some(offset)).await.map(Page::from);
                login.close().await;
                result
            })
            .await
            .map_err(|e| *e)
    }
}

async fn items(
    login: &TemporaryLogin,
    library: &str,
    offset: Option<i32>,
) -> Result<ItemsResponse, ViewError> {
    login
        .client
        .get_items(
            &login.user.id,
            Some(library),
            true,
            Some(vec![
                IncludeItemTypes::Movie,
                IncludeItemTypes::Series,
                IncludeItemTypes::MusicAlbum,
                IncludeItemTypes::Audio,
            ]),
            Some(if offset.is_some() { PAGE_SIZE } else { 1 }),
            offset,
            offset.map(|_| "DateCreated".into()),
            offset.map(|_| "Descending".into()),
            None,
            None,
            None,
        )
        .await
        .map_err(|_| ViewError::Upstream)
}

pub(crate) fn discovered(server_id: ServerId, folder: MediaFolder) -> Option<DiscoveredLibrary> {
    if folder
        .collection_type
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("livetv"))
    {
        return None;
    }
    Some(DiscoveredLibrary {
        server_id,
        original_library_id: normalize_library_id(&folder.id),
        name: folder.name,
        collection_type: folder.collection_type.unwrap_or_default(),
    })
}
