//! Search only complete, compatible listings. The index follows the final
//! item order and contains no credentials, item payloads or independent cache.
mod facets;
mod home;
mod relations;
use crate::{CatalogEndpoint, CatalogQuery, Pagination, Projection, SortPolicy};
pub use home::MAX_BOUNDED_ROW_LIMIT;
use jellyswarrm_media::{BaseItemKind, MediaItem};
pub use relations::Selection;
use std::collections::HashMap;

/// What an inventory holds, or what a request needs it to hold: which items,
/// which of their fields, and in which order.
#[derive(Clone)]
pub struct SearchScope {
    /// Digest of the viewer, the sources and every parameter that selects
    /// items. An inventory only answers requests with the same key.
    key: [u8; 32],
    /// Copies of one title on several servers are listed as separate items.
    pub separate_copies: bool,
    has_parent: bool,
    complete_links: bool,
    /// A typed listing that includes every leaf kind of its libraries, so it
    /// also covers their untyped Latest feed.
    pub library_feed: bool,
    /// Digest of the viewer and all of their sources. Inventories that share
    /// it agree on what an item ID stands for, whatever part they list.
    pub id_key: Option<[u8; 32]>,
    kinds: Vec<String>,
    fields: Vec<String>,
    image_limit: Option<usize>,
    image_types: Vec<String>,
    missing: Option<bool>,
    pub sort: SortPolicy,
}

#[derive(Default, PartialEq)]
struct Filters {
    favorite: Option<bool>,
    played: Option<bool>,
    resumable: bool,
    genre_ids: Vec<String>,
    audio: Vec<String>,
    subtitles: Vec<String>,
    media_types: Vec<String>,
    years: Vec<i32>,
    ratings: Vec<String>,
    genres: Vec<String>,
    tags: Vec<String>,
}

impl Filters {
    fn user_state(&self) -> bool {
        self.favorite.is_some() || self.played.is_some() || self.resumable
    }

    fn uses_facets(&self) -> bool {
        !self.genre_ids.is_empty() || !self.audio.is_empty() || !self.subtitles.is_empty()
    }

    fn active(&self) -> bool {
        self.user_state()
            || self.uses_facets()
            || !self.media_types.is_empty()
            || !self.years.is_empty()
            || !self.ratings.is_empty()
            || !self.genres.is_empty()
            || !self.tags.is_empty()
    }

    fn matches(&self, title: &Title) -> Option<bool> {
        if self.uses_facets()
            && !title
                .facets
                .as_ref()?
                .matches(&self.genre_ids, &self.audio, &self.subtitles)?
        {
            return Some(false);
        }
        if self.user_state() {
            let (favorite, played, resumable) = title.state?;
            if self.favorite.is_some_and(|v| v != favorite)
                || self.played.is_some_and(|v| v != played)
                || (self.resumable && !resumable)
            {
                return Some(false);
            }
        }
        if !self.media_types.is_empty() {
            let media = title.media_type.as_deref()?;
            if !self
                .media_types
                .iter()
                .any(|m| m.eq_ignore_ascii_case(media))
            {
                return Some(false);
            }
        }
        Some(
            (self.years.is_empty() || title.year.is_some_and(|v| self.years.contains(&v)))
                && (self.ratings.is_empty()
                    || title
                        .rating
                        .as_ref()
                        .is_some_and(|v| self.ratings.iter().any(|r| r.eq_ignore_ascii_case(v))))
                && (self.genres.is_empty()
                    || title
                        .genres
                        .iter()
                        .any(|v| self.genres.iter().any(|g| g.eq_ignore_ascii_case(v))))
                && (self.tags.is_empty()
                    || title
                        .tags
                        .iter()
                        .any(|v| self.tags.iter().any(|t| t.eq_ignore_ascii_case(v)))),
        )
    }
}

/// A read that an [`Index`] may answer. [`Self::new`] interprets the client
/// query, the public fields narrow it further.
pub struct SearchRequest {
    /// Identifies a home row, whose positions the caller may remember.
    pub home_key: Option<[u8; 32]>,
    /// Follow relationships between items instead of listing all of them.
    pub selection: Option<Selection>,
    /// The search term has to be the whole name.
    pub exact_name: bool,
    /// Only items that premiere at or after this Unix time in seconds.
    pub upcoming_since: Option<i64>,
    pub excluded_kinds: Vec<String>,
    filters: Filters,
    pub scope: SearchScope,
    pub page: Pagination,
    term: Option<String>,
    ranked: bool,
}

impl SearchRequest {
    /// `None` when the query uses an endpoint, option or order that the index
    /// does not implement. `fingerprint` turns the parameters that select
    /// items into [`SearchScope`]'s key. It has to add the viewer and sources.
    pub fn new(
        query: &CatalogQuery,
        viewer: &str,
        sort: SortPolicy,
        fingerprint: impl FnOnce(&str) -> [u8; 32],
    ) -> Option<Self> {
        let directory = query.is_search_directory();
        if !directory && query.endpoint() != CatalogEndpoint::Items {
            return None;
        }
        let mut filters = Filters::default();
        let mut term = None;
        let mut ranked = true;
        let mut recursive = false;
        let mut kinds = Vec::new();
        let mut fields = Vec::new();
        let mut image_limit = None;
        let mut image_types = Vec::new();
        let mut missing = None;
        if !matches!(sort, SortPolicy::Fields(_) | SortPolicy::Random) {
            return None;
        }
        let mut exclusions = Vec::new();
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in query.parameters() {
            let key = key.to_ascii_lowercase();
            match key.as_str() {
                "api_key" | "apikey" | "enabletotalrecordcount" => continue,
                "searchterm" if term.is_none() && !value.trim().is_empty() => {
                    term = Some(value.trim().to_lowercase());
                    continue;
                }
                "recursive" if value.eq_ignore_ascii_case("true") && !recursive => {
                    recursive = true;
                    params.append_pair("recursive", "true");
                    continue;
                }
                "isfavorite" if !directory && filters.favorite.is_none() => {
                    filters.favorite = Some(value.to_ascii_lowercase().parse().ok()?);
                    continue;
                }
                "isplayed" if !directory && filters.played.is_none() => {
                    filters.played = Some(value.to_ascii_lowercase().parse().ok()?);
                    continue;
                }
                "filters" if !directory => {
                    for filter in value.split(',') {
                        match filter.trim().to_ascii_lowercase().as_str() {
                            "isfavorite" if filters.favorite.is_none() => {
                                filters.favorite = Some(true)
                            }
                            "isplayed" if filters.played.is_none() => filters.played = Some(true),
                            "isunplayed" if filters.played.is_none() => {
                                filters.played = Some(false)
                            }
                            "isresumable" => filters.resumable = true,
                            _ => return None,
                        }
                    }
                    continue;
                }
                "genreids" | "audiolanguages" | "subtitlelanguages" if !directory => {
                    for entry in value.split([',', '|']).map(str::trim) {
                        if entry.is_empty() {
                            return None;
                        }
                        match key.as_str() {
                            "genreids" => filters
                                .genre_ids
                                .push(jellyswarrm_media::normalize_media_id(entry)),
                            "audiolanguages" => filters.audio.push(entry.to_owned()),
                            _ => filters.subtitles.push(entry.to_owned()),
                        }
                    }
                    continue;
                }
                "years" if !directory => {
                    for year in value.split(',') {
                        filters.years.push(year.trim().parse().ok()?);
                    }
                    continue;
                }
                "genres" | "tags" | "officialratings" if !directory => {
                    let allowed = match key.as_str() {
                        "genres" => &mut filters.genres,
                        "tags" => &mut filters.tags,
                        _ => &mut filters.ratings,
                    };
                    for part in value.split('|') {
                        if part.trim().is_empty() {
                            return None;
                        }
                        allowed.push(part.trim().to_owned());
                    }
                    continue;
                }
                "includeitemtypes" if !directory => {
                    for kind in value.split(',') {
                        let kind = kind.trim();
                        if kind.is_empty() {
                            return None;
                        }
                        kinds.push(kind.to_ascii_lowercase());
                    }
                    continue;
                }
                "sortby" | "sortorder" => {
                    ranked = false;
                    continue;
                }
                "userid" if value.eq_ignore_ascii_case(viewer) => continue,
                "fields" => {
                    fields.extend(value.split(',').map(|f| f.trim().to_ascii_lowercase()));
                    continue;
                }
                "imagetypelimit" if image_limit.is_none() => {
                    image_limit = Some(value.parse().ok()?);
                    continue;
                }
                "ismissing" if !directory && missing.is_none() => {
                    missing = Some(value.to_ascii_lowercase().parse().ok()?);
                    continue;
                }
                "excludepersontypes" if directory => {
                    exclusions.extend(value.split(',').map(|f| f.trim().to_ascii_lowercase()));
                    continue;
                }
                "excludeitemtypes" if !directory => {
                    exclusions.extend(value.split(',').map(|f| f.trim().to_ascii_lowercase()));
                    continue;
                }
                "mediatypes"
                    if !directory
                        && !query
                            .parameters()
                            .iter()
                            .any(|(k, _)| k.eq_ignore_ascii_case("ExcludeItemTypes")) =>
                {
                    filters
                        .media_types
                        .extend(value.split(',').map(|s| s.trim().to_owned()));
                    continue;
                }
                "mediatypes" if !directory => {}
                "enableimagetypes" => {
                    image_types.extend(value.split(',').map(|s| s.trim().to_ascii_lowercase()));
                    continue;
                }
                "parentid" | "userid" | "enableimages" | "enableuserdata" => {}
                _ => return None,
            }
            params.append_pair(&key, value);
        }
        exclusions.sort();
        for exclusion in &exclusions {
            params.append_pair("exclude", exclusion);
        }
        if !directory && !recursive {
            return None;
        }
        let key = fingerprint(&params.finish());
        Some(Self {
            scope: SearchScope {
                key,
                separate_copies: false,
                has_parent: query.parent_id().is_some(),
                library_feed: false,
                complete_links: exclusions.is_empty(),
                id_key: None,
                kinds,
                fields,
                image_limit,
                image_types,
                missing,
                sort,
            },
            home_key: None,
            selection: None,
            exact_name: false,
            upcoming_since: None,
            excluded_kinds: Vec::new(),
            filters,
            term,
            page: query.pagination,
            ranked,
        })
    }

    /// Remove fields that `inventory` holds but this request did not ask for.
    /// Others are small, and stay. Among them are `ProviderIds` and `SortName`,
    /// which fetched listings also carry unasked, to be merged and sorted by.
    pub fn project_item(&self, value: &mut serde_json::Value, inventory: &SearchScope) {
        if let Some(item) = value.as_object_mut() {
            for field in ["Path", "Overview", "MediaStreams"] {
                if inventory
                    .fields
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(field))
                    && !self
                        .scope
                        .fields
                        .iter()
                        .any(|f| f.eq_ignore_ascii_case(field))
                {
                    item.remove(field);
                }
            }
        }
        let types = &self.scope.image_types;
        let allowed =
            |key: &str| types.is_empty() || types.iter().any(|t| t.eq_ignore_ascii_case(key));
        let limit = self.scope.image_limit.unwrap_or(usize::MAX);
        for key in ["ImageTags", "ImageBlurHashes"] {
            if let Some(tags) = value.get_mut(key).and_then(|v| v.as_object_mut()) {
                tags.retain(|kind, _| limit != 0 && allowed(kind));
            }
        }
        for key in ["BackdropImageTags", "ParentBackdropImageTags"] {
            if let Some(tags) = value.get_mut(key).and_then(|v| v.as_array_mut()) {
                tags.truncate(if allowed("Backdrop") { limit } else { 0 });
            }
        }
    }

    pub(crate) fn projects_fields(&self, inventory: &SearchScope) -> bool {
        inventory.fields.iter().any(|f| {
            matches!(f.as_str(), "path" | "overview" | "mediastreams")
                && !self.scope.fields.contains(f)
        }) || !self.scope.image_types.is_empty()
            || self.scope.image_limit.is_some()
    }

    pub(crate) fn is_resume(&self) -> bool {
        self.filters.resumable && self.selection.is_none() && self.term.is_none()
    }

    /// Lists everything in its scope, so its result can itself be indexed.
    pub fn is_inventory(&self) -> bool {
        self.upcoming_since.is_none()
            && self.excluded_kinds.is_empty()
            && self.term.is_none()
            && !self.filters.active()
            && self.scope.sort != SortPolicy::Random
    }

    /// Whether an inventory can supply items by ID.
    pub fn accepts_ids(&self, inventory: &SearchScope) -> bool {
        self.scope.id_key.is_some()
            && self.scope.id_key == inventory.id_key
            && self.accepts_projection(inventory)
    }

    fn accepts_projection(&self, inventory: &SearchScope) -> bool {
        self.scope
            .fields
            .iter()
            .all(|f| inventory.fields.contains(f))
            && inventory.fields.iter().all(|field| {
                self.scope.fields.contains(field)
                    || matches!(
                        field.as_str(),
                        "primaryimageaspectratio"
                            | "candelete"
                            | "mediasourcecount"
                            | "datecreated"
                            | "genres"
                            | "tags"
                            | "itemcounts"
                            | "parentid"
                            | "path"
                            | "overview"
                            | "mediastreams"
                            | "providerids"
                            | "sortname"
                    )
            })
            && (inventory.image_types.is_empty() || self.scope.image_types == inventory.image_types)
            && inventory
                .image_limit
                .is_none_or(|n| self.scope.image_limit.is_some_and(|m| m <= n))
            && (inventory.missing == self.scope.missing
                || (inventory.missing.is_none() && self.scope.missing == Some(false)))
    }

    /// Whether `index` covers this request. An empty page of a covering index
    /// is an answer, not a miss.
    pub fn accepts(&self, index: &Index) -> bool {
        let inventory = &index.scope;
        let coverage = if let Some(selection) = &self.selection {
            selection.accepts(index, self)
        } else {
            self.scope.key == inventory.key
                && self.scope.separate_copies == inventory.separate_copies
                && (inventory.kinds.is_empty()
                    || !self.scope.kinds.is_empty()
                        && self.scope.kinds.iter().all(|k| inventory.kinds.contains(k)))
        };
        coverage
            && self.accepts_projection(inventory)
            && (self.filters.genres.is_empty() || inventory.fields.iter().any(|f| f == "genres"))
            && (self.filters.tags.is_empty() || inventory.fields.iter().any(|f| f == "tags"))
            && (self.scope.sort == SortPolicy::Random
                || self.scope.sort == inventory.sort
                || (self.term.is_none()
                    && self.scope.sort.required_fields().iter().all(|f| {
                        inventory.sort.required_fields().contains(f)
                            || inventory.fields.contains(&f.to_ascii_lowercase())
                    })))
    }
}

struct Title {
    facets: Option<Box<facets::Facets>>,
    link: Option<Box<relations::Link>>,
    created: Option<i64>,
    premiere: Option<i64>,
    state: Option<(bool, bool, bool)>,
    media_type: Option<Box<str>>,
    year: Option<i32>,
    rating: Option<Box<str>>,
    genres: Box<[String]>,
    tags: Box<[String]>,
    kind: BaseItemKind,
    names: Box<str>,
    missing: bool,
}

impl Title {
    fn is_container(&self) -> bool {
        use BaseItemKind::{BoxSet, Folder, Playlist, Season, Series};
        matches!(self.kind, Series | Season | BoxSet | Playlist | Folder)
    }
}

/// Build-only fields. Once the index is published, the ID belongs to
/// positions and the order of in-progress items encodes their play dates.
pub(crate) struct PendingTitle {
    id: Box<str>,
    played: Option<Box<str>>,
    title: Title,
}

impl PendingTitle {
    pub(crate) fn new(item: &MediaItem, aliases: Option<&[String]>) -> Self {
        let mut names = String::new();
        for name in item
            .name
            .iter()
            .chain(&item.original_title)
            .chain(aliases.unwrap_or_default())
        {
            let name = name.to_lowercase();
            if !name.is_empty() && !names.split('\0').any(|n| n == name) {
                if !names.is_empty() {
                    names.push('\0');
                }
                names.push_str(&name);
            }
        }
        Self {
            id: item.id.as_str().into(),
            played: item
                .user_data
                .as_ref()
                .filter(|data| data.playback_position_ticks > 0)
                .and_then(|data| data.last_played_date.as_deref())
                .map(Into::into),
            title: Title {
                facets: facets::Facets::new(item, aliases.is_some()),
                link: relations::Link::new(item),
                premiere: item
                    .premiere_date
                    .as_deref()
                    .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                    .map(|date| date.timestamp()),
                created: item
                    .date_created
                    .as_deref()
                    .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                    .map(|date| date.timestamp_millis()),
                state: item
                    .user_data
                    .as_ref()
                    .map(|d| (d.is_favorite, d.played, d.playback_position_ticks > 0)),
                media_type: item
                    .extra
                    .get("MediaType")
                    .and_then(|v| v.as_str())
                    .map(Into::into),
                year: item.production_year,
                rating: item.official_rating.as_deref().map(Into::into),
                genres: item
                    .extra
                    .get("Genres")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                tags: item.tags.clone().unwrap_or_default().into(),
                kind: item.item_type.clone(),
                missing: item
                    .extra
                    .get("IsMissing")
                    .and_then(|v| v.as_bool())
                    .unwrap_or_else(|| {
                        item.extra.get("LocationType").and_then(|v| v.as_str()) == Some("Virtual")
                            && item.item_type.as_str() == "Episode"
                    }),
                names: names.into(),
            },
        }
    }
}

/// The index over the rows of one listing.
pub struct Index {
    pub scope: SearchScope,
    titles: Vec<Title>,
    resume: Option<Box<[usize]>>,
    video_resume: Option<Box<[usize]>>,
    next_up: Option<Box<[relations::NextEpisode]>>,
    latest: Option<(Box<[usize]>, usize)>,
    positions: HashMap<Box<str>, usize>,
    children: HashMap<usize, Vec<usize>>,
    unlinked: std::collections::HashSet<String>,
    // A Vec collected from sort keys can reuse their much larger buffer.
    // Charge and retain exactly one position per item.
    pub(crate) order: std::sync::Mutex<Option<(SortPolicy, Box<[usize]>)>>,
}

impl Index {
    pub(crate) fn new(
        scope: SearchScope,
        pending: impl ExactSizeIterator<Item = PendingTitle>,
    ) -> Self {
        let mut positions = HashMap::with_capacity(pending.len());
        let mut titles = Vec::with_capacity(pending.len());
        let mut resume = Some(Vec::new());
        for (i, row) in pending.enumerate() {
            match row.title.state {
                Some((_, _, true)) => {
                    if let Some(resume) = &mut resume {
                        resume.push((i, row.played, row.id.clone()));
                    }
                }
                // Only what plays can be resumed.
                None if row.title.is_container() => {}
                // A narrower request may still be answerable. Let normal
                // filtering decide whether the unknown row is relevant.
                None => resume = None,
                _ => {}
            }
            positions.insert(row.id, i);
            titles.push(row.title);
        }
        let resume = resume.map(|mut rows| {
            rows.sort_by(|(_, a, aid), (_, b, bid)| {
                jellyswarrm_media::compare_dates(b.as_deref(), a.as_deref())
                    .then_with(|| aid.cmp(bid))
            });
            rows.iter().map(|(pos, _, _)| *pos).collect()
        });
        // Retain positions, never another copy of a series or album DTO.
        let mut children = HashMap::<usize, Vec<usize>>::new();
        let mut unlinked = std::collections::HashSet::new();
        for (i, title) in titles.iter().enumerate() {
            if let Some(link) = &title.link {
                if let Some(parent) = positions.get(&link.parent) {
                    children.entry(*parent).or_default().push(i);
                }
            } else if matches!(
                title.kind,
                BaseItemKind::Episode | BaseItemKind::Season | BaseItemKind::Audio
            ) {
                unlinked.insert(title.kind.as_str().to_ascii_lowercase());
            }
        }
        let mut index = Self {
            resume,
            video_resume: None,
            next_up: None,
            latest: None,
            children,
            unlinked,
            scope,
            titles,
            positions,
            order: Default::default(),
        };
        index.build_home_rows();
        index
    }

    pub(crate) fn len(&self) -> usize {
        self.titles.len()
    }

    pub(crate) fn resume_order(&self) -> Option<&[usize]> {
        self.resume.as_deref()
    }

    /// The row that shows the item `id`.
    pub fn position(&self, id: &str) -> Option<usize> {
        self.positions.get(id).copied()
    }

    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .video_resume
                .as_deref()
                .map_or(0, std::mem::size_of_val)
            + self.resume.as_deref().map_or(0, std::mem::size_of_val)
            + self.next_up.as_deref().map_or(0, std::mem::size_of_val)
            + self
                .latest
                .as_ref()
                .map_or(0, |(rows, _)| std::mem::size_of_val(&**rows))
            + self.titles.len() * std::mem::size_of::<usize>()
            + self.titles.capacity() * std::mem::size_of::<Title>()
            + self.scope.image_types.capacity() * std::mem::size_of::<String>()
            + self
                .scope
                .image_types
                .iter()
                .map(String::capacity)
                .sum::<usize>()
            + self.scope.fields.capacity() * std::mem::size_of::<String>()
            + self
                .scope
                .fields
                .iter()
                .map(String::capacity)
                .sum::<usize>()
            + self.scope.kinds.capacity() * std::mem::size_of::<String>()
            + self.scope.kinds.iter().map(String::capacity).sum::<usize>()
            + self.children.capacity() * (std::mem::size_of::<(usize, Vec<usize>)>() + 1)
            + self
                .children
                .values()
                .map(|rows| rows.capacity() * std::mem::size_of::<usize>())
                .sum::<usize>()
            + self.unlinked.capacity() * (std::mem::size_of::<String>() + 1)
            + self.unlinked.iter().map(String::capacity).sum::<usize>()
            + self.positions.capacity() * (std::mem::size_of::<(Box<str>, usize)>() + 1)
            + self.positions.keys().map(|id| id.len()).sum::<usize>()
            + self
                .titles
                .iter()
                .map(|t| {
                    t.names.len()
                        + t.facets.as_ref().map_or(0, |f| f.bytes())
                        + t.link.as_ref().map_or(0, |link| link.bytes())
                        + t.media_type.as_ref().map_or(0, |v| v.len())
                        + t.rating.as_ref().map_or(0, |r| r.len())
                        + t.genres
                            .iter()
                            .chain(t.tags.iter())
                            .map(|v| std::mem::size_of::<String>() + v.capacity())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }

    /// Count the matching rows, or collect the filter options they offer.
    pub fn summary(
        &self,
        request: &SearchRequest,
        projection: Projection,
    ) -> Option<serde_json::Value> {
        use serde_json::json;
        use std::collections::BTreeSet;
        let (positions, total) = self.page(request, None)?;
        if projection == Projection::Filters2 {
            return facets::options(positions.into_iter().map(|i| &self.titles[i]));
        }
        if projection == Projection::Counts {
            let mut counts = json!({"MovieCount":0,"SeriesCount":0,"EpisodeCount":0,"ArtistCount":0,"ProgramCount":0,"TrailerCount":0,"SongCount":0,"AlbumCount":0,"MusicVideoCount":0,"BoxSetCount":0,"BookCount":0,"ItemCount":total});
            for i in positions {
                use BaseItemKind::*;
                let field = match self.titles[i].kind {
                    Movie => "MovieCount",
                    Series => "SeriesCount",
                    Episode => "EpisodeCount",
                    MusicArtist => "ArtistCount",
                    LiveTvProgram | Program | TvProgram => "ProgramCount",
                    Trailer => "TrailerCount",
                    Audio => "SongCount",
                    MusicAlbum => "AlbumCount",
                    MusicVideo => "MusicVideoCount",
                    BoxSet => "BoxSetCount",
                    Book => "BookCount",
                    _ => continue,
                };
                counts[field] = json!(counts[field].as_u64()? + 1);
            }
            return Some(counts);
        }
        let (mut genres, mut tags, mut ratings, mut years) = (
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        for i in positions {
            let title = &self.titles[i];
            genres.extend(title.genres.iter().map(String::as_str));
            tags.extend(title.tags.iter().map(String::as_str));
            ratings.extend(title.rating.as_deref());
            years.extend(title.year);
        }
        Some(json!({"Genres":genres,"Tags":tags,"OfficialRatings":ratings,"Years":years}))
    }

    pub(crate) fn page(
        &self,
        request: &SearchRequest,
        order: Option<&[usize]>,
    ) -> Option<(Vec<usize>, usize)> {
        self.window(request, order, request.page)
    }

    pub(crate) fn window(
        &self,
        request: &SearchRequest,
        order: Option<&[usize]>,
        page: Pagination,
    ) -> Option<(Vec<usize>, usize)> {
        if let Some(window) = self.home_window(request, page) {
            return Some(window);
        }
        let term = request.term.as_deref().unwrap_or_default();
        if request.selection.is_none()
            && request.is_inventory()
            && request.scope.kinds == self.scope.kinds
            && request.scope.missing == self.scope.missing
        {
            let total = self.titles.len();
            let start = page.start_index.min(total);
            let end = start.saturating_add(page.limit.unwrap_or(total)).min(total);
            let positions = match order {
                Some(order) => order[start..end].to_vec(),
                None => (start..end).collect(),
            };
            return Some((positions, total));
        }
        let order = match request.selection.as_ref().and_then(Selection::parent) {
            Some(id) => Some(self.children.get(&self.position(id)?)?.as_slice()),
            None => order,
        };
        let mut buckets = [Vec::new(), Vec::new(), Vec::new()];
        for i in 0..order.map_or(self.titles.len(), |rows| rows.len()) {
            let position = order.map_or(i, |order| order[i]);
            let title = &self.titles[position];
            if request.scope.missing == Some(false) && self.scope.missing.is_none() && title.missing
            {
                continue;
            }
            if !request.scope.kinds.is_empty()
                && !request
                    .scope
                    .kinds
                    .iter()
                    .any(|k| k.eq_ignore_ascii_case(title.kind.as_str()))
            {
                continue;
            }
            if request
                .excluded_kinds
                .iter()
                .any(|k| k.eq_ignore_ascii_case(title.kind.as_str()))
            {
                continue;
            }
            if let Some(start) = request.upcoming_since {
                if title.premiere? < start {
                    continue;
                }
            }
            if !request.filters.matches(title)? {
                continue;
            }
            if request.exact_name && title.names.split('\0').next() != Some(term) {
                continue;
            }
            if term.is_empty() {
                buckets[0].push(position);
                continue;
            }
            let rank = title
                .names
                .split('\0')
                .filter(|name| name.contains(term))
                .map(|name| {
                    if !request.ranked || name == term {
                        0
                    } else if name.starts_with(term) {
                        1
                    } else {
                        2
                    }
                })
                .min();
            if let Some(rank) = rank {
                buckets[rank].push(position);
            }
        }
        if let Some(selection) = &request.selection {
            buckets[0] = selection.select(self, std::mem::take(&mut buckets[0]))?;
        }
        let total = buckets.iter().map(Vec::len).sum();
        let positions = buckets
            .into_iter()
            .flatten()
            .skip(page.start_index)
            .take(page.limit.unwrap_or(usize::MAX))
            .collect();
        Some((positions, total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ItemStore, ResponseShape, StoredListing};
    use std::sync::Arc;

    fn request(query: &str, viewer: u8) -> SearchRequest {
        let url = format!("http://proxy/Items?Recursive=true&SortBy=SortName&{query}");
        let query = CatalogQuery::from_url(&url.parse().unwrap());
        let sort = SortPolicy::from_query(&query);
        SearchRequest::new(&query, "viewer", sort, |_| [viewer; 32]).unwrap()
    }

    fn listing(query: &str) -> StoredListing {
        let scope = request(query, 1).scope;
        let mut listing = StoredListing::new(Arc::<ItemStore>::default());
        let mut rows = Vec::new();
        for (id, name, kind) in [("a", "Alpha", "Movie"), ("b", "Beta", "Series")] {
            let item = serde_json::json!({"Id": id, "Name": name, "Type": kind});
            let typed = serde_json::from_value(item.clone()).unwrap();
            rows.push((rows.len(), scope.sort.indexed_key(&typed, None)));
            listing.extend_values(std::iter::once(Ok(item))).unwrap();
        }
        listing.finish(rows, 2, ResponseShape::Counted, Some(scope))
    }

    #[test]
    fn an_index_answers_only_the_viewer_and_sources_it_was_built_for() {
        let listing = listing("");
        let index = listing.index().unwrap();
        let search = request("SearchTerm=beta", 1);
        assert!(search.accepts(index));
        assert_eq!(listing.search_positions(&search), Some((vec![1], 1)));
        assert!(!request("SearchTerm=beta", 2).accepts(index));

        // Reading by ID needs the same viewer and sources as well.
        let mut by_id = request("", 1);
        assert!(!by_id.accepts_ids(&index.scope));
        let mut inventory = index.scope.clone();
        inventory.id_key = Some([1; 32]);
        by_id.scope.id_key = Some([2; 32]);
        assert!(!by_id.accepts_ids(&inventory));
        by_id.scope.id_key = Some([1; 32]);
        assert!(by_id.accepts_ids(&inventory));
    }

    #[test]
    fn an_index_answers_only_the_kinds_and_fields_it_holds() {
        let movies = listing("IncludeItemTypes=Movie");
        let movies = movies.index().unwrap();
        assert!(request("IncludeItemTypes=movie", 1).accepts(movies));
        assert!(!request("IncludeItemTypes=Movie,Series", 1).accepts(movies));
        assert!(!request("", 1).accepts(movies));
        assert!(!request("IncludeItemTypes=Movie&Fields=Overview", 1).accepts(movies));
        assert!(!request("IncludeItemTypes=Movie&Genres=Drama", 1).accepts(movies));
    }

    #[test]
    fn an_index_adds_no_large_fields_and_drops_none_that_merging_needs() {
        let rich = listing("Fields=Overview,Path,ProviderIds,SortName");
        let scope = &rich.index().unwrap().scope;
        let search = request("Fields=Path", 1);
        assert!(search.accepts(rich.index().unwrap()));
        let mut item = serde_json::json!({
            "Id": "a", "Overview": "Plot", "Path": "/a", "ProviderIds": {"Tmdb": "1"}, "SortName": "alpha"
        });
        let mut expected = item.clone();
        expected.as_object_mut().unwrap().remove("Overview");
        search.project_item(&mut item, scope);
        assert_eq!(item, expected);
    }
}
