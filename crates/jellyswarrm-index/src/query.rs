//! Decide which requests the available library copies can answer, and select
//! only the items and fields the client asked for.
use jellyswarrm_catalog::{
    asks_only_for_lists, CatalogEndpoint, CatalogError, CatalogQuery, CREDITS,
};
use jellyswarrm_media::{ItemId, MediaItem, PersonalData};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use crate::{
    access::{CopyKey, View, DIRECTORIES},
    copy::Kind,
    show::Contents,
    LibraryCopy, WatchedItems, DIRECTORY_FIELDS, FIELDS,
};

/// Item types a library lists. Asked for others, such as people, Jellyfin
/// looks elsewhere.
const LISTED_KINDS: &[&str] = &[
    "Audio",
    "AudioBook",
    "Book",
    "BoxSet",
    "Episode",
    "Folder",
    "Movie",
    "MusicAlbum",
    "MusicVideo",
    "Photo",
    "PhotoAlbum",
    "Playlist",
    "Season",
    "Series",
    "Trailer",
    "TvChannel",
    "Video",
];

/// Those of [`LISTED_KINDS`] that are no folders, or whose contents a copy counts.
const COUNTED_KINDS: &[&str] = &[
    "Audio",
    "AudioBook",
    "Book",
    "Episode",
    "Movie",
    "MusicVideo",
    "Photo",
    "Season",
    "Series",
    "Trailer",
    "Video",
];

/// A query with all of its copies available. Selecting rows can wait until
/// the caller knows a shared listing needs to be built.
pub struct Resolved {
    question: Arc<Question>,
    copies: Vec<Arc<LibraryCopy>>,
    audience: u64,
    /// What a listing of everything covers: the libraries, and the private
    /// items. Two accounts may share it if these match too.
    everything: Option<(u64, u64)>,
}

impl Resolved {
    pub fn audience(&self) -> u64 {
        self.audience
    }

    /// The same for everybody who gets this listing from the same copies.
    pub fn identity(&self) -> impl std::fmt::Debug + '_ {
        let Question {
            scope,
            kinds,
            excluded,
            media,
            // Copies that make a difference here are not resolved.
            may_group: _,
            fields,
        } = &*self.question;
        let listed = (scope, kinds, excluded, media, fields);
        (self.audience, self.everything, listed)
    }

    pub fn select(&self) -> Answer {
        // One file can be in several libraries. Jellyfin lists it once.
        let mut seen = HashSet::new();
        let several = self
            .copies
            .iter()
            .filter(|copy| !copy.is_empty())
            .nth(1)
            .is_some();
        let parts = self.copies.iter().map(|copy| {
            let mut rows = copy.select(|kind| self.question.accepts(kind));
            if several {
                rows.retain(|row| seen.insert(copy.id(*row as usize)));
            }
            Part {
                copy: Arc::clone(copy),
                rows,
                touched: HashMap::new(),
            }
        });
        Answer {
            parts: parts.collect(),
            question: Arc::clone(&self.question),
        }
    }
}

/// The selected rows of a listing.
pub struct Answer {
    parts: Vec<Part>,
    question: Arc<Question>,
}

struct Part {
    copy: Arc<LibraryCopy>,
    /// Positions in the copy, in its order.
    rows: Vec<u32>,
    /// What the reader did with them. Empty if it reads for everybody.
    touched: HashMap<u32, Arc<PersonalData>>,
}

/// A range of [`Answer::items`], small enough to decode at once.
pub struct Page {
    part: usize,
    rows: Range<usize>,
}

impl Answer {
    pub(super) fn len(&self) -> usize {
        self.parts.iter().map(|part| part.rows.len()).sum()
    }

    /// An empty answer or one without personal fields needs no account load.
    pub fn needs_user_data(&self) -> bool {
        !self.question.fields.without_user_data
            && self.parts.iter().any(|part| !part.rows.is_empty())
    }

    /// Apply one account's progress to this answer for a direct read.
    pub fn with_watched(mut self, watched: &WatchedItems) -> Self {
        for part in &mut self.parts {
            if !self.question.fields.without_user_data && !part.rows.is_empty() {
                part.touched = part.copy.touched(watched, true);
            }
        }
        self
    }

    pub fn pages(&self, page_size: usize) -> Vec<Page> {
        let parts = self.parts.iter().enumerate();
        let pages = parts.flat_map(|(part, Part { rows, .. })| {
            let starts = (0..rows.len()).step_by(page_size);
            starts.map(move |start| Page {
                part,
                rows: start..rows.len().min(start + page_size),
            })
        });
        pages.collect()
    }

    /// In no particular order. An item without `UserData` that usually has one
    /// is one whose watched state only the backend knows.
    pub fn items(&self, page: &Page) -> Result<Vec<MediaItem>, CatalogError> {
        let part = &self.parts[page.part];
        let rows = &part.rows[page.rows.clone()];
        let mut items = part.copy.read(rows)?;
        let fields = &self.question.fields;
        for (item, row) in items.iter_mut().zip(rows) {
            if let Some((children, episodes)) = part.copy.sizes(*row) {
                if fields.child_count {
                    item.child_count = children.try_into().ok();
                }
                if fields.recursive_item_count {
                    let name = "RecursiveItemCount".to_owned();
                    item.extra.insert(name, episodes.into());
                }
            }
            if let (Some(data), Some(own)) = (&mut item.user_data, part.touched.get(row)) {
                data.put_personal(own);
            }
            fields.apply(item);
        }
        Ok(items)
    }

    /// What an account with this watched state did with the items. Each comes
    /// with its number in the order of [`Self::pages`].
    pub(super) fn touched<'a>(
        &'a self,
        watched: &'a WatchedItems,
        complete: bool,
    ) -> impl Iterator<Item = (usize, Arc<PersonalData>)> + 'a {
        let mut start = 0;
        self.parts
            .iter()
            .filter(|part| !part.rows.is_empty() && !self.question.fields.without_user_data)
            .flat_map(move |Part { copy, rows, .. }| {
                let offset = start;
                start += rows.len();
                copy.touched(watched, complete)
                    .into_iter()
                    .filter_map(move |(position, data)| {
                        let row = rows.binary_search(&position).ok()?;
                        Some((offset + row, data))
                    })
            })
    }

    /// The watched episodes of listed shows and seasons, see
    /// [`LibraryCopy::played_in`], with the numbers of these.
    pub(super) fn played_in<'a>(
        &'a self,
        watched: &'a WatchedItems,
    ) -> impl Iterator<Item = (usize, u64, &'a Arc<PersonalData>)> + 'a {
        let mut start = 0;
        self.parts.iter().flat_map(move |Part { copy, rows, .. }| {
            let offset = start;
            start += rows.len();
            copy.played_in(watched)
                .filter_map(move |(position, place, data)| {
                    let row = rows.binary_search(&position).ok()?;
                    Some((offset + row, place, data))
                })
        })
    }

    /// What is in the listed shows and seasons, by their number.
    pub fn contents(&self) -> HashMap<usize, Contents> {
        let mut start = 0;
        let mut contents = HashMap::new();
        for Part {
            copy,
            rows,
            touched,
        } in &self.parts
        {
            let shows = (start..).zip(rows);
            let shows = shows.filter(|(_, row)| copy.sizes(**row).is_some());
            let shows = shows.map(|(number, row)| (copy.id(*row as usize), number));
            contents.extend(copy.contents(shows, |row, _| touched.get(&row).cloned()));
            start += rows.len();
        }
        contents
    }

    /// The number of episodes in the listed show or season.
    pub(super) fn episodes_in(&self, number: usize) -> u32 {
        let sizes = self.locate(number).and_then(|(copy, row)| copy.sizes(row));
        sizes.map_or(0, |(_, episodes)| episodes)
    }

    fn locate(&self, mut number: usize) -> Option<(&LibraryCopy, u32)> {
        for Part { copy, rows, .. } in &self.parts {
            match rows.get(number) {
                Some(position) => return Some((copy, *position)),
                None => number -= rows.len(),
            }
        }
        None
    }

    pub(super) fn page_id(&self, number: usize) -> Option<ItemId> {
        let (copy, position) = self.locate(number)?;
        copy.page_id(position)
    }

    /// The ID that clients know item `number` by.
    pub(super) fn public_id(&self, number: usize) -> Result<String, CatalogError> {
        let (copy, position) = self.locate(number).expect("item belongs to this answer");
        copy.public_id(position)
    }
}

/// A listing request, if it only asks for what copies hold.
#[derive(Debug)]
pub struct Question {
    scope: Scope,
    kinds: Vec<String>,
    excluded: Vec<String>,
    media: Vec<String>,
    /// The backend may list collections in place of the movies in them.
    may_group: bool,
    fields: Fields,
}

#[derive(Debug)]
enum Scope {
    /// All of the account's libraries, playlists and channels.
    Everything,
    Library(String),
    Directory(&'static str),
}

/// Whether the caller can wait for a copy or must use a fallback.
#[derive(Debug)]
pub enum Missing {
    Reading,
    Unavailable,
}

/// What a request wants of each item. Copies hold more.
#[derive(Debug, Default)]
struct Fields {
    path: bool,
    overview: bool,
    provider_ids: bool,
    sort_name: bool,
    /// Known for shows and seasons only.
    child_count: bool,
    recursive_item_count: bool,
    /// Only listings that the proxy builds for itself have them.
    credits: bool,
    without_user_data: bool,
    image_types: Vec<String>,
    image_limit: Option<usize>,
}

impl Question {
    pub fn parse(url: &url::Url, library: Option<&str>) -> Option<Self> {
        let query = CatalogQuery::from_url(url);
        let mut scope = match library {
            Some(id) => Scope::Library(id.to_owned()),
            None => Scope::Everything,
        };
        let mut people = None;
        if query.is_search_directory() {
            let path = url.path().trim_end_matches('/').to_ascii_lowercase();
            let mut names = DIRECTORIES.iter().filter(|(name, _)| {
                path.strip_suffix(&name.to_ascii_lowercase())
                    .is_some_and(|rest| rest.ends_with('/'))
            });
            let (name, parameter) = names.next()?;
            scope = Scope::Directory(name);
            people = *parameter;
        } else if query.endpoint() != CatalogEndpoint::Items {
            return None;
        }
        let directory = matches!(scope, Scope::Directory(_));
        let mut question = Self {
            scope,
            kinds: Vec::new(),
            excluded: Vec::new(),
            media: Vec::new(),
            may_group: !directory,
            fields: Fields::default(),
        };
        let held_fields = if directory { DIRECTORY_FIELDS } else { FIELDS };
        let mut recursive = directory;
        for (key, value) in query.parameters() {
            let values = || value.split(',').map(|value| value.trim().to_owned());
            let is = |expected: &str| value.eq_ignore_ascii_case(expected);
            match key.to_ascii_lowercase().as_str() {
                "userid"
                | "api_key"
                | "apikey"
                | "sortby"
                | "sortorder"
                | "enabletotalrecordcount" => {}
                "parentid" if library.is_some() && !directory => {}
                "recursive" if is("true") => recursive = true,
                "includeitemtypes" if !directory => question.kinds.extend(values()),
                "excludeitemtypes" if !directory => question.excluded.extend(values()),
                "mediatypes" if !directory => question.media.extend(values()),
                "collapseboxsetitems" if is("false") => question.may_group = false,
                "excludepersontypes" if people.is_some_and(|(_, types)| is(types)) => {
                    people = None;
                }
                "fields" => {
                    for field in values().filter(|field| !field.is_empty()) {
                        let held = |held: &str| held.eq_ignore_ascii_case(&field);
                        if held("ChildCount") {
                            question.fields.child_count = true;
                            continue;
                        }
                        if held("RecursiveItemCount") {
                            question.fields.recursive_item_count = true;
                            continue;
                        }
                        if held(CREDITS) {
                            question.fields.credits = true;
                            continue;
                        }
                        held_fields.split(',').any(held).then_some(())?;
                        question.fields.path |= held("Path");
                        question.fields.overview |= held("Overview");
                        question.fields.provider_ids |= held("ProviderIds");
                        question.fields.sort_name |= held("SortName");
                    }
                }
                "imagetypelimit" => question.fields.image_limit = Some(value.parse().ok()?),
                "enableimagetypes" => question.fields.image_types.extend(values()),
                "enableimages" if is("true") => {}
                "enableuserdata" => question.fields.without_user_data = is("false"),
                _ => return None,
            }
        }
        let listed = |kind: &String| {
            let mut listed = LISTED_KINDS.iter();
            listed.any(|listed| kind.eq_ignore_ascii_case(listed))
        };
        // Other kinds of folders can hold what a copy does not list.
        let counted = |kind: &String| {
            let mut counted = COUNTED_KINDS.iter();
            counted.any(|counted| kind.eq_ignore_ascii_case(counted))
        };
        let Fields {
            child_count,
            recursive_item_count,
            without_user_data,
            ..
        } = question.fields;
        let counts = !(child_count || recursive_item_count)
            || !question.kinds.is_empty() && question.kinds.iter().all(counted);
        let answerable = recursive
            && people.is_none()
            && question.kinds.iter().all(listed)
            && counts
            // Jellyfin leaves the count out then.
            && !(recursive_item_count && without_user_data);
        // Collections only take the place of titles.
        let titles = ["Movie", "Series"].map(|name| Kind {
            name: name.into(),
            media: (name == "Movie").then(|| "Video".into()),
        });
        question.may_group &= titles.iter().any(|title| question.accepts(title));
        answerable.then_some(question)
    }

    fn accepts(&self, kind: &Kind) -> bool {
        let lists = |values: &[String], value: &str| {
            values
                .iter()
                .any(|listed| listed.eq_ignore_ascii_case(value))
        };
        let media = kind.media.as_deref().unwrap_or("Unknown");
        (self.kinds.is_empty() || lists(&self.kinds, &kind.name))
            && !lists(&self.excluded, &kind.name)
            && (self.media.is_empty() || lists(&self.media, media))
    }

    /// Look up only the copies authorized by this view. A partial set cannot
    /// answer a request, even if some of the libraries are empty.
    pub fn resolve(
        self: &Arc<Self>,
        view: &View,
        mut lookup: impl FnMut(&CopyKey) -> Result<Arc<LibraryCopy>, Missing>,
    ) -> Result<Resolved, Missing> {
        let (copies, audience, everything) = match &self.scope {
            Scope::Everything => {
                let keys = view.all().ok_or(Missing::Unavailable)?;
                let mut own = None;
                let copies = keys
                    .map(|key| {
                        let copy = lookup(key)?;
                        if key == view.own() {
                            own = Some((view.contents(), copy.digest()));
                        }
                        Ok(copy)
                    })
                    .collect::<Result<Vec<_>, Missing>>()?;
                (copies, view.access(), own)
            }
            Scope::Library(id) => {
                let key = view.library(id).ok_or(Missing::Unavailable)?;
                (vec![lookup(key)?], key.audience, None)
            }
            Scope::Directory(name) => {
                let key = view.directory(name);
                (vec![lookup(&key)?], key.audience, None)
            }
        };
        if (self.may_group && copies.iter().any(|copy| copy.groups_collections))
            || self.is_elsewhere(&copies)
        {
            return Err(Missing::Unavailable);
        }
        Ok(Resolved {
            question: Arc::clone(self),
            copies,
            audience,
            everything,
        })
    }

    /// See [`asks_only_for_lists`].
    fn is_elsewhere(&self, copies: &[Arc<LibraryCopy>]) -> bool {
        let listed = |copy: &Arc<LibraryCopy>| !copy.select(|kind| self.accepts(kind)).is_empty();
        matches!(self.scope, Scope::Library(_))
            && asks_only_for_lists(&self.kinds)
            && !copies.iter().any(listed)
    }
}

impl Fields {
    fn apply(&self, item: &mut MediaItem) {
        if !self.path {
            item.path = None;
        }
        if !self.credits {
            item.extra.remove(CREDITS);
        }
        if !self.overview {
            item.extra.remove("Overview");
        }
        if !self.provider_ids {
            item.provider_ids = None;
        }
        if !self.sort_name {
            item.sort_name = None;
        }
        if self.without_user_data {
            item.user_data = None;
        }
        let limit = self.image_limit.unwrap_or(usize::MAX);
        let wants = |kind: &str| {
            let types = &self.image_types;
            limit > 0 && (types.is_empty() || types.iter().any(|t| t.eq_ignore_ascii_case(kind)))
        };
        if let Some(tags) = &mut item.image_tags {
            tags.retain(|kind, _| wants(kind));
        }
        if let Some(hashes) = &mut item.image_blur_hashes {
            hashes.retain(|kind, _| wants(kind));
        }
        let backdrops = if wants("Backdrop") { limit } else { 0 };
        let backdrop_tags = [
            &mut item.backdrop_image_tags,
            &mut item.parent_backdrop_image_tags,
        ];
        for tags in backdrop_tags.into_iter().flatten() {
            tags.truncate(backdrops);
        }
    }
}
