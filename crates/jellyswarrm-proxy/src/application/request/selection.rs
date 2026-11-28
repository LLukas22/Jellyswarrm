//! Choose the backend for client-supplied IDs, respecting access scope and
//! server availability.
use super::routing::RoutingError;
use crate::{
    domain::ids::{ServerId, VirtualItemId},
    libraries::service::{
        VirtualLibraryAccessScope, VirtualLibraryResolution, VirtualLibraryService,
    },
    media::storage::{MediaMapping, MediaStorageService, MediaVersionMember},
    protocol::routes::{matches_case_insensitive, MEDIA_ID_QUERY_TAGS},
    protocol::url::contains_id,
    servers::compare_routes,
    servers::{Server, ServerStorageService},
    translation::url_processor::selected_media_source,
};
type Result<T> = std::result::Result<T, RoutingError>;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct UrlSelection {
    media: Arc<MediaStorageService>,
    servers: Arc<ServerStorageService>,
    libraries: Arc<VirtualLibraryService>,
    id_rules: crate::plugins::IdRules,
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
            id_rules: crate::plugins::IdRules::default(),
        }
    }

    /// Share the app's ID rules instead of the core-only default.
    pub(crate) fn with_id_rules(mut self, id_rules: crate::plugins::IdRules) -> Self {
        self.id_rules = id_rules;
        self
    }

    pub(crate) fn id_rules(&self) -> &crate::plugins::IdRules {
        &self.id_rules
    }

    pub(crate) async fn validate_media_access(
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

    pub(crate) async fn server_from_client_url(
        &self,
        url: &url::Url,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Option<Server>> {
        if let Some(scope) = scope {
            for tag in &self.id_rules.get().media_id_path_tags {
                if let Some(id) = contains_id(url, tag) {
                    self.validate_media_access(&id.into(), scope).await?;
                }
            }
            for (key, value) in url.query_pairs() {
                if matches_case_insensitive(&key, MEDIA_ID_QUERY_TAGS) {
                    for id in value.split(',') {
                        self.validate_media_access(&id.into(), scope).await?;
                    }
                }
            }
        }
        if let Some(source) = selected_media_source(url).map_err(RoutingError::InvalidSelection)? {
            let mut aggregate = None;
            for tag in &self.id_rules.get().media_id_path_tags {
                if let Some(id) = contains_id(url, tag) {
                    if let Some(group) = self.media.get_media_version_group(&id.into()).await? {
                        aggregate = Some(group);
                        break;
                    }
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
        for tag in &self.id_rules.get().media_id_path_tags {
            if let Some(id) = contains_id(url, tag) {
                if let Some(server) = self.server_from_media_id(&id.into(), scope).await? {
                    return Ok(Some(server));
                }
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
        if let Some(member) = self.media_version_member(id, scope, None).await? {
            return Ok(Some(member.server));
        }
        if self.media.get_media_version_group(id).await?.is_some() {
            let members = self
                .media
                .get_media_version_members_by_virtual_id(id)
                .await?;
            if scope
                .is_some_and(|scope| members.iter().all(|member| !scope.allows(member.server.id)))
            {
                return Err(RoutingError::AccessDenied);
            }
            return Err(RoutingError::UnavailableOwner);
        }
        if let Some(target) = self
            .libraries
            .routing_target(id.as_str(), scope, None)
            .await?
        {
            return Ok(Some(target.server));
        }
        match self.libraries.resolve(id.as_str(), scope).await? {
            VirtualLibraryResolution::Unknown | VirtualLibraryResolution::Empty { .. } => Ok(None),
            VirtualLibraryResolution::Resolved(_) => Err(RoutingError::UnavailableOwner),
        }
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

    async fn media_version_member(
        &self,
        id: &VirtualItemId,
        scope: Option<&VirtualLibraryAccessScope>,
        server: Option<ServerId>,
    ) -> std::result::Result<Option<MediaVersionMember>, sqlx::Error> {
        let members = self
            .media
            .get_media_version_members_by_virtual_id(id)
            .await?;
        let mut healthy = Vec::new();
        for member in members {
            if VirtualLibraryAccessScope::permits(member.server.id, scope, server)
                && self
                    .servers
                    .server_status(member.server.id)
                    .await
                    .is_healthy()
            {
                healthy.push(member);
            }
        }
        Ok(healthy.into_iter().max_by(|left, right| {
            compare_routes(
                &left.server,
                left.mapping.original_media_id.as_str(),
                &right.server,
                right.mapping.original_media_id.as_str(),
            )
        }))
    }
}
