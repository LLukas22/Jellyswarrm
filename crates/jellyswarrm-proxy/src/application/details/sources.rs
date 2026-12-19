//! Resolve authorized media-source detail routes and project backend item details.
use crate::protocol::models::enums::BaseItemKind;
use std::collections::HashSet;

use serde_json::Value;
use tokio::task::JoinSet;
use tracing::{error, warn};

use crate::application::media_services::MediaServices;
use crate::{
    application::error::ApplicationError,
    application::request::context::{RequestContext, TargetError},
    application::request::response::response_json_to_payload,
    auth::service::AuthorizationSession,
    domain::ids::normalize_media_id,
    libraries::service::VirtualLibraryAccessScope,
    media::storage::{
        MappedMember, MediaMapping, MediaVersionGroup, MediaVersionSourceObservation,
    },
    protocol::caller::JellyfinAuthorization,
    protocol::models::{MediaItem, MediaSource},
    protocol::url::{ensure_query_list_value, replace_path_id},
    servers::compare_routes,
    servers::storage::Server,
};

const MEDIA_SOURCES_FIELD: &str = "MediaSources";
const GROUPING_SOURCE_TYPE: &str = "Grouping";

/// Static inventories may replace refreshed member sources, but cannot revoke
/// a dynamically negotiated source still bound to this viewer's active player.
struct PreserveActiveNegotiatedSources;

impl PreserveActiveNegotiatedSources {
    fn retain(
        session: &crate::playback::PlaybackSession,
        route: &crate::media::storage::MediaVersionSourceRoute,
        refreshed_members: &[i64],
    ) -> bool {
        route.member_mapping.server_id == session.server_id
            && session.original_item_id.as_ref() == Some(&route.member_mapping.original_media_id)
            && refreshed_members.contains(&route.member_mapping.id)
    }
}

/// Select the owning item in client identity space, before backend translation.
/// Neither a source's ID nor a backend ID belongs in this path.
pub(super) fn normalize_detail_member(
    request: &mut reqwest::Request,
    mapping: &MediaMapping,
) -> Result<(), ApplicationError> {
    *request.url_mut() = replace_path_id(request.url(), "Items", mapping.virtual_media_id.as_str())
        .ok_or(ApplicationError::InvalidInput("missing item path"))?;
    Ok(())
}

pub(crate) struct DetailMergeContext<'a> {
    pub(crate) requested_item_id: &'a str,
    pub(crate) selected_group: Option<MediaVersionGroup>,
    pub(crate) base_server: &'a Server,
    pub(crate) auth: &'a Option<JellyfinAuthorization>,
    pub(crate) access_scope: Option<&'a VirtualLibraryAccessScope>,
    pub(crate) sessions: Option<&'a [(AuthorizationSession, Server)]>,
    pub(crate) original_request: &'a reqwest::Request,
    pub(crate) source_generation: crate::media::storage::ReconciliationGeneration,
}

#[derive(Debug)]
struct VersionHost {
    member: MappedMember,
    session: AuthorizationSession,
}

#[derive(Debug)]
struct HostedMediaSources {
    member_mapping: MediaMapping,
    server: Server,
    sources: Vec<MediaSource>,
    user_data: Option<crate::protocol::models::UserData>,
    is_primary: bool,
}

/// Merges all reachable members of a stable media group into one typed item
/// response. Unknown Jellyfin fields survive through the flattened DTO fields.
pub(crate) async fn merge_media_detail(
    state: &MediaServices,
    context: DetailMergeContext<'_>,
    proxy_api_key: Option<&str>,
    payload: &mut Value,
) -> Result<(), ApplicationError> {
    if let Some(scope) = context.access_scope {
        let mut item: MediaItem = response_json_to_payload(payload.clone())?;
        preserve_media_parent_groups(state, [&mut item], scope.user_id(), None).await?;
        *payload = serde_json::to_value(item).map_err(ApplicationError::Serialization)?;
    }
    let aggregate_group = state
        .media_storage
        .get_media_version_group(&context.requested_item_id.into())
        .await
        .map_err(storage_error)?;
    let is_aggregate = aggregate_group.is_some();
    let Some(group) = aggregate_group.or_else(|| context.selected_group.clone()) else {
        return Ok(());
    };

    let mut item: MediaItem = response_json_to_payload(payload.clone())?;
    let Some(base_mapping) = state
        .media_storage
        .get_media_mapping_by_virtual(&item.id.as_str().into())
        .await
        .map_err(storage_error)?
    else {
        return Err(ApplicationError::MissingIdentity("base media mapping"));
    };

    let members = state
        .media_storage
        .get_media_version_members(group.id)
        .await
        .map_err(storage_error)?;
    let mut hosts = context
        .sessions
        .map(|sessions| authorized_hosts(members, sessions, context.access_scope, base_mapping.id))
        .unwrap_or_default();
    hosts.sort_by(|a, b| b.member.compare_route(&a.member));

    let mut hosted_sources = fetch_member_sources(state, &context, proxy_api_key, hosts).await;
    hosted_sources.sort_by(compare_hosted_sources);
    hosted_sources.insert(
        0,
        HostedMediaSources {
            member_mapping: base_mapping,
            server: context.base_server.clone(),
            sources: item.media_sources.take().unwrap_or_default(),
            user_data: item.user_data.clone(),
            is_primary: true,
        },
    );

    let refreshed_member_mapping_ids = hosted_sources
        .iter()
        .map(|hosted| hosted.member_mapping.id)
        .collect::<Vec<_>>();
    let (mut sources, mut observations) = merge_sources(&hosted_sources);
    if state.prefer_best_version_enabled().await {
        preselect_version(
            &mut sources,
            (!is_aggregate).then_some(context.requested_item_id),
        );
        // Only the default preselection says which version is best. Playback
        // without a named version uses it unless the viewer chose another.
        if is_aggregate && hosted_sources.len() > 1 {
            if let Some(server_id) = best_version_server(&sources, &hosted_sources) {
                state.version_hints.remember_best(group.id, server_id).await;
            }
        }
    }
    if is_aggregate {
        item.id = group.virtual_media_id.as_str().to_owned();
        if crate::media::identity::MediaKind::from_item_kind(&item.item_type)
            .is_some_and(|kind| kind.has_media_sources())
        {
            let winner = crate::media::grouping::merge_playback_user_data(
                &mut item.user_data,
                hosted_sources
                    .iter()
                    .map(|hosted| hosted.user_data.as_ref()),
            );
            if let Some(source) = resume_source(state, &context, &hosted_sources[winner]).await {
                preselect_version(&mut sources, Some(source));
            }
        }
        if let Some(data) = &mut item.user_data {
            data.item_id = Some(item.id.clone());
        }
    }

    if !sources.is_empty() {
        item.media_source_count = Some(sources.len().min(i32::MAX as usize) as i32);
        item.media_sources = Some(sources);
    }
    // A static detail inventory cannot revoke a source negotiated by an active
    // player (for example the dynamic source returned by LiveStreams/Open).
    if let Some(scope) = context.access_scope {
        for session in state
            .playback_registry
            .sessions_for_user(&scope.user_id().into())
            .await
        {
            let Some(route) = state
                .media_storage
                .get_media_version_source_route(group.id, &session.item_id)
                .await
                .map_err(storage_error)?
            else {
                continue;
            };
            if PreserveActiveNegotiatedSources::retain(
                &session,
                &route,
                &refreshed_member_mapping_ids,
            ) {
                observations.push(MediaVersionSourceObservation {
                    member_mapping_id: route.member_mapping.id,
                    source_virtual_id: session.item_id,
                });
            }
        }
    }
    let sources_replaced = state
        .media_storage
        .replace_media_version_sources(
            group.id,
            context.source_generation,
            &refreshed_member_mapping_ids,
            &observations,
        )
        .await
        .map_err(storage_error)?;
    if !sources_replaced {
        let mut routable_sources = Vec::new();
        for source in item.media_sources.take().unwrap_or_default() {
            if state
                .media_storage
                .get_media_version_source_route(group.id, &source.id.as_str().into())
                .await
                .map_err(storage_error)?
                .is_some()
            {
                routable_sources.push(source);
            }
        }
        item.media_source_count = Some(routable_sources.len().min(i32::MAX as usize) as i32);
        item.media_sources = Some(routable_sources);
    }
    *payload = serde_json::to_value(item).map_err(ApplicationError::Serialization)?;

    Ok(())
}

pub(crate) fn navigation_links<'a>(
    items: impl IntoIterator<Item = &'a mut MediaItem>,
) -> Vec<&'a mut String> {
    // Collect only navigation IDs. Image and playback IDs must stay source-owned.
    let mut links = Vec::new();
    for item in items {
        match item.item_type {
            BaseItemKind::Season | BaseItemKind::Episode => {
                if item.parent_id.is_some()
                    && (item.parent_id == item.series_id || item.parent_id == item.season_id)
                {
                    links.extend(item.parent_id.iter_mut());
                }
                links.extend(item.series_id.iter_mut());
                links.extend(item.season_id.iter_mut());
            }
            BaseItemKind::Audio | BaseItemKind::MusicAlbum => {
                links.extend(item.parent_id.iter_mut());
                for (key, value) in &mut item.extra {
                    if key.eq_ignore_ascii_case("AlbumId") {
                        if let Value::String(id) = value {
                            links.push(id);
                        }
                    } else if key.eq_ignore_ascii_case("ArtistItems")
                        || key.eq_ignore_ascii_case("AlbumArtists")
                    {
                        let Some(artists) = value.as_array_mut() else {
                            continue;
                        };
                        links.extend(artists.iter_mut().filter_map(|artist| {
                            let (_, Value::String(id)) = artist
                                .as_object_mut()?
                                .iter_mut()
                                .find(|(name, _)| name.eq_ignore_ascii_case("Id"))?
                            else {
                                return None;
                            };
                            Some(id)
                        }));
                    }
                }
            }
            _ => {}
        }
    }
    links
}

pub(crate) async fn preserve_media_parent_groups<'a>(
    state: &MediaServices,
    items: impl IntoIterator<Item = &'a mut MediaItem>,
    viewer: &str,
    catalog_scope: Option<&str>,
) -> Result<(), ApplicationError> {
    use crate::domain::ids::VirtualItemId;

    let links = navigation_links(items);
    let ids = links
        .iter()
        .map(|id| VirtualItemId::from(id.as_str()).normalized())
        .collect();
    let parents = state
        .media_storage
        .media_parent_groups(ids, viewer, catalog_scope)
        .await
        .map_err(storage_error)?;
    for id in links {
        if let Some(aggregate) = parents.get(&VirtualItemId::from(id.as_str()).normalized()) {
            *id = aggregate.as_str().to_owned();
        }
    }
    Ok(())
}

fn authorized_hosts(
    members: Vec<MappedMember>,
    sessions: &[(AuthorizationSession, Server)],
    access_scope: Option<&VirtualLibraryAccessScope>,
    base_mapping_id: i64,
) -> Vec<VersionHost> {
    members
        .into_iter()
        .filter(|member| member.mapping.id != base_mapping_id)
        .filter(|member| access_scope.is_none_or(|scope| scope.allows(member.mapping.server_id)))
        .filter_map(|member| {
            sessions
                .iter()
                .find(|(_session, server)| server.id == member.mapping.server_id)
                .map(|(session, server)| VersionHost {
                    member: MappedMember {
                        mapping: member.mapping,
                        server: server.clone(),
                    },
                    session: session.clone(),
                })
        })
        .collect()
}

fn compare_hosted_sources(
    left: &HostedMediaSources,
    right: &HostedMediaSources,
) -> std::cmp::Ordering {
    compare_routes(
        &left.server,
        left.member_mapping.original_media_id.as_str(),
        &right.server,
        right.member_mapping.original_media_id.as_str(),
    )
    .reverse()
}

async fn fetch_member_sources(
    state: &MediaServices,
    context: &DetailMergeContext<'_>,
    proxy_api_key: Option<&str>,
    hosts: Vec<VersionHost>,
) -> Vec<HostedMediaSources> {
    let mut join_set = JoinSet::new();

    for host in hosts {
        let Some(original_request) = context.original_request.try_clone() else {
            warn!("Failed to clone item detail request for media version fetch");
            continue;
        };
        join_set.spawn(fetch_member_source(
            state.clone(),
            original_request,
            context.auth.clone(),
            context.access_scope.cloned(),
            proxy_api_key.map(str::to_string),
            host,
        ));
    }

    let mut sources = Vec::new();
    while let Some(result) = join_set.join_next().await {
        match result {
            Ok(Ok(hosted)) => sources.push(hosted),
            Ok(Err(error)) => warn!(
                error = &error as &dyn std::error::Error,
                "Media version detail fetch failed"
            ),
            Err(join_error) => error!("Media version detail task aborted: {join_error}"),
        }
    }
    sources
}

async fn fetch_member_source(
    state: MediaServices,
    mut original_request: reqwest::Request,
    auth: Option<JellyfinAuthorization>,
    access_scope: Option<VirtualLibraryAccessScope>,
    proxy_api_key: Option<String>,
    host: VersionHost,
) -> Result<HostedMediaSources, ApplicationError> {
    if !state
        .server_storage
        .server_status(host.member.server.id)
        .await
        .is_healthy()
    {
        return Err(ApplicationError::UnavailableOwner);
    }

    normalize_detail_member(&mut original_request, &host.member.mapping)?;
    ensure_query_list_value(original_request.url_mut(), "Fields", MEDIA_SOURCES_FIELD);

    let context = RequestContext::new(
        &original_request,
        auth,
        None,
        Some(vec![(host.session, host.member.server.clone())]),
        access_scope,
    );
    let target = context
        .target(host.member.server.id)
        .map_err(|error| match error {
            TargetError::AccessDenied | TargetError::ViewerMismatch => {
                ApplicationError::AccessDenied
            }
            TargetError::UnavailableOwner => ApplicationError::UnavailableOwner,
        })?;
    let request = state
        .request_builder()
        .build(&target, &original_request)
        .await?;

    let response = state
        .catalog_snapshots
        .metadata(&state, request, &target, proxy_api_key.as_deref())
        .await?;
    let item: MediaItem = response_json_to_payload(response)?;

    Ok(HostedMediaSources {
        member_mapping: host.member.mapping,
        server: host.member.server,
        sources: item.media_sources.unwrap_or_default(),
        user_data: item.user_data,
        is_primary: false,
    })
}

/// Keep the version selector in sync with the owner of the merged progress.
async fn resume_source<'a>(
    state: &MediaServices,
    context: &DetailMergeContext<'_>,
    hosted: &'a HostedMediaSources,
) -> Option<&'a str> {
    let data = hosted.user_data.as_ref()?;
    let (session, _) = context
        .sessions?
        .iter()
        .find(|(_, s)| s.id == hosted.server.id)?;
    let member = &hosted.member_mapping.virtual_media_id;
    let point = state
        .playback_registry
        .observe_resume(session, member, data)
        .await?;
    let selected = point
        .source
        .as_ref()
        .and_then(|id| hosted.sources.iter().find(|s| s.id == id.as_str()));
    selected
        .or_else(|| hosted.sources.first())
        .map(|s| s.id.as_str())
}

fn merge_sources(
    hosted_sources: &[HostedMediaSources],
) -> (Vec<MediaSource>, Vec<MediaVersionSourceObservation>) {
    let mut seen_source_ids = HashSet::new();
    let mut sources = Vec::new();
    let mut observations = Vec::new();

    for hosted in hosted_sources {
        for mut source in hosted.sources.clone() {
            if !seen_source_ids.insert(source.id.to_ascii_lowercase()) {
                continue;
            }

            source.name = Some(version_name(&source, &hosted.server));
            if !hosted.is_primary {
                source.source_type = Some(GROUPING_SOURCE_TYPE.to_string());
            }
            observations.push(MediaVersionSourceObservation {
                member_mapping_id: hosted.member_mapping.id,
                source_virtual_id: source.id.as_str().into(),
            });
            sources.push(source);
        }
    }

    (sources, observations)
}

/// The server that hosts the first (preselected) of the merged sources.
fn best_version_server(
    sources: &[MediaSource],
    hosted_sources: &[HostedMediaSources],
) -> Option<crate::domain::ids::ServerId> {
    let best = sources.first()?;
    hosted_sources
        .iter()
        .find(|hosted| {
            hosted
                .sources
                .iter()
                .any(|source| source.id.eq_ignore_ascii_case(&best.id))
        })
        .map(|hosted| hosted.server.id)
}

/// A detail reload can name an exact edition, including one of several on one server.
fn preselect_version(sources: &mut [MediaSource], selected_id: Option<&str>) {
    if let Some(selected_id) = selected_id {
        let selected = normalize_media_id(selected_id);
        if let Some(index) = sources
            .iter()
            .position(|source| normalize_media_id(&source.id) == selected)
        {
            sources[..=index].rotate_right(1);
        }
    } else {
        crate::media::version_preference::order_by_quality(sources);
    }
}

pub(crate) fn version_name(source: &MediaSource, server: &Server) -> String {
    let name = source
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());

    // Jellyfin uses the entire filename when it has no local alternate versions.
    // Do not repeat that title in the version selector. For its standard layout
    // `Movie (2026)/Movie (2026) - theatrical.mkv`, keep only the version suffix.
    // An already shortened upstream name is a version label and stays intact.
    let version = match source.path.as_deref().and_then(|path| {
        let (directory, filename) = path.rsplit_once(['/', '\\'])?;
        let stem = filename.rsplit_once('.').map_or(filename, |(stem, _)| stem);
        let folder = directory.rsplit(['/', '\\']).next()?;
        Some((stem, folder))
    }) {
        Some((stem, folder)) if name.is_none_or(|name| name.eq_ignore_ascii_case(stem)) => stem
            .get(..folder.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(folder))
            .and_then(|_| stem.get(folder.len()..))
            .filter(|suffix| suffix.starts_with([' ', '-', '_', '.']))
            .map(|suffix| suffix.trim_start_matches([' ', '-', '_', '.'])),
        _ => name,
    }
    .map(str::trim)
    .map(|version| {
        version
            .strip_prefix('[')
            .and_then(|version| version.strip_suffix(']'))
            .unwrap_or(version)
            .trim()
    })
    .filter(|version| !version.is_empty());

    match version {
        Some(version) => format!("[{}][{version}]", server.name),
        None => format!("[{}]", server.name),
    }
}

fn storage_error(error: sqlx::Error) -> ApplicationError {
    ApplicationError::Storage(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::MediaStreamingMode, domain::ids::ServerId, servers::url::ServerUrl};
    use serde_json::json;

    fn server(server_id: i64, name: &str) -> Server {
        Server {
            id: ServerId::new(server_id),
            name: name.to_string(),
            url: ServerUrl::parse("http://example:8096").unwrap(),
            priority: 100,
            media_streaming_mode: MediaStreamingMode::Redirect,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn mapping(id: i64, server_id: i64) -> MediaMapping {
        MediaMapping {
            id,
            virtual_media_id: format!("virtual-{id}").into(),
            original_media_id: format!("original-{id}").into(),
            server_id: crate::domain::ids::ServerId::new(server_id),
            server_url: "http://example:8096".to_string(),
            created_at: chrono::Utc::now(),
        }
    }

    fn source(id: &str, name: Option<&str>, height: Option<i32>) -> MediaSource {
        serde_json::from_value(json!({
            "Id": id,
            "Name": name,
            "MediaStreams": height.map(|height| vec![json!({
                "Type": "Video",
                "Index": 0,
                "Height": height
            })])
        }))
        .unwrap()
    }

    #[test]
    fn version_labels_omit_filenames_but_preserve_editions() {
        for (name, path, expected) in [
            (Some("theatrical"), None, "[svr1][theatrical]"),
            (Some(" directors "), None, "[svr1][directors]"),
            (Some("[theatrical]"), None, "[svr1][theatrical]"),
            (Some("4K HDR"), Some("/media/Movie.mkv"), "[svr1][4K HDR]"),
            (
                Some("Movie (2026) - theatrical"),
                Some("/media/Movie (2026)/Movie (2026) - theatrical.mkv"),
                "[svr1][theatrical]",
            ),
            (
                Some("Movie (2026) - [directors]"),
                Some("/media/Movie (2026)/Movie (2026) - [directors].mkv"),
                "[svr1][directors]",
            ),
            (
                Some("Movie (2026)"),
                Some("/media/Movie (2026)/Movie (2026).mkv"),
                "[svr1]",
            ),
            (
                Some("Movie.2026.1080p.BluRay"),
                Some("/media/Movie (2026)/Movie.2026.1080p.BluRay.mkv"),
                "[svr1]",
            ),
            (
                Some("Movie (2026) - directors"),
                Some(r"D:\Movies\Movie (2026)\Movie (2026) - directors.mkv"),
                "[svr1][directors]",
            ),
            (
                Some("movie (2026) - theatrical"),
                Some("/media/Movie (2026)/movie (2026) - theatrical.mkv"),
                "[svr1][theatrical]",
            ),
            (
                Some("Movie sequel"),
                Some("/media/Movie/Movie sequel.mkv"),
                "[svr1][sequel]",
            ),
            (Some("Movies"), Some("/media/Movie/Movies.mkv"), "[svr1]"),
            (
                None,
                Some("/media/Movie/Movie - theatrical.mkv"),
                "[svr1][theatrical]",
            ),
            (None, None, "[svr1]"),
            (Some("  "), None, "[svr1]"),
        ] {
            let mut source = source("source", name, Some(1080));
            source.path = path.map(str::to_string);
            assert_eq!(
                version_name(&source, &server(1, "svr1")),
                expected,
                "{name:?}, {path:?}"
            );
        }
    }

    #[test]
    fn explicit_edition_wins_after_quality_preselection() {
        let mut sources = [
            source("theatrical", None, Some(1080)),
            source("directors", None, Some(720)),
            source("uhd", None, Some(2160)),
        ];
        preselect_version(&mut sources, None);
        assert_eq!(sources[0].id, "uhd");
        preselect_version(&mut sources, Some("directors"));
        assert_eq!(
            sources.each_ref().map(|s| s.id.as_str()),
            ["directors", "uhd", "theatrical"]
        );
    }

    #[test]
    fn best_version_server_follows_the_preselected_source() {
        let hosted = [(1, 1080), (2, 2160)]
            .into_iter()
            .map(|(id, height)| HostedMediaSources {
                member_mapping: mapping(id, id),
                server: server(id, &format!("svr{id}")),
                sources: vec![source(&format!("source-{id}"), None, Some(height))],
                user_data: None,
                is_primary: id == 1,
            })
            .collect::<Vec<_>>();
        let (mut sources, _) = merge_sources(&hosted);
        assert_eq!(
            best_version_server(&sources, &hosted),
            Some(ServerId::new(1))
        );
        preselect_version(&mut sources, None);
        assert_eq!(
            best_version_server(&sources, &hosted),
            Some(ServerId::new(2))
        );
    }

    #[test]
    fn two_editions_on_each_server_keep_distinct_source_routes() {
        let hosted = (1..=2)
            .map(|id| HostedMediaSources {
                member_mapping: mapping(id, id),
                server: server(id, &format!("svr{id}")),
                sources: ["theatrical", "directors"]
                    .map(|edition| source(&format!("source-{id}-{edition}"), Some(edition), None))
                    .to_vec(),
                user_data: None,
                is_primary: id == 1,
            })
            .collect::<Vec<_>>();
        let (sources, routes) = merge_sources(&hosted);
        assert_eq!(
            sources
                .iter()
                .map(|source| source.name.as_deref().unwrap())
                .collect::<Vec<_>>(),
            [
                "[svr1][theatrical]",
                "[svr1][directors]",
                "[svr2][theatrical]",
                "[svr2][directors]"
            ]
        );
        for (index, (source, route)) in sources.iter().zip(&routes).enumerate() {
            assert_eq!(route.source_virtual_id.as_str(), source.id);
            assert_eq!(route.member_mapping_id, (index / 2 + 1) as i64);
        }
    }

    #[test]
    fn active_source_preservation_requires_exact_owner_item_and_refreshed_member() {
        let member = mapping(1, 1);
        let route = crate::media::storage::MediaVersionSourceRoute {
            source_mapping: mapping(2, 1),
            member_mapping: member.clone(),
        };
        let mut session = crate::playback::PlaybackSession {
            session_id: "player".into(),
            item_id: route.source_mapping.virtual_media_id.clone(),
            user_id: "viewer".into(),
            server_id: member.server_id,
            original_item_id: Some(member.original_media_id.clone()),
        };
        assert!(PreserveActiveNegotiatedSources::retain(
            &session,
            &route,
            &[member.id]
        ));
        assert!(!PreserveActiveNegotiatedSources::retain(
            &session,
            &route,
            &[]
        ));
        session.original_item_id = Some("another-item".into());
        assert!(!PreserveActiveNegotiatedSources::retain(
            &session,
            &route,
            &[member.id]
        ));
        session.original_item_id = Some(member.original_media_id.clone());
        session.server_id = crate::domain::ids::ServerId::new(99);
        assert!(!PreserveActiveNegotiatedSources::retain(
            &session,
            &route,
            &[member.id]
        ));
    }

    #[test]
    fn member_detail_normalization_uses_item_virtual_identity_not_source_or_backend_id() {
        let mut member = mapping(1, 1);
        member.virtual_media_id = "11111111111111111111111111111111".into();
        // An upstream ID can itself look like another proxy ID. Feeding it to
        // the builder would translate that identity for a second time.
        member.original_media_id = "22222222222222222222222222222222".into();
        let mut request = reqwest::Request::new(
            reqwest::Method::GET,
            "http://proxy.example/jelly/Users/viewer/Items/33333333333333333333333333333333?Extension=one%2Ftwo&Extension=three"
                .parse()
                .unwrap(),
        );
        *request.body_mut() = Some("opaque body".into());
        normalize_detail_member(&mut request, &member).unwrap();
        assert_eq!(
            request.url().path(),
            "/jelly/Users/viewer/Items/11111111111111111111111111111111"
        );
        assert_eq!(
            request.url().query(),
            Some("Extension=one%2Ftwo&Extension=three")
        );
        assert_eq!(request.body().unwrap().as_bytes().unwrap(), b"opaque body");
    }

    #[test]
    fn preserves_source_ids_and_records_exact_routes() {
        let hosted = vec![
            HostedMediaSources {
                member_mapping: mapping(1, 1),
                server: server(1, "Primary"),
                sources: vec![source("source-a", Some("4K"), None)],
                user_data: None,
                is_primary: true,
            },
            HostedMediaSources {
                member_mapping: mapping(2, 2),
                server: server(2, "Backup"),
                sources: vec![source("source-b", None, Some(1080))],
                user_data: None,
                is_primary: false,
            },
        ];

        let (sources, observations) = merge_sources(&hosted);

        assert_eq!(sources[0].id, "source-a");
        assert_eq!(sources[1].id, "source-b");
        assert_eq!(sources[0].name.as_deref(), Some("[Primary][4K]"));
        assert_eq!(sources[1].name.as_deref(), Some("[Backup]"));
        assert_eq!(sources[0].source_type.as_deref(), None);
        assert_eq!(sources[1].source_type.as_deref(), Some("Grouping"));
        assert_eq!(observations[0].member_mapping_id, 1);
        assert_eq!(observations[0].source_virtual_id.as_str(), "source-a");
        assert_eq!(observations[1].member_mapping_id, 2);
        assert_eq!(observations[1].source_virtual_id.as_str(), "source-b");
    }

    #[test]
    fn selected_version_keeps_its_source_metadata_and_can_switch_back() {
        let selected: MediaSource = serde_json::from_value(json!({
            "Id": "selected-source",
            "Name": "Selected",
            "Type": "Default",
            "Path": "/selected/movie.mkv",
            "DirectStreamUrl": "/Videos/selected-owner/stream?MediaSourceId=selected-source",
            "MediaStreams": [{"Type": "Audio", "Index": 3, "Language": "deu"}],
            "DefaultAudioStreamIndex": 3,
            "SupportsDirectPlay": true
        }))
        .unwrap();
        let before = serde_json::to_value(&selected).unwrap();
        let (sources, routes) = merge_sources(&[
            HostedMediaSources {
                member_mapping: mapping(2, 2),
                server: server(2, "Selected"),
                sources: vec![selected],
                user_data: None,
                is_primary: true,
            },
            HostedMediaSources {
                member_mapping: mapping(1, 1),
                server: server(1, "Original"),
                sources: vec![source("original-source", None, None)],
                user_data: None,
                is_primary: false,
            },
        ]);
        let after = serde_json::to_value(&sources[0]).unwrap();
        for field in [
            "Id",
            "Type",
            "Path",
            "DirectStreamUrl",
            "MediaStreams",
            "DefaultAudioStreamIndex",
            "SupportsDirectPlay",
        ] {
            assert_eq!(after[field], before[field], "{field}");
        }
        assert_eq!(sources[1].id, "original-source");
        assert_eq!(sources[1].source_type.as_deref(), Some("Grouping"));
        assert_eq!(routes[0].member_mapping_id, 2);
        assert_eq!(routes[0].source_virtual_id.as_str(), "selected-source");
    }

    #[test]
    fn duplicate_source_ids_are_not_exposed_twice() {
        let hosted = vec![
            HostedMediaSources {
                member_mapping: mapping(1, 1),
                server: server(1, "Primary"),
                sources: vec![source("same-source", None, None)],
                user_data: None,
                is_primary: true,
            },
            HostedMediaSources {
                member_mapping: mapping(2, 2),
                server: server(2, "Backup"),
                sources: vec![source("same-source", None, None)],
                user_data: None,
                is_primary: false,
            },
        ];

        let (sources, observations) = merge_sources(&hosted);

        assert_eq!(sources.len(), 1);
        assert_eq!(observations.len(), 1);
    }
}
