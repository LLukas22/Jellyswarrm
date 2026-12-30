//! Search only complete, compatible listings. The index follows the final
//! item order and contains no credentials, item payloads or independent cache.
//! What a search finds can depend on the viewer, the index itself does not.
mod facets;
mod home;
mod relations;
mod similar;
use crate::{
    credits::{Credits, CREDITS},
    personal::Personal,
    query::asks_only_for_lists,
    rows::Rows,
    CatalogEndpoint, CatalogQuery, Pagination, Projection, SortPolicy,
};
pub use home::MAX_BOUNDED_ROW_LIMIT;
use jellyswarrm_media::{
    BaseItemKind, ItemId, MediaItem, NamedEntry, NamedKind, PersonalData, Playback, UserData,
};
pub(crate) use relations::NextEpisode;
pub use relations::Selection;
pub use similar::{Reason, Recommendation};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// For whom an inventory was built, and from which sources. Viewers can share
/// the inventory itself, so the caller keeps this next to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeKeys {
    /// Digest of the viewer, the sources and every parameter that selects
    /// items. An inventory only answers requests with the same key.
    pub items: [u8; 32],
    /// Digest of the viewer and all of their sources. Inventories that share
    /// it agree on what an item ID stands for, whatever part they list.
    pub ids: Option<[u8; 32]>,
}

/// What an inventory holds, or what a request needs it to hold: which items,
/// which of their fields, and in which order.
#[derive(Clone, Debug)]
pub struct SearchScope {
    /// Copies of one title on several servers are listed as separate items.
    pub separate_copies: bool,
    has_parent: bool,
    complete_links: bool,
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

    fn matches(&self, index: &Index, row: usize) -> Option<bool> {
        let title = index.rows.title(row);
        if self.uses_facets()
            && !title
                .facets
                .as_ref()?
                .matches(&self.genre_ids, &self.audio, &self.subtitles)?
        {
            return Some(false);
        }
        if self.user_state() {
            let state = index.state(row)?;
            if self.favorite.is_some_and(|v| v != state.favorite)
                || self.played.is_some_and(|v| v != state.played)
                || (self.resumable && !state.resumable)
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
                        .any(|v| self.genres.iter().any(|g| NamedEntry::same_name(g, v))))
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
    /// A row of the home screen.
    pub is_home: bool,
    /// Follow relationships between items instead of listing all of them.
    pub selection: Option<Selection>,
    /// The search term has to be the whole name.
    pub exact_name: bool,
    /// Only items that premiere at or after this Unix time in seconds.
    premieres_since: Option<i64>,
    pub excluded_kinds: Vec<String>,
    /// Nothing that is missing, and folders only if their kind is asked for.
    only_files: bool,
    hides_played: bool,
    filters: Filters,
    pub scope: SearchScope,
    /// An inventory with other ones is not for this request.
    pub keys: ScopeKeys,
    pub page: Pagination,
    term: Option<Term>,
    ranked: bool,
}

/// What the client searches for.
struct Term {
    /// As written, in lower case.
    written: String,
    /// See [`clean_name`].
    clean: String,
}

impl SearchRequest {
    /// Whether choosing or ordering rows requires the viewer's history,
    /// even if the response omits UserData.
    pub fn uses_user_data(&self) -> bool {
        self.filters.user_state()
            || self.hides_played
            || self.scope.sort.is_personal()
            || matches!(self.selection, Some(Selection::NextUp { .. }))
    }

    /// `None` when the query uses an endpoint, option or order that the index
    /// does not implement. `fingerprint` turns the parameters that select
    /// items into [`ScopeKeys::items`]. It has to add the viewer and sources.
    /// They are a query themselves, for all that this one can find.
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
        let mut premieres_since = None;
        if !matches!(
            sort,
            SortPolicy::Fields(_) | SortPolicy::Random | SortPolicy::ShowsPlayed(_)
        ) {
            return None;
        }
        let mut exclusions = Vec::new();
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in query.parameters() {
            let key = key.to_ascii_lowercase();
            match key.as_str() {
                "api_key" | "apikey" | "enabletotalrecordcount" => continue,
                "searchterm" if term.is_none() && !value.trim().is_empty() => {
                    let written = value.trim().to_lowercase();
                    // Jellyfin finds everything if this leaves nothing.
                    let clean = clean_name(&written);
                    term = Some(Term { clean, written });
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
                "minpremieredate" if !directory && premieres_since.is_none() => {
                    let date = chrono::DateTime::parse_from_rfc3339(value).ok()?;
                    premieres_since = Some(date.timestamp());
                    continue;
                }
                // Only episodes that are missing are virtual.
                "excludelocationtypes"
                    if !directory && missing.is_none() && value.eq_ignore_ascii_case("virtual") =>
                {
                    missing = Some(false);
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
                // An inventory without it can list collections in place of movies.
                "collapseboxsetitems" if !directory && value.eq_ignore_ascii_case("false") => {
                    params.append_pair(&key, "false");
                    continue;
                }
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
        if !exclusions.is_empty() {
            let excluded = if directory {
                "excludepersontypes"
            } else {
                "excludeitemtypes"
            };
            params.append_pair(excluded, &exclusions.join(","));
        }
        if !directory && !recursive {
            return None;
        }
        let items = fingerprint(&params.finish());
        Some(Self {
            keys: ScopeKeys { items, ids: None },
            scope: SearchScope {
                separate_copies: false,
                has_parent: query.parent_id().is_some(),
                complete_links: exclusions.is_empty(),
                kinds,
                fields,
                image_limit,
                image_types,
                missing,
                sort,
            },
            is_home: false,
            selection: None,
            exact_name: false,
            premieres_since,
            excluded_kinds: Vec::new(),
            only_files: false,
            hides_played: false,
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
            item.remove(CREDITS);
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
                || f.eq_ignore_ascii_case(CREDITS)
        }) || !self.scope.image_types.is_empty()
            || self.scope.image_limit.is_some()
    }

    /// Jellyfin adds these rules to Latest. `hides_played` is a setting of the
    /// viewer, for clients that do not choose.
    pub fn restrict_to_latest(&mut self, hides_played: bool) {
        self.only_files = true;
        self.hides_played = hides_played && self.filters.played.is_none();
    }

    pub(crate) fn is_resume(&self) -> bool {
        self.filters.resumable && self.selection.is_none() && self.term.is_none()
    }

    /// Lists everything in its scope, so its result can itself be indexed.
    pub fn is_inventory(&self) -> bool {
        self.premieres_since.is_none()
            && self.excluded_kinds.is_empty()
            && !self.only_files
            && self.term.is_none()
            && !self.filters.active()
            && !matches!(
                self.scope.sort,
                SortPolicy::Random | SortPolicy::ShowsPlayed(_)
            )
    }

    /// Whether an inventory with these `keys` can supply items by ID.
    pub fn accepts_ids(&self, index: &Index, keys: &ScopeKeys) -> bool {
        self.keys.ids.is_some() && self.keys.ids == keys.ids && self.accepts_projection(index.scope)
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
                            | "originaltitle"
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
                            | "credits"
                    )
            })
            && (inventory.image_types.is_empty() || self.scope.image_types == inventory.image_types)
            && inventory
                .image_limit
                .is_none_or(|n| self.scope.image_limit.is_some_and(|m| m <= n))
            && (inventory.missing == self.scope.missing
                || (inventory.missing.is_none() && self.scope.missing == Some(false)))
    }

    /// Whether `index` covers this request, if it was built for `keys`. An empty
    /// page of a covering index is an answer, not a miss.
    pub fn accepts(&self, index: &Index, keys: &ScopeKeys) -> bool {
        let inventory = index.scope;
        let coverage = if let Some(selection) = &self.selection {
            selection.accepts(index, keys, self)
        } else {
            self.keys.items == keys.items
                && self.scope.separate_copies == inventory.separate_copies
                && (inventory.kinds.is_empty()
                    || !self.scope.kinds.is_empty()
                        && self.scope.kinds.iter().all(|k| inventory.kinds.contains(k)))
        };
        // An answer from elsewhere is a listing of its own.
        let elsewhere = self.scope.has_parent && asks_only_for_lists(&self.scope.kinds) && {
            let mut kinds = (0..index.rows.len()).map(|row| index.rows.title(row).kind.as_str());
            !kinds.any(|kind| {
                let mut wanted = self.scope.kinds.iter();
                wanted.any(|wanted| wanted.eq_ignore_ascii_case(kind))
            })
        };
        let holds_episodes = || {
            let mut kinds = inventory.kinds.iter();
            (inventory.kinds.is_empty() || kinds.any(|kind| kind == "episode"))
                && !index.rows.has_unlinked("episode")
        };
        coverage
            && !elsewhere
            && (!matches!(self.scope.sort, SortPolicy::ShowsPlayed(_)) || holds_episodes())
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

/// Marks within a word that people leave out when they search.
const JOINING: [char; 6] = ['-', '\'', '’', '·', '‐', '‑'];

/// Words that searches ignore if there are others.
const ARTICLES: [&str; 3] = ["the", "a", "an"];

/// A name without what searches ignore, like Jellyfin's `CleanName`: accents,
/// punctuation and articles.
fn clean_name(name: &str) -> String {
    let base = name.nfd().filter(|c| !is_combining_mark(*c));
    let base = base.flat_map(|c| match c {
        'ø' => ['o', '\0'],
        'ł' => ['l', '\0'],
        'đ' => ['d', '\0'],
        'ı' => ['i', '\0'],
        'ß' => ['s', 's'],
        'æ' => ['a', 'e'],
        'œ' => ['o', 'e'],
        c if c.is_alphanumeric() => [c, '\0'],
        _ => [' ', '\0'],
    });
    let base: String = base.filter(|c| *c != '\0').collect();
    let mut words: Vec<_> = base.split_whitespace().collect();
    if words.iter().any(|word| !ARTICLES.contains(word)) {
        words.retain(|word| !ARTICLES.contains(word));
    }
    words.join(" ")
}

/// The fields of `/Items/Counts` besides `ItemCount`, which counts everything.
const ITEM_COUNTS: [(&str, BaseItemKind); 11] = [
    ("MovieCount", BaseItemKind::Movie),
    ("SeriesCount", BaseItemKind::Series),
    ("EpisodeCount", BaseItemKind::Episode),
    ("ArtistCount", BaseItemKind::MusicArtist),
    ("ProgramCount", BaseItemKind::LiveTvProgram),
    ("TrailerCount", BaseItemKind::Trailer),
    ("SongCount", BaseItemKind::Audio),
    ("AlbumCount", BaseItemKind::MusicAlbum),
    ("MusicVideoCount", BaseItemKind::MusicVideo),
    ("BoxSetCount", BaseItemKind::BoxSet),
    ("BookCount", BaseItemKind::Book),
];

fn item_counts(counts: [usize; ITEM_COUNTS.len()], total: usize) -> serde_json::Value {
    let fields = ITEM_COUNTS.iter().map(|(field, _)| *field).zip(counts);
    let fields = fields.chain([("ItemCount", total)]);
    let fields = fields.map(|(field, count)| (field.to_owned(), count.into()));
    serde_json::Value::Object(fields.collect())
}

/// `/Items/Counts` of somebody who has nothing.
pub fn no_item_counts() -> serde_json::Value {
    item_counts([0; ITEM_COUNTS.len()], 0)
}

/// What the index knows of an item. The same for every viewer, so it is kept
/// once, with the item.
#[derive(PartialEq, Eq)]
pub(crate) struct Title {
    pub(crate) id: ItemId,
    facets: Option<Box<facets::Facets>>,
    credits: Option<Box<Credits>>,
    pub(crate) link: Option<Box<relations::Link>>,
    created: Option<i64>,
    premiere: Option<i64>,
    media_type: Option<Box<str>>,
    year: Option<i32>,
    rating: Option<Box<str>>,
    genres: Box<[String]>,
    tags: Box<[String]>,
    pub(crate) kind: BaseItemKind,
    /// The spellings that a search finds it by. The first is its name in lower
    /// case.
    names: Box<str>,
    missing: bool,
    /// How the item is stored: as nobody touched it. `None` if it has no
    /// watched state, or only the backend knows it.
    pub(crate) state: Option<State>,
}

impl Title {
    /// Does not play itself, only what is in it does.
    fn is_folder(&self) -> bool {
        use BaseItemKind::*;
        matches!(
            self.kind,
            Series | Season | BoxSet | Playlist | Folder | MusicAlbum | MusicArtist | PhotoAlbum
        )
    }

    pub(crate) fn bytes(&self) -> usize {
        let text = |text: &Option<Box<str>>| text.as_ref().map_or(0, |text| text.len());
        let labels = self.genres.iter().chain(&self.tags);
        std::mem::size_of::<Self>()
            + self.facets.as_ref().map_or(0, |facets| facets.bytes())
            + self.credits.as_ref().map_or(0, |credits| credits.bytes())
            + self.link.as_deref().map_or(0, std::mem::size_of_val)
            + text(&self.media_type)
            + text(&self.rating)
            + labels
                .map(|label| std::mem::size_of::<String>() + label.capacity())
                .sum::<usize>()
            + self.names.len()
    }
}

/// What a viewer did with an item, as far as filters ask.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) favorite: bool,
    pub(crate) played: bool,
    pub(crate) resumable: bool,
}

impl From<&UserData> for State {
    fn from(data: &UserData) -> Self {
        Self {
            favorite: data.is_favorite,
            played: data.played,
            resumable: data.is_resumable(),
        }
    }
}

impl From<&PersonalData> for State {
    fn from(data: &PersonalData) -> Self {
        Self {
            favorite: data.is_favorite,
            played: data.played,
            resumable: data.is_resumable(),
        }
    }
}

impl Title {
    pub(crate) fn new(item: &MediaItem, aliases: Option<&[String]>) -> Self {
        let mut names = String::new();
        for name in item
            .name
            .iter()
            .chain(&item.original_title)
            .chain(aliases.unwrap_or_default())
        {
            let name = name.to_lowercase();
            let clean = clean_name(&name);
            // "Spider-Man" is also found as one word.
            let joined = clean_name(&name.replace(JOINING, ""));
            for name in [name, clean, joined] {
                if !name.is_empty() && !names.split('\0').any(|n| n == name) {
                    if !names.is_empty() {
                        names.push('\0');
                    }
                    names.push_str(&name);
                }
            }
        }
        Self {
            id: ItemId::new(&item.id),
            state: item.user_data.as_ref().map(State::from),
            facets: facets::Facets::new(item, aliases.is_some()),
            credits: Credits::new(item),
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
        }
    }
}

/// What an index knows besides its rows.
pub(crate) struct Inventory {
    pub(crate) scope: SearchScope,
    /// Every item that plays has a watched state.
    knows_states: bool,
}

impl Inventory {
    pub(crate) fn new(scope: SearchScope, rows: &Rows) -> Self {
        // Without its state, an item that plays may be one to resume. A
        // narrower request may still be answerable, so let normal filtering
        // decide whether the row is relevant.
        let unknown = |title: &Title| title.state.is_none() && !title.is_folder();
        Self {
            scope,
            knows_states: !(0..rows.len()).any(|row| unknown(rows.title(row))),
        }
    }
}

/// The index over the rows of one listing, as one viewer searches it.
#[derive(Clone, Copy)]
pub struct Index<'a> {
    pub scope: &'a SearchScope,
    pub(crate) inventory: &'a Inventory,
    pub(crate) rows: &'a Rows,
    pub(crate) personal: &'a Personal,
}

impl Index<'_> {
    pub(crate) fn state(&self, row: usize) -> Option<State> {
        let personal = self.personal.get(row).map(State::from);
        personal.or(self.rows.title(row).state)
    }

    /// Unix time in milliseconds.
    fn played_at(&self, row: usize) -> Option<i64> {
        let date = self.personal.get(row)?.last_played_date.as_deref()?;
        let date = chrono::DateTime::parse_from_rfc3339(date).ok()?;
        Some(date.timestamp_millis())
    }

    /// The row that shows the item `id`.
    pub fn position(&self, id: &str) -> Option<usize> {
        self.rows.position(ItemId::new(id))
    }

    /// Count the matching rows, or collect the filter options they offer.
    pub fn summary(
        &self,
        request: &SearchRequest,
        projection: Projection,
    ) -> Option<serde_json::Value> {
        use serde_json::json;
        use std::collections::{BTreeSet, HashSet};
        let (positions, total) = self.page(request, None)?;
        if projection == Projection::Filters2 {
            return facets::options(positions.into_iter().map(|i| self.rows.title(i)));
        }
        if projection == Projection::Counts {
            let mut counts = [0; ITEM_COUNTS.len()];
            for i in positions {
                use BaseItemKind::*;
                let kind = match &self.rows.title(i).kind {
                    Program | TvProgram => &LiveTvProgram,
                    kind => kind,
                };
                let field = ITEM_COUNTS.iter().position(|(_, counted)| counted == kind);
                if let Some(field) = field {
                    counts[field] += 1;
                }
            }
            return Some(item_counts(counts, total));
        }
        let (mut genres, mut tags, mut ratings, mut years) = (
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        for i in positions {
            let title = self.rows.title(i);
            genres.extend(title.genres.iter().map(String::as_str));
            tags.extend(title.tags.iter().map(String::as_str));
            ratings.extend(title.rating.as_deref());
            years.extend(title.year);
        }
        // Filtering by one spelling finds the titles with the others.
        let mut listed = HashSet::new();
        genres.retain(|name| {
            NamedEntry::new(NamedKind::Genre, name).is_none_or(|entry| listed.insert(entry))
        });
        Some(json!({"Genres":genres,"Tags":tags,"OfficialRatings":ratings,"Years":years}))
    }

    pub(crate) fn page(
        &self,
        request: &SearchRequest,
        order: Option<&[u32]>,
    ) -> Option<(Vec<usize>, usize)> {
        self.window(request, order, request.page)
    }

    pub(crate) fn window(
        &self,
        request: &SearchRequest,
        order: Option<&[u32]>,
        page: Pagination,
    ) -> Option<(Vec<usize>, usize)> {
        if let Some(window) = self.home_window(request, page) {
            return Some(window);
        }
        let term = request.term.as_ref().map_or("", |term| &term.clean);
        if request.selection.is_none()
            && request.is_inventory()
            && request.scope.kinds == self.scope.kinds
            && request.scope.missing == self.scope.missing
        {
            let total = self.rows.len();
            let start = page.start_index.min(total);
            let end = start.saturating_add(page.limit.unwrap_or(total)).min(total);
            let positions = match order {
                Some(order) => order[start..end].iter().map(|row| *row as usize).collect(),
                None => (start..end).collect(),
            };
            return Some((positions, total));
        }
        let order = match request.selection.as_ref().and_then(Selection::parent) {
            Some(id) => {
                let children = self.rows.children(self.position(id)?);
                if children.is_empty() {
                    return None;
                }
                Some(children)
            }
            None => order,
        };
        let mut buckets = [Vec::new(), Vec::new(), Vec::new()];
        for i in 0..order.map_or(self.rows.len(), |rows| rows.len()) {
            let position = order.map_or(i, |order| order[i] as usize);
            let title = self.rows.title(position);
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
            if request.only_files
                && (title.missing || request.scope.kinds.is_empty() && title.is_folder())
            {
                continue;
            }
            // Jellyfin always lists the newest albums, whoever heard them.
            if request.hides_played
                && title.kind != BaseItemKind::Audio
                && self.state(position)?.played
            {
                continue;
            }
            if let Some(start) = request.premieres_since {
                if title.premiere.is_none_or(|date| date < start) {
                    continue;
                }
            }
            if !request.filters.matches(self, position)? {
                continue;
            }
            if request.exact_name
                && title.names.split('\0').next() != request.term.as_ref().map(|t| &*t.written)
            {
                continue;
            }
            if term.is_empty() || request.exact_name {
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
    use crate::{ItemList, ItemStore, ResponseShape, StoredListing};
    use std::sync::Arc;

    const KEYS: ScopeKeys = ScopeKeys {
        items: [1; 32],
        ids: None,
    };

    fn request(query: &str, viewer: u8) -> SearchRequest {
        let url = format!("http://proxy/Items?Recursive=true&SortBy=SortName&{query}");
        let query = CatalogQuery::from_url(&url.parse().unwrap());
        let sort = SortPolicy::from_query(&query);
        SearchRequest::new(&query, "viewer", sort, |_| [viewer; 32]).unwrap()
    }

    fn listing(query: &str) -> StoredListing {
        let scope = request(query, 1).scope;
        let mut listing = ItemList::new(Arc::<ItemStore>::default());
        let mut rows = Vec::new();
        for (id, name, kind) in [("a", "Alpha", "Movie"), ("b", "Beta", "Series")] {
            let item = serde_json::json!({"Id": id, "Name": name, "Type": kind});
            let typed = serde_json::from_value(item.clone()).unwrap();
            rows.push((rows.len(), scope.sort.indexed_key(&typed, None)));
            listing.extend_values(std::iter::once(item)).unwrap();
        }
        listing.finish(rows, 2, ResponseShape::Counted, Some(scope))
    }

    #[test]
    fn a_search_ignores_accents_and_punctuation() {
        let item = |name: &str| serde_json::json!({"Id": "a", "Name": name, "Type": "Movie"});
        for (name, terms, others) in [
            (
                "Amélie",
                &["amelie", "AMÉLIE", "ämelie"][..],
                &["amalie"][..],
            ),
            (
                "Spider-Man: Homecoming",
                &[
                    "spider man",
                    "spiderman",
                    "spider-man",
                    "spider-man: home",
                    "man home",
                ],
                &["man spider"],
            ),
            (
                "Schindler's List",
                &["schindlers", "schindler's", "schindler s"],
                &[],
            ),
            ("WALL·E", &["wall-e", "walle", "wall e"], &["valle"]),
            ("L.A. Confidential", &["l.a. conf", "l a conf"], &[]),
            (
                "The Lord of the Rings",
                &["lord of rings", "the lord of", "the", "the l"],
                &["lord rings"],
            ),
            ("The A", &["the", "a"], &["an"]),
            ("???", &["???", "?", "%26"], &["a"]),
        ] {
            let title = Title::new(&serde_json::from_value(item(name)).unwrap(), None);
            let finds = |term: &&str| {
                let request = request(&format!("SearchTerm={}", term.replace(' ', "+")), 1);
                let term = request.term.unwrap().clean;
                title.names.split('\0').any(|name| name.contains(&term))
            };
            assert!(terms.iter().all(finds), "{name}: {terms:?}");
            assert!(!others.iter().any(finds), "{name}: {others:?}");
            // Reads by name still need the very same one.
            assert_eq!(title.names.split('\0').next(), Some(&*name.to_lowercase()));
        }
    }

    #[test]
    fn an_index_answers_only_the_viewer_and_sources_it_was_built_for() {
        let listing = listing("");
        let index = listing.index().unwrap();
        let mut keys = KEYS;
        let search = request("SearchTerm=beta", 1);
        assert!(search.accepts(&index, &keys));
        assert_eq!(listing.search_positions(&search), Some((vec![1], 1)));
        assert!(!request("SearchTerm=beta", 2).accepts(&index, &keys));

        // Reading by ID needs the same viewer and sources as well.
        let mut by_id = request("", 1);
        assert!(!by_id.accepts_ids(&index, &keys));
        keys.ids = Some([1; 32]);
        by_id.keys.ids = Some([2; 32]);
        assert!(!by_id.accepts_ids(&index, &keys));
        by_id.keys.ids = Some([1; 32]);
        assert!(by_id.accepts_ids(&index, &keys));
    }

    #[test]
    fn an_index_answers_only_the_kinds_and_fields_it_holds() {
        let movies = listing("IncludeItemTypes=Movie");
        let movies = &movies.index().unwrap();
        assert!(request("IncludeItemTypes=movie", 1).accepts(movies, &KEYS));
        assert!(!request("IncludeItemTypes=Movie,Series", 1).accepts(movies, &KEYS));
        assert!(!request("", 1).accepts(movies, &KEYS));
        assert!(!request("IncludeItemTypes=Movie&Fields=Overview", 1).accepts(movies, &KEYS));
        assert!(!request("IncludeItemTypes=Movie&Genres=Drama", 1).accepts(movies, &KEYS));
        // The favorites of the web client leave out missing episodes like this.
        let present = request("IncludeItemTypes=Movie&ExcludeLocationTypes=Virtual", 1);
        assert_eq!(present.scope.missing, Some(false));
        assert!(present.accepts(movies, &KEYS));
    }

    #[test]
    fn an_index_adds_no_large_fields_and_drops_none_that_merging_needs() {
        let rich = listing("Fields=Overview,Path,ProviderIds,SortName");
        let index = rich.index().unwrap();
        let search = request("Fields=Path", 1);
        assert!(search.accepts(&index, &KEYS));
        let mut item = serde_json::json!({
            "Id": "a", "Overview": "Plot", "Path": "/a", "ProviderIds": {"Tmdb": "1"}, "SortName": "alpha"
        });
        let mut expected = item.clone();
        expected.as_object_mut().unwrap().remove("Overview");
        search.project_item(&mut item, index.scope);
        assert_eq!(item, expected);
    }
}
