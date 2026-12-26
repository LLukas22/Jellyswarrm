//! The versions of one item: every copy the caller can reach, merged into a
//! single document whose version selector lists them all.
use std::collections::HashSet;

use futures_util::future::join_all;
use jellyswarrm_media::{
    merge_playback_user_data, normalize_media_id, BaseItemKind, MediaItem, MediaKind, MediaSource,
    ServerId, UserData, VirtualItemId,
};
use serde_json::Value;
use tracing::warn;

use crate::{
    details::{cloned, shows::complete_folder},
    domain::ids::BackendItemId,
    error::ApplicationError,
    media::{
        storage::{
            MappedMember, MediaMapping, MediaVersionGroup, MediaVersionSourceObservation,
            ReconciliationGeneration, VersionCoverage,
        },
        version_preference::order_by_quality,
        MediaStorageService,
    },
    playback::PlaybackSession,
    protocol::url::{ensure_query_list_values, replace_path_id},
    request::{caller::AuthorizedTarget, ClientRequest},
    servers::Server,
    services::Services,
    upstream::response_json_to_payload,
};

/// How Jellyfin marks a source that belongs to another item.
const GROUPING_SOURCE_TYPE: &str = "Grouping";

/// The document `get_item_detail` fetched, and how it was found.
pub(crate) struct DetailMergeContext<'a> {
    pub(crate) request: &'a ClientRequest,
    pub(crate) requested_item_id: &'a str,
    /// Set when the client asked for one version instead of the merged item.
    pub(crate) selected_group: Option<MediaVersionGroup>,
    pub(crate) base_server: &'a Server,
    pub(crate) source_generation: ReconciliationGeneration,
}

/// One copy, with the versions and progress its backend lists for it.
#[derive(Debug)]
struct HostedCopy {
    member: MappedMember,
    sources: Vec<MediaSource>,
    user_data: Option<UserData>,
}

/// Point `request` at one copy. The path takes its virtual item ID: a version's
/// ID may belong to another item, and a backend ID would be translated twice.
pub(crate) fn normalize_detail_member(
    request: &mut reqwest::Request,
    mapping: &MediaMapping,
) -> Result<(), ApplicationError> {
    *request.url_mut() = replace_path_id(request.url(), "Items", mapping.virtual_media_id.as_str())
        .ok_or(ApplicationError::InvalidInput("missing item path"))?;
    Ok(())
}

/// Add the versions of every other copy. Unknown Jellyfin fields are kept.
pub(crate) async fn merge_media_detail(
    state: &Services,
    detail: DetailMergeContext<'_>,
    payload: &mut Value,
) -> Result<(), ApplicationError> {
    let media = &state.media_storage;
    let requested = detail.requested_item_id;
    let scope = detail.request.context.access_scope();
    let merged = media.get_media_version_group(&requested.into()).await?;
    let is_merged = merged.is_some();
    let group = merged.or_else(|| detail.selected_group.clone());
    if group.is_none() && scope.is_none() {
        return Ok(());
    }
    let mut item: MediaItem = response_json_to_payload(payload.take())?;
    if let Some(scope) = scope {
        let home = group.as_ref().map(|group| group.scope.as_str());
        preserve_media_parent_groups(state, [&mut item], scope.user_id(), home.as_slice()).await?;
    }
    if let Some(group) = group {
        let kind = MediaKind::from_item_kind(&item.item_type);
        if !is_merged || kind.is_some_and(MediaKind::has_media_sources) {
            merge_versions(state, &detail, &group, is_merged, &mut item).await?;
        } else {
            let viewer = Some(detail.request.context.viewer_key());
            let copies = media.get_media_version_members(group.id, viewer).await?;
            complete_folder(state, &detail.request.context, &copies, &mut item).await;
        }
        if is_merged {
            item.id = group.virtual_media_id.into_string();
            if let Some(data) = &mut item.user_data {
                data.item_id = Some(item.id.clone());
            }
        }
    }
    *payload = serde_json::to_value(item).map_err(ApplicationError::Serialization)?;
    Ok(())
}

async fn merge_versions(
    state: &Services,
    detail: &DetailMergeContext<'_>,
    group: &MediaVersionGroup,
    is_merged: bool,
    item: &mut MediaItem,
) -> Result<(), ApplicationError> {
    let media = &state.media_storage;
    let base = media.item(&item.id.as_str().into()).await?;
    let mapping = base
        .ok_or(ApplicationError::MissingIdentity("base media mapping"))?
        .mapping;
    let mut copies = fetch_other_copies(state, detail.request, group.id, mapping.id).await?;
    let base = HostedCopy {
        member: MappedMember {
            mapping,
            server: detail.base_server.clone(),
        },
        sources: item.media_sources.take().unwrap_or_default(),
        user_data: item.user_data.clone(),
    };
    copies.insert(0, base);

    let (mut sources, mut routes) = merge_sources(&copies);
    if state.prefer_best_version_enabled().await {
        preselect_version(
            &mut sources,
            (!is_merged).then_some(detail.requested_item_id),
        );
        // Only the default preselection says which version is best. Playback
        // without a named version uses it unless the viewer chose another.
        if is_merged && copies.len() > 1 {
            if let Some(server_id) = best_version_server(&sources, &copies) {
                let viewer = detail.request.context.viewer_key();
                let hints = &state.version_hints;
                hints.remember_best(viewer, group.id, server_id).await;
            }
        }
    }
    if is_merged {
        let progress = copies.iter().map(|copy| copy.user_data.as_ref());
        let latest = merge_playback_user_data(&mut item.user_data, progress);
        if let Some(source) = resume_source(state, detail.request, &copies[latest]).await {
            preselect_version(&mut sources, Some(source));
        }
    }

    let refreshed: Vec<i64> = copies.iter().map(|copy| copy.member.mapping.id).collect();
    routes.extend(playing_sources(state, group.id, &copies).await?);
    let generation = detail.source_generation;
    let replaced = media
        .store_media_version_sources(
            VersionCoverage::Complete,
            group.id,
            generation,
            &refreshed,
            &routes,
        )
        .await?;
    if !replaced {
        retain_routable(media, group.id, &mut sources).await?;
    }
    if !replaced || !sources.is_empty() {
        item.media_source_count = Some(sources.len().min(i32::MAX as usize) as i32);
        item.media_sources = Some(sources);
    }
    Ok(())
}

/// Ask the backends of all other copies at once. One that fails is left out.
async fn fetch_other_copies(
    state: &Services,
    request: &ClientRequest,
    group: i64,
    base: i64,
) -> Result<Vec<HostedCopy>, ApplicationError> {
    let viewer = Some(request.context.viewer_key());
    let media = &state.media_storage;
    let members = media.get_media_version_members(group, viewer).await?;
    let others = members.iter().map(|member| &member.mapping);
    let fetches = others
        .filter(|mapping| mapping.id != base)
        .filter_map(|mapping| {
            let target = request.context.target(mapping.server_id).ok()?;
            Some(fetch_copy(state, request, mapping.clone(), target))
        });
    let mut copies = Vec::new();
    for result in join_all(fetches).await {
        match result {
            Ok(copy) => copies.push(copy),
            Err(error) => warn!(
                error = &error as &dyn std::error::Error,
                "Media version detail fetch failed"
            ),
        }
    }
    copies.sort_by(|a, b| b.member.compare_route(&a.member));
    Ok(copies)
}

async fn fetch_copy(
    state: &Services,
    request: &ClientRequest,
    mapping: MediaMapping,
    target: AuthorizedTarget,
) -> Result<HostedCopy, ApplicationError> {
    let server = target.server().clone();
    let mut http = cloned(&request.http)?;
    normalize_detail_member(&mut http, &mapping)?;
    ensure_query_list_values(http.url_mut(), "Fields", &["MediaSources"]);
    let upstream = state.translation.to_backend(&target, &http).await?;
    let token = request.context.token();
    let snapshots = &state.catalog_snapshots;
    let document = snapshots.metadata(state, upstream, &target, token).await?;
    let item: MediaItem = response_json_to_payload(document)?;
    Ok(HostedCopy {
        member: MappedMember { mapping, server },
        sources: item.media_sources.unwrap_or_default(),
        user_data: item.user_data,
    })
}

/// The version to preselect so that it matches the merged progress.
async fn resume_source<'a>(
    state: &Services,
    request: &ClientRequest,
    copy: &'a HostedCopy,
) -> Option<&'a str> {
    let data = copy.user_data.as_ref()?;
    let mut sessions = request.context.sessions().iter();
    let (session, _) = sessions.find(|(_, server)| server.id == copy.member.server.id)?;
    let item = &copy.member.mapping.virtual_media_id;
    let registry = &state.playback_registry;
    let point = registry
        .observe_resume(
            session,
            item,
            data.playback_position_ticks,
            data.last_played_date.as_deref(),
        )
        .await?;
    let id = point.source.as_ref().map(VirtualItemId::as_str);
    let played = copy
        .sources
        .iter()
        .find(|source| Some(source.id.as_str()) == id);
    let source = played.or_else(|| copy.sources.first())?;
    Some(&source.id)
}

/// The sources of `copies` that anybody is playing right now. Playback can
/// negotiate one that no document lists (opening a live stream does), and it must
/// stay routable.
async fn playing_sources(
    state: &Services,
    group: i64,
    copies: &[HostedCopy],
) -> Result<Vec<MediaVersionSourceObservation>, ApplicationError> {
    let mut playing = Vec::new();
    for copy in copies.iter().map(|copy| &copy.member.mapping) {
        let registry = &state.playback_registry;
        for session in registry.sessions(|session| plays(session, copy)).await {
            let media = &state.media_storage;
            let route = media.get_media_version_source_route(group, &session.item_id);
            if route.await?.is_some_and(|route| route.id == copy.id) {
                playing.push(MediaVersionSourceObservation {
                    member_mapping_id: copy.id,
                    source_virtual_id: session.item_id,
                });
            }
        }
    }
    Ok(playing)
}

fn plays(session: &PlaybackSession, copy: &MediaMapping) -> bool {
    copy.server_id == session.server_id
        && session.original_item_id.as_ref() == Some(&copy.original_media_id)
}

/// A newer reconciliation won. Only list what it can still route.
async fn retain_routable(
    media: &MediaStorageService,
    group: i64,
    sources: &mut Vec<MediaSource>,
) -> Result<(), ApplicationError> {
    let mut routable = Vec::new();
    for source in sources.drain(..) {
        let id = source.id.as_str().into();
        let route = media.get_media_version_source_route(group, &id).await?;
        if route.is_some() {
            routable.push(source);
        }
    }
    *sources = routable;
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
    state: &Services,
    items: impl IntoIterator<Item = &'a mut MediaItem>,
    viewer: &str,
    scopes: &[&str],
) -> Result<(), ApplicationError> {
    let links = navigation_links(items);
    let ids = links
        .iter()
        .map(|id| VirtualItemId::from(id.as_str()).normalized())
        .collect();
    let parents = state
        .media_storage
        .media_parent_groups(ids, Some(viewer), scopes)
        .await?;
    for id in links {
        if let Some(aggregate) = parents.get(&VirtualItemId::from(id.as_str()).normalized()) {
            *id = aggregate.as_str().to_owned();
        }
    }
    Ok(())
}

/// Version selector entries, and which copy each of them belongs to. The first
/// copy is the item itself.
fn merge_sources(copies: &[HostedCopy]) -> (Vec<MediaSource>, Vec<MediaVersionSourceObservation>) {
    let mut seen_source_ids = HashSet::new();
    let mut sources = Vec::new();
    let mut observations = Vec::new();

    for (index, copy) in copies.iter().enumerate() {
        for mut source in copy.sources.clone() {
            if !seen_source_ids.insert(source.id.to_ascii_lowercase()) {
                continue;
            }

            source.name = Some(version_name(&source, &copy.member.server));
            if index > 0 {
                source.source_type = Some(GROUPING_SOURCE_TYPE.to_string());
            }
            observations.push(MediaVersionSourceObservation {
                member_mapping_id: copy.member.mapping.id,
                source_virtual_id: source.id.as_str().into(),
            });
            sources.push(source);
        }
    }

    (sources, observations)
}

/// The server that hosts the first (preselected) of the merged sources.
fn best_version_server(sources: &[MediaSource], copies: &[HostedCopy]) -> Option<ServerId> {
    let best = sources.first()?;
    let hosts = |copy: &&HostedCopy| {
        let mut sources = copy.sources.iter();
        sources.any(|source| source.id.eq_ignore_ascii_case(&best.id))
    };
    let copy = copies.iter().find(hosts)?;
    Some(copy.member.server.id)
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
        order_by_quality(sources);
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

/// Record negotiated playback sources and retain revision-fenced routability.
pub(crate) async fn record_playback_sources(
    media: &MediaStorageService,
    aggregate_id: &VirtualItemId,
    server: &Server,
    original_item_id: &BackendItemId,
    source_generation: ReconciliationGeneration,
    sources: &mut Vec<MediaSource>,
) -> Result<(), ApplicationError> {
    let Some(group) = media.get_media_version_group(aggregate_id).await? else {
        return Ok(());
    };
    let copies = media.get_media_version_members(group.id, None).await?;
    let Some(member) = copies.iter().find(|member| {
        member.mapping.server_id == server.id
            && &member.mapping.original_media_id == original_item_id
    }) else {
        return Ok(());
    };
    let observations = sources
        .iter()
        .map(|source| MediaVersionSourceObservation {
            member_mapping_id: member.mapping.id,
            source_virtual_id: source.id.as_str().into(),
        })
        .collect::<Vec<_>>();
    // Keep negotiated names identical to the versions advertised by details.
    for source in sources.iter_mut() {
        source.name = Some(version_name(source, server));
    }
    let sources_recorded = media
        .store_media_version_sources(
            VersionCoverage::Partial,
            group.id,
            source_generation,
            &[member.mapping.id],
            &observations,
        )
        .await?;
    if !sources_recorded {
        retain_routable(media, group.id, sources).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{config::MediaStreamingMode, servers::url::ServerUrl};

    use super::*;

    fn server(server_id: i64, name: &str) -> Server {
        Server {
            id: ServerId::new(server_id),
            name: name.to_string(),
            url: ServerUrl::parse("http://example:8096").unwrap(),
            priority: 100,
            media_streaming_mode: MediaStreamingMode::Redirect,
        }
    }

    fn mapping(id: i64, server_id: i64) -> MediaMapping {
        MediaMapping {
            id,
            virtual_media_id: format!("virtual-{id}").into(),
            original_media_id: format!("original-{id}").into(),
            server_id: ServerId::new(server_id),
        }
    }

    fn hosted(id: i64, server_name: &str, sources: Vec<MediaSource>) -> HostedCopy {
        HostedCopy {
            member: MappedMember {
                mapping: mapping(id, id),
                server: server(id, server_name),
            },
            sources,
            user_data: None,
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
            .map(|(id, height)| {
                hosted(
                    id,
                    &format!("svr{id}"),
                    vec![source(&format!("source-{id}"), None, Some(height))],
                )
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
            .map(|id| {
                hosted(
                    id,
                    &format!("svr{id}"),
                    ["theatrical", "directors"]
                        .map(|edition| {
                            source(&format!("source-{id}-{edition}"), Some(edition), None)
                        })
                        .to_vec(),
                )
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
    fn active_source_preservation_requires_the_exact_item_and_server() {
        let member = mapping(1, 1);
        let mut session = PlaybackSession {
            session_id: "player".into(),
            item_id: "source".into(),
            user_id: "viewer".into(),
            server_id: member.server_id,
            original_item_id: Some(member.original_media_id.clone()),
        };
        assert!(plays(&session, &member));
        session.original_item_id = Some("another-item".into());
        assert!(!plays(&session, &member));
        session.original_item_id = Some(member.original_media_id.clone());
        session.server_id = ServerId::new(99);
        assert!(!plays(&session, &member));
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
            hosted(1, "Primary", vec![source("source-a", Some("4K"), None)]),
            hosted(2, "Backup", vec![source("source-b", None, Some(1080))]),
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
            hosted(2, "Selected", vec![selected]),
            hosted(1, "Original", vec![source("original-source", None, None)]),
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
            hosted(1, "Primary", vec![source("same-source", None, None)]),
            hosted(2, "Backup", vec![source("same-source", None, None)]),
        ];

        let (sources, observations) = merge_sources(&hosted);

        assert_eq!(sources.len(), 1);
        assert_eq!(observations.len(), 1);
    }
}
