//! Choose the backend for client-supplied IDs, respecting access scope and
//! server availability.
use super::routing::RoutingError;
use crate::{
    libraries::service::{VirtualLibraryAccessScope, VirtualLibraryService},
    media::storage::{MappedMember, MediaMapping, MediaStorageService},
    protocol::routes::{matches_case_insensitive, MEDIA_ID_PATH_TAGS, MEDIA_ID_QUERY_TAGS},
    protocol::url::contains_id,
    servers::{Server, ServerStorageService},
    translation::url_processor::selected_media_source,
};
use jellyswarrm_media::{ServerId, VirtualItemId};
type Result<T> = std::result::Result<T, RoutingError>;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct UrlSelection {
    media: Arc<MediaStorageService>,
    servers: Arc<ServerStorageService>,
    libraries: Arc<VirtualLibraryService>,
}
impl UrlSelection {
    pub(crate) fn new(
        media: Arc<MediaStorageService>,
        servers: Arc<ServerStorageService>,
        libraries: Arc<VirtualLibraryService>,
    ) -> Self {
        Self {
            media,
            servers,
            libraries,
        }
    }

    async fn validate_media_access(
        &self,
        id: &VirtualItemId,
        scope: &VirtualLibraryAccessScope,
    ) -> Result<()> {
        if let Some(mapping) = self.media.get_media_mapping_by_virtual(id).await? {
            if !scope.allows(mapping.server_id) {
                return Err(RoutingError::AccessDenied);
            }
        }
        let members = self
            .media
            .get_media_version_members_by_virtual_id(id)
            .await?;
        if !members.is_empty() && members.iter().all(|member| !scope.allows(member.server.id)) {
            return Err(RoutingError::AccessDenied);
        }
        Ok(())
    }

    pub(super) async fn validate_body_ids(
        &self,
        ids: &[String],
        scope: &VirtualLibraryAccessScope,
    ) -> Result<()> {
        for id in ids {
            self.validate_media_access(&id.as_str().into(), scope)
                .await?;
        }
        Ok(())
    }

    /// Validate every URL selection before routing and reuse the parsed path IDs.
    pub(super) async fn validated_path_ids(
        &self,
        url: &url::Url,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Vec<String>> {
        // Scan the path once; the passes below reuse its IDs in tag order.
        let path_ids: Vec<String> = MEDIA_ID_PATH_TAGS
            .iter()
            .filter_map(|tag| contains_id(url, tag))
            .collect();
        if let Some(scope) = scope {
            for id in &path_ids {
                self.validate_media_access(&id.as_str().into(), scope)
                    .await?;
            }
            for (key, value) in url.query_pairs() {
                if matches_case_insensitive(&key, MEDIA_ID_QUERY_TAGS) {
                    for id in value.split(',') {
                        self.validate_media_access(&id.into(), scope).await?;
                    }
                }
            }
        }
        Ok(path_ids)
    }

    pub(crate) async fn server_from_client_url(
        &self,
        url: &url::Url,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Option<Server>> {
        let path_ids = self.validated_path_ids(url, scope).await?;
        if let Some(source) = selected_media_source(url).map_err(RoutingError::InvalidSelection)? {
            let mut aggregate = None;
            for id in &path_ids {
                if let Some(group) = self
                    .media
                    .get_media_version_group(&id.as_str().into())
                    .await?
                {
                    aggregate = Some(group);
                    break;
                }
            }
            if let Some(group) = aggregate {
                let route = self
                    .media
                    .get_media_version_source_route(group.id, &source.as_str().into())
                    .await?
                    .ok_or_else(|| {
                        RoutingError::InvalidSelection(anyhow::anyhow!(
                            "media source does not belong to the requested media aggregate"
                        ))
                    })?;
                if scope.is_some_and(|scope| !scope.allows(route.member_mapping.server_id)) {
                    return Err(RoutingError::AccessDenied);
                }
                return Ok(self
                    .servers
                    .get_server_by_id(route.member_mapping.server_id)
                    .await?);
            }
            if let Some(server) = self.server_from_media_id(&source.into(), scope).await? {
                return Ok(Some(server));
            }
        }
        for id in &path_ids {
            if let Some(server) = self
                .server_from_media_id(&id.as_str().into(), scope)
                .await?
            {
                return Ok(Some(server));
            }
        }
        for (key, value) in url.query_pairs() {
            if matches_case_insensitive(&key, MEDIA_ID_QUERY_TAGS) {
                for id in value.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                    if let Some(server) = self.server_from_media_id(&id.into(), scope).await? {
                        return Ok(Some(server));
                    }
                }
            }
        }
        Ok(None)
    }

    async fn server_from_media_id(
        &self,
        id: &VirtualItemId,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Option<Server>> {
        if let Some((_, server)) = self.media.get_media_mapping_with_server(id).await? {
            if !VirtualLibraryAccessScope::permits(server.id, scope, None) {
                return Err(RoutingError::AccessDenied);
            }
            return Ok(Some(server));
        }
        if let Some(group) = self.media.get_media_version_group(id).await? {
            let mut members = self.media.get_media_version_members(group.id).await?;
            if let Some(scope) = scope {
                members.retain(|member| scope.allows(member.server.id));
                if members.is_empty() {
                    return Err(RoutingError::AccessDenied);
                }
            }
            return MappedMember::preferred_healthy(members, &self.servers)
                .await
                .map(|member| Some(member.server))
                .ok_or(RoutingError::UnavailableOwner);
        }
        Ok(self
            .libraries
            .routing_target(id.as_str(), scope, None)
            .await?
            .map(|member| member.server))
    }

    pub(crate) async fn client_media_mapping(
        &self,
        id: &VirtualItemId,
        scope: Option<&VirtualLibraryAccessScope>,
        server: Option<ServerId>,
    ) -> std::result::Result<Option<MediaMapping>, sqlx::Error> {
        if let Some(mapping) = self.media.get_media_mapping_by_virtual(id).await? {
            return Ok(
                VirtualLibraryAccessScope::permits(mapping.server_id, scope, server)
                    .then_some(mapping),
            );
        }
        if let Some(member) = self.media_version_member(id, scope, server).await? {
            return Ok(Some(member.mapping));
        }
        Ok(self
            .libraries
            .routing_target(id.as_str(), scope, server)
            .await?
            .map(|target| target.mapping))
    }

    pub(super) async fn media_version_member(
        &self,
        id: &VirtualItemId,
        scope: Option<&VirtualLibraryAccessScope>,
        server: Option<ServerId>,
    ) -> std::result::Result<Option<MappedMember>, sqlx::Error> {
        let members = self
            .media
            .get_media_version_members_by_virtual_id(id)
            .await?;
        let allowed = members
            .into_iter()
            .filter(|member| VirtualLibraryAccessScope::permits(member.server.id, scope, server));
        Ok(MappedMember::preferred_healthy(allowed, &self.servers).await)
    }
}
