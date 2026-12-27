//! Define media grouping and deduplication rules, separate from catalog-fetching workflows.
use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::disjoint::DisjointSets;
use crate::{
    protocol::body::fields,
    servers::{compare_routes, Server},
};
use jellyswarrm_catalog::{CatalogItem, ItemPresentation};
use jellyswarrm_media::{
    compare_dates, merge_playback_user_data, BaseItemKind, MediaAlias, MediaItem, MediaKind,
    NamedEntry, Playback, VirtualItemId,
};

#[derive(Debug, Clone)]
pub(crate) struct TaggedMediaItem {
    pub(crate) item: MediaItem,
    pub(crate) server: Server,
}

/// The position of the preferred server's copy among the usable ones.
pub(crate) fn best_route(
    copies: &[TaggedMediaItem],
    usable: impl Fn(&MediaItem) -> bool,
) -> Option<usize> {
    copies
        .iter()
        .enumerate()
        .filter(|(_, copy)| usable(&copy.item))
        .max_by(|(_, left), (_, right)| {
            compare_routes(&left.server, &left.item.id, &right.server, &right.item.id)
        })
        .map(|(index, _)| index)
}

#[derive(Debug)]
pub(crate) struct CatalogGroup<T> {
    has_media_aliases: bool,
    pub(crate) members: Vec<T>,
}

/// Pure catalog plan. Database-backed stable group IDs are applied only after
/// all observations have been reconciled.
/// Inputs carry translated IDs but original, undecorated upstream titles.
#[derive(Debug)]
pub(crate) struct MediaDedupPlan<T = TaggedMediaItem> {
    groups: Vec<CatalogGroup<T>>,
}

#[cfg(test)]
impl MediaDedupPlan {
    fn new(items: Vec<TaggedMediaItem>) -> Self {
        Self::group(
            items
                .into_iter()
                .map(|tagged| {
                    let aliases = MediaAlias::from_item(&tagged.item);
                    let fallback = duplicate_key(&tagged.item);
                    (tagged, aliases, fallback)
                })
                .collect::<Vec<_>>()
                .into_iter(),
        )
    }

    fn collapse(self, merged_ids: &HashMap<VirtualItemId, VirtualItemId>) -> Vec<CatalogItem> {
        self.joined(merged_ids, |member| member.item.id.as_str().into())
            .into_iter()
            .flat_map(|group| group.collapse(merged_ids, false).0)
            .collect()
    }
}

impl<T> MediaDedupPlan<T> {
    pub(crate) fn group<A: IntoIterator<Item = MediaAlias>>(
        items: impl ExactSizeIterator<Item = (T, A, String)>,
    ) -> Self {
        let mut sets = DisjointSets::new(items.len());
        let mut alias_owners = HashMap::new();
        let mut fallback_owners = HashMap::new();
        let mut members = Vec::with_capacity(items.len());
        for (index, (item, aliases, fallback)) in items.enumerate() {
            let mut aliases = aliases.into_iter().peekable();
            let has_aliases = aliases.peek().is_some();
            if has_aliases {
                for alias in aliases {
                    if let Some(owner) = alias_owners.insert(alias, index) {
                        sets.union(owner, index);
                    }
                }
            } else if let Some(owner) = fallback_owners.insert(fallback, index) {
                sets.union(owner, index);
            }
            members.push((item, has_aliases));
        }
        drop((alias_owners, fallback_owners));
        // The first member of a set opens its group, so earlier members are placed.
        let mut positions = Vec::with_capacity(members.len());
        let mut groups = Vec::<CatalogGroup<T>>::new();
        for (index, (item, has_media_aliases)) in members.into_iter().enumerate() {
            let first = sets.find(index);
            if first == index {
                positions.push(groups.len());
                groups.push(CatalogGroup {
                    has_media_aliases,
                    members: vec![item],
                });
            } else {
                positions.push(positions[first]);
                groups[positions[first]].members.push(item);
            }
        }
        Self { groups }
    }

    pub(crate) fn into_groups(self) -> Vec<CatalogGroup<T>> {
        self.groups
    }

    pub(crate) fn joined(
        self,
        merged_ids: &HashMap<VirtualItemId, VirtualItemId>,
        id: impl Fn(&T) -> VirtualItemId,
    ) -> Vec<CatalogGroup<T>> {
        if merged_ids.is_empty() {
            return self.groups;
        }
        let mut groups: Vec<CatalogGroup<T>> = Vec::new();
        let mut stable_indexes = HashMap::new();
        for group in self.groups {
            // The persisted alias bridge may be absent from this response.
            if let Some(merged) = group.stable(merged_ids, &id) {
                let index = *stable_indexes.entry(merged).or_insert(groups.len());
                if index < groups.len() {
                    groups[index].members.extend(group.members);
                    continue;
                }
            }
            groups.push(group);
        }

        groups
    }
}

impl<T> CatalogGroup<T> {
    /// The persisted ID of the item that all members are copies of.
    fn stable<'a>(
        &self,
        merged_ids: &'a HashMap<VirtualItemId, VirtualItemId>,
        id: impl Fn(&T) -> VirtualItemId,
    ) -> Option<&'a VirtualItemId> {
        let mut ids = self.members.iter().map(|m| merged_ids.get(&id(m)));
        let first = ids.next()??;
        (self.has_media_aliases && ids.all(|id| id == Some(first))).then_some(first)
    }

    pub(crate) fn try_load<E>(
        &self,
        load: impl FnMut(&T) -> Result<TaggedMediaItem, E>,
    ) -> Result<CatalogGroup<TaggedMediaItem>, E> {
        Ok(CatalogGroup {
            has_media_aliases: self.has_media_aliases,
            members: self.members.iter().map(load).collect::<Result<_, _>>()?,
        })
    }
}

impl CatalogGroup<TaggedMediaItem> {
    /// If collapsed, return the preferred copy so shared progress uses the same route.
    pub(crate) fn collapse(
        self,
        merged_ids: &HashMap<VirtualItemId, VirtualItemId>,
        retain_titles: bool,
    ) -> (Vec<CatalogItem>, Option<usize>) {
        let merged = self.stable(merged_ids, |member| member.item.id.as_str().into());
        let Some(merged) = merged.filter(|_| {
            let mut servers = HashSet::new();
            self.members
                .iter()
                .all(|member| member.item.item_type == BaseItemKind::Episode)
                || self
                    .members
                    .iter()
                    .all(|member| servers.insert(member.server.id))
        }) else {
            return (label_duplicate_group(self.members), None);
        };
        let presentation = if retain_titles && self.members.len() > 1 {
            let titles = self
                .members
                .iter()
                .flat_map(|m| m.item.name.iter().chain(&m.item.original_title));
            ItemPresentation::Merged(titles.cloned().collect())
        } else {
            ItemPresentation::Original
        };
        let (item, best) = merge_media_group(self.members, merged.as_str());
        (vec![CatalogItem { item, presentation }], Some(best))
    }
}

pub(crate) fn merge_media_group(
    mut members: Vec<TaggedMediaItem>,
    group_id: &str,
) -> (MediaItem, usize) {
    let advertises_versions = members.iter().any(|member| {
        MediaKind::from_item_kind(&member.item.item_type)
            .is_some_and(|kind| kind.has_media_sources())
    });
    let media_source_count = members
        .iter()
        .map(|member| member.item.media_source_count.unwrap_or(1).max(1) as i64)
        .sum::<i64>()
        .min(i32::MAX as i64) as i32;

    let best_index = best_route(&members, |_| true).expect("media group is never empty");

    let mut best = members.remove(best_index);
    if advertises_versions {
        merge_playback_user_data(
            &mut best.item.user_data,
            members.iter().map(|member| member.item.user_data.as_ref()),
        );
    } else if let Some(data) = &mut best.item.user_data {
        let others = members.iter().filter_map(|m| m.item.user_data.as_ref());
        others.for_each(|other| data.add_preferences(other));
    }

    for copy in &members {
        merge_genres(&mut best.item, &copy.item);
        let added = |item: &MediaItem| item.last_media_added().map(str::to_owned);
        let (known, other) = (added(&best.item), added(&copy.item));
        if compare_dates(other.as_deref(), known.as_deref()).is_gt() {
            let name = "DateLastMediaAdded".to_owned();
            best.item.extra.insert(name, other.into());
        }
    }

    best.item.id = group_id.to_string();
    if let Some(data) = &mut best.item.user_data {
        data.item_id = Some(group_id.to_string());
    }
    // Only playable items advertise the combined version count.
    if advertises_versions {
        best.item.media_source_count = Some(media_source_count);
    }
    (best.item, best_index)
}

/// Add the genres that only `copy` has, so that the title is found by them.
fn merge_genres(item: &mut MediaItem, copy: &MediaItem) {
    let same_name = |left: &Value, right: &Value| match (left.as_str(), right.as_str()) {
        (Some(left), Some(right)) => NamedEntry::same_name(left, right),
        _ => left == right,
    };
    let same_id = |left: &Value, right: &Value| left["Id"] == right["Id"];
    type Same<'a> = &'a dyn Fn(&Value, &Value) -> bool;
    for (field, same) in [
        ("Genres", &same_name as Same<'_>),
        ("GenreItems", &same_id as Same<'_>),
    ] {
        let genres = copy.extra.get(field).and_then(Value::as_array);
        let Some(genres) = genres.filter(|genres| !genres.is_empty()) else {
            continue;
        };
        let known = item.extra.entry(field.to_owned());
        if let Value::Array(known) = known.or_insert_with(|| Value::Array(Vec::new())) {
            for genre in genres {
                if !known.iter().any(|known| same(known, genre)) {
                    known.push(genre.clone());
                }
            }
        }
    }
}

fn label_duplicate_group(group: Vec<TaggedMediaItem>) -> Vec<CatalogItem> {
    // The server's name does not tell its own items apart.
    let first = group.first().map(|tagged| tagged.server.id);
    if group.iter().all(|tagged| Some(tagged.server.id) == first) {
        return group.into_iter().map(|tagged| tagged.item.into()).collect();
    }

    group
        .into_iter()
        .map(|tagged| CatalogItem {
            item: tagged.item,
            presentation: ItemPresentation::Duplicate(tagged.server.name),
        })
        .collect()
}

pub(crate) fn duplicate_key(item: &MediaItem) -> String {
    if item.item_type == BaseItemKind::Episode {
        return episode_duplicate_key(item);
    }

    if let Some(provider) = provider_identity(item) {
        return format!("content:provider:{provider}:{:?}", item.item_type);
    }

    let name = normalized_name(item);
    let year = item.production_year.unwrap_or_default();
    if let (BaseItemKind::Season, Some(series)) = (&item.item_type, &item.series_name) {
        let (series, number) = (normalize_title(series), item.number("IndexNumber"));
        return format!("content:season:{series}:{number:?}:{name}");
    }
    format!("content:title:{name}:{year}:{:?}", item.item_type)
}

fn episode_duplicate_key(item: &MediaItem) -> String {
    let user_key = item.user_data.as_ref().and_then(|data| data.key.as_deref());
    let user_key = user_key.map(str::trim);
    // Placeholders are empty or all zeros.
    if let Some(key) = user_key.filter(|key| key.chars().any(|character| character != '0')) {
        return format!("episode:userkey:{key}");
    }

    let number = |field| item.number(field).unwrap_or(0) as i32;
    let (season, episode) = (number("ParentIndexNumber"), number("IndexNumber"));
    if let Some(provider) = provider_identity(item) {
        return format!("episode:provider:{provider}:s{season}:e{episode}");
    }

    let series = item
        .series_name
        .as_deref()
        .map(normalize_title)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| normalized_name(item));
    format!("episode:fallback:{series}:s{season}:e{episode}")
}

fn provider_identity(item: &MediaItem) -> Option<String> {
    let ids = item.provider_ids.as_ref()?;
    ["Tmdb", "Imdb", "Tvdb"].into_iter().find_map(|provider| {
        let id = fields(ids, provider)
            .filter_map(|id| id.as_str())
            .find(|id| !id.is_empty())?;
        Some(format!("{}:{id}", provider.to_ascii_lowercase()))
    })
}

fn normalized_name(item: &MediaItem) -> String {
    let raw = item
        .sort_name
        .as_deref()
        .or(item.original_title.as_deref())
        .or(item.name.as_deref())
        .unwrap_or("");
    normalize_title(raw)
}

fn normalize_title(value: &str) -> String {
    let value = value.to_ascii_lowercase();
    let words = value.split(|character: char| !character.is_ascii_alphanumeric());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use jellyswarrm_media::{MediaKind, MediaProvider, ServerId};

    use crate::{config::MediaStreamingMode, servers::url::ServerUrl};

    use super::*;

    fn label_duplicates(items: Vec<TaggedMediaItem>) -> Vec<CatalogItem> {
        let items = items.into_iter().map(|tagged| {
            let key = duplicate_key(&tagged.item);
            (tagged, BTreeSet::new(), key)
        });
        MediaDedupPlan::group(items.collect::<Vec<_>>().into_iter()).collapse(&HashMap::new())
    }

    fn tagged(server_id: i64, priority: i32, name: &str, provider: &str) -> TaggedMediaItem {
        let item: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": format!("{server_id}-{name}"),
            "Name": name,
            "Type": "Movie",
            "ProviderIds": { "Tmdb": provider }
        }))
        .unwrap();

        TaggedMediaItem {
            item,
            server: server_fixture(server_id, priority),
        }
    }

    fn server_fixture(server_id: i64, priority: i32) -> Server {
        Server {
            id: ServerId::new(server_id),
            name: format!("Server {server_id}"),
            url: ServerUrl::parse("http://example:8096").unwrap(),
            priority,
            media_streaming_mode: MediaStreamingMode::Redirect,
        }
    }

    fn merged_ids(copies: &[&str]) -> HashMap<VirtualItemId, VirtualItemId> {
        let ids = copies.iter();
        ids.map(|id| ((*id).into(), "aggregate-id".into()))
            .collect()
    }

    #[test]
    fn merging_preserves_original_titles_even_when_they_look_like_server_labels() {
        let members = vec![
            tagged(1, 100, "Title [Server 1]", "42"),
            tagged(2, 50, "Title [Extended]", "42"),
        ];
        let merged = MediaDedupPlan::new(members)
            .collapse(&merged_ids(&["1-Title [Server 1]", "2-Title [Extended]"]));
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name.as_deref(), Some("Title [Server 1]"));
    }

    #[test]
    fn duplicates_are_kept_and_labeled_with_their_server() {
        let less: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "left",
            "Name": "Wistoria",
            "Type": "Series",
            "ChildCount": 12,
            "ProviderIds": { "Tmdb": "abc" }
        }))
        .unwrap();
        let more: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "right",
            "Name": "Wistoria",
            "Type": "Series",
            "ChildCount": 21,
            "ProviderIds": { "Tmdb": "abc" }
        }))
        .unwrap();
        let result = label_duplicates(vec![
            TaggedMediaItem {
                item: less,
                server: tagged(1, 100, "x", "abc").server,
            },
            TaggedMediaItem {
                item: more,
                server: tagged(2, 50, "x", "abc").server,
            },
        ]);
        assert!(result
            .iter()
            .all(|item| item.name.as_deref() == Some("Wistoria")));
        let result = result
            .into_iter()
            .map(CatalogItem::present)
            .collect::<Vec<_>>();
        assert_eq!(
            result
                .iter()
                .filter_map(|item| item.name.as_deref())
                .collect::<Vec<_>>(),
            vec!["Wistoria [Server 1]", "Wistoria [Server 2]"]
        );
    }

    #[test]
    fn same_title_with_different_provider_ids_is_not_a_duplicate() {
        let result = label_duplicates(vec![
            tagged(1, 100, "Crash", "1996"),
            tagged(2, 100, "Crash", "2004"),
        ]);

        assert_eq!(
            result
                .iter()
                .filter_map(|item| item.name.as_deref())
                .collect::<Vec<_>>(),
            vec!["Crash", "Crash"]
        );
    }

    #[test]
    fn same_title_with_different_production_years_is_not_a_duplicate() {
        let mut original = tagged(1, 100, "The Thing", "unused");
        original.item.provider_ids = None;
        original.item.production_year = Some(1982);
        let mut remake = tagged(2, 100, "The Thing", "unused");
        remake.item.provider_ids = None;
        remake.item.production_year = Some(2011);

        let result = label_duplicates(vec![original, remake]);

        assert_eq!(
            result
                .iter()
                .filter_map(|item| item.name.as_deref())
                .collect::<Vec<_>>(),
            vec!["The Thing", "The Thing"]
        );
    }

    #[test]
    fn duplicate_episodes_are_also_labeled_with_their_server() {
        let mut first = tagged(1, 100, "Pilot", "same");
        first.item.item_type = BaseItemKind::Episode;
        let mut second = tagged(2, 100, "Pilot", "same");
        second.item.item_type = BaseItemKind::Episode;

        let result = label_duplicates(vec![first, second]);
        assert!(result
            .iter()
            .all(|item| item.name.as_deref() == Some("Pilot")));
        let result = result
            .into_iter()
            .map(CatalogItem::present)
            .collect::<Vec<_>>();

        assert_eq!(
            result
                .iter()
                .filter_map(|item| item.name.as_deref())
                .collect::<Vec<_>>(),
            vec!["Pilot [Server 1]", "Pilot [Server 2]"]
        );
    }

    #[test]
    fn dedup_collapse_keeps_highest_priority_representative_and_advertises_versions() {
        let plan = MediaDedupPlan::new(vec![
            tagged(1, 50, "The Thing", "same"),
            tagged(2, 100, "The Thing", "same"),
        ]);
        let merged = plan.collapse(&merged_ids(&["1-The Thing", "2-The Thing"]));

        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].media_source_count,
            Some(2),
            "collapsed group must advertise its version count"
        );
        assert_eq!(merged[0].id, "aggregate-id");
        assert_eq!(merged[0].name.as_deref(), Some("The Thing"));
    }

    #[test]
    fn dedup_uses_the_canonical_server_order_for_equal_priorities() {
        let assignments = merged_ids(&["3-Same Movie", "1-Same Movie"]);
        let merged = MediaDedupPlan::new(vec![
            tagged(3, 100, "Same Movie", "same"),
            tagged(1, 100, "Same Movie", "same"),
        ])
        .collapse(&assignments);

        assert_eq!(merged[0].server_id, None);
        assert_eq!(merged[0].id, "aggregate-id");
        // Server 1 wins the canonical name/id tie break, irrespective of input.
        assert_eq!(merged[0].name.as_deref(), Some("Same Movie"));

        let merged_again = MediaDedupPlan::new(vec![
            tagged(1, 100, "Same Movie", "same"),
            tagged(3, 100, "Same Movie", "same"),
        ])
        .collapse(&assignments);

        assert_eq!(merged_again[0].id, merged[0].id);
    }

    #[test]
    fn same_server_copies_are_never_collapsed() {
        let assignments = merged_ids(&["1-Same Movie"]);
        let plan = MediaDedupPlan::new(vec![
            tagged(1, 100, "Same Movie", "same"),
            tagged(1, 100, "Same Movie", "same"),
        ]);
        let merged = plan.collapse(&assignments);

        assert_eq!(merged.len(), 2);
        assert_ne!(merged[0].id, "aggregate-id");
        assert_ne!(merged[1].id, "aggregate-id");
    }

    #[test]
    fn persisted_multi_server_group_keeps_aggregate_id_when_one_server_is_absent() {
        let merged = MediaDedupPlan::new(vec![tagged(1, 100, "Same Movie", "same")])
            .collapse(&merged_ids(&["1-Same Movie"]));

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "aggregate-id");
    }

    #[test]
    fn persisted_group_collapses_without_the_transitive_bridge_in_the_response() {
        let mut first = tagged(1, 50, "First", "42");
        first.item.media_source_count = Some(2);
        let mut last = tagged(3, 100, "Preferred", "unused");
        last.item.provider_ids = Some(serde_json::json!({"Imdb": "tt123"}));
        last.item.media_source_count = Some(3);
        // A persisted third member carries both Tmdb:42 and Imdb:tt123.
        let stable_groups = merged_ids(&["1-First", "bridge", "3-Preferred"]);

        for members in [vec![first.clone(), last.clone()], vec![last, first]] {
            let plan = MediaDedupPlan::new(members);
            assert_eq!(plan.groups.len(), 2);
            let merged = plan.collapse(&stable_groups);

            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0].id, "aggregate-id");
            assert_eq!(merged[0].name.as_deref(), Some("Preferred"));
            assert_eq!(merged[0].media_source_count, Some(5));
            assert_eq!(
                merged[0].provider_ids,
                Some(serde_json::json!({"Imdb": "tt123"}))
            );
        }
    }

    #[test]
    fn collapse_requires_every_visible_member_to_have_the_same_stable_group() {
        let plan = MediaDedupPlan::new(vec![
            tagged(1, 100, "Same Movie", "same"),
            tagged(2, 100, "Same Movie", "same"),
        ]);
        let mut stable_groups = merged_ids(&["1-Same Movie", "2-Same Movie"]);
        stable_groups.insert("2-Same Movie".into(), "different-aggregate".into());

        let visible = plan.collapse(&stable_groups);

        assert_eq!(visible.len(), 2);
        assert!(visible.iter().all(|item| item.id != "aggregate-id"));

        let plan = MediaDedupPlan::new(vec![
            tagged(1, 100, "Same Movie", "same"),
            tagged(2, 100, "Same Movie", "same"),
        ]);
        stable_groups.remove(&"2-Same Movie".into());
        assert_eq!(plan.collapse(&stable_groups).len(), 2);
    }

    #[test]
    fn only_authoritative_media_provider_ids_create_an_identity() {
        let collection_only: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "a",
            "Type": "Movie",
            "Name": "Sequel",
            "ProductionYear": 2026,
            "ProviderIds": { "TmdbCollection": "franchise" }
        }))
        .unwrap();
        assert!(MediaAlias::from_item(&collection_only).is_empty());

        let provider_backed: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "b",
            "Type": "Movie",
            "ProviderIds": { "Imdb": "tt123", "Tmdb": "42" }
        }))
        .unwrap();
        assert_eq!(
            MediaAlias::from_item(&provider_backed),
            BTreeSet::from([
                MediaAlias {
                    provider: MediaProvider::Imdb,
                    kind: MediaKind::Movie,
                    provider_id: "tt123".to_string(),
                },
                MediaAlias {
                    provider: MediaProvider::Tmdb,
                    kind: MediaKind::Movie,
                    provider_id: "42".to_string(),
                },
            ])
        );
    }

    #[test]
    fn unidentified_media_have_no_authoritative_aliases() {
        let unidentified: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "unidentified",
            "Type": "Movie",
            "Name": "No provider"
        }))
        .unwrap();
        assert!(MediaAlias::from_item(&unidentified).is_empty());
    }

    #[test]
    fn aliases_merge_transitively_across_provider_sets() {
        let first: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "first", "Type": "Movie", "ProviderIds": {"Tmdb": "42"}
        }))
        .unwrap();
        let bridge: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "bridge", "Type": "Movie", "ProviderIds": {"Tmdb": "42", "Imdb": "TT123"}
        }))
        .unwrap();
        let last: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "last", "Type": "Movie", "ProviderIds": {"Imdb": "tt123"}
        }))
        .unwrap();
        let plan = MediaDedupPlan::new(vec![
            TaggedMediaItem {
                item: first,
                server: server_fixture(1, 100),
            },
            TaggedMediaItem {
                item: bridge,
                server: server_fixture(2, 100),
            },
            TaggedMediaItem {
                item: last,
                server: server_fixture(3, 100),
            },
        ]);

        let merged = plan.collapse(&merged_ids(&["first", "bridge", "last"]));
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "aggregate-id");
    }

    fn typed_tagged(
        server_id: i64,
        priority: i32,
        id: &str,
        item_type: &str,
        provider: &str,
    ) -> TaggedMediaItem {
        let item: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": id,
            "Name": "Show",
            "Type": item_type,
            "ProviderIds": { "Tvdb": provider }
        }))
        .unwrap();
        TaggedMediaItem {
            item,
            server: server_fixture(server_id, priority),
        }
    }

    #[test]
    fn series_with_matching_providers_collapse_to_one_item_without_version_count() {
        let plan = MediaDedupPlan::new(vec![
            typed_tagged(1, 100, "s1", "Series", "tv-1"),
            typed_tagged(2, 100, "s2", "Series", "tv-1"),
        ]);
        let merged = plan.collapse(&merged_ids(&["s1", "s2"]));

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "aggregate-id");
        // Series carry no MediaSources, so collapsing must not invent a count.
        assert_eq!(merged[0].media_source_count, None);
    }

    #[test]
    fn episodes_with_matching_providers_collapse_and_advertise_versions() {
        let plan = MediaDedupPlan::new(vec![
            typed_tagged(1, 100, "e1", "Episode", "ep-9"),
            typed_tagged(2, 100, "e2", "Episode", "ep-9"),
        ]);
        let merged = plan.collapse(&merged_ids(&["e1", "e2"]));

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "aggregate-id");
        assert_eq!(merged[0].media_source_count, Some(2));
    }

    #[test]
    fn same_provider_id_across_types_never_merges() {
        let plan = MediaDedupPlan::new(vec![
            typed_tagged(1, 100, "movie", "Movie", "42"),
            typed_tagged(2, 100, "series", "Series", "42"),
            typed_tagged(3, 100, "episode", "Episode", "42"),
        ]);
        // No stable groups: nothing may collapse across kinds.
        let merged = plan.collapse(&HashMap::new());

        assert_eq!(merged.len(), 3);
    }

    #[test]
    fn series_aliases_carry_their_kind() {
        let series: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "s", "Type": "Series", "ProviderIds": {"Tvdb": "abc", "Tmdb": "42"}
        }))
        .unwrap();
        assert_eq!(
            MediaAlias::from_item(&series),
            BTreeSet::from([
                MediaAlias {
                    provider: MediaProvider::Tmdb,
                    kind: MediaKind::Series,
                    provider_id: "42".to_string(),
                },
                MediaAlias {
                    provider: MediaProvider::Tvdb,
                    kind: MediaKind::Series,
                    provider_id: "abc".to_string(),
                },
            ])
        );
    }

    #[test]
    fn legacy_storage_provider_strings_read_back_as_media() {
        let alias = MediaAlias::parse_storage("tmdb", "42").unwrap();
        assert_eq!(alias.provider, MediaProvider::Tmdb);
        assert_eq!(alias.kind, MediaKind::Movie);

        let series = MediaAlias {
            provider: MediaProvider::Tvdb,
            kind: MediaKind::Series,
            provider_id: "abc".to_string(),
        };
        assert_eq!(series.storage_provider(), "tvdb:series");
        assert_eq!(
            MediaAlias::parse_storage("tvdb:series", "abc").unwrap(),
            series
        );
    }
}
