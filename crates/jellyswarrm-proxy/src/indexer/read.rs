//! Answer a listing from the copies instead of asking its backend.
use std::{
    collections::{HashMap, HashSet},
    fmt,
    ops::Range,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use jellyswarrm_catalog::{CatalogEndpoint, CatalogQuery};
use jellyswarrm_media::{MediaItem, UserData};

use super::{
    account::{Account, Watched},
    blocking,
    copy::{Kind, SourceCopy, FIELDS},
    plan::{CopyKey, Source, DIRECTORIES},
    scan::PAGE_SIZE,
    shape, Backend, CopyState, Followed, Indexer,
};
use crate::{
    auth::service::AuthorizationSession,
    error::ApplicationError,
    media::storage::{Access, Indexed},
    servers::Server,
    services::Services,
};

/// How long a read waits for a copy that is on its way. After that it asks
/// the backend itself, rather than make a client wait for a whole library.
const PATIENCE: Duration = Duration::from_secs(30);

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

/// A listing that the copies hold completely, for one account.
pub(crate) struct Found {
    account: Followed,
    copies: Vec<Arc<SourceCopy>>,
    question: Arc<Question>,
    indexed: Indexed,
    /// What the copies for everybody with the same access held. A later change
    /// has a higher number.
    pub(crate) version: u64,
    /// Digest of what only this account gets.
    own: Option<u64>,
}

/// The items of a [`Found`] listing.
pub(crate) struct Answer {
    parts: Vec<Part>,
    question: Arc<Question>,
}

struct Part {
    copy: Arc<SourceCopy>,
    /// Positions in the copy, in its order.
    rows: Vec<u32>,
    /// What the reader did with them. Empty if it reads for everybody.
    touched: HashMap<u32, Arc<UserData>>,
}

/// A range of [`Answer::items`], small enough to decode at once.
pub(crate) struct Page {
    part: usize,
    rows: Range<usize>,
}

impl Found {
    pub(crate) fn account(&self) -> &Followed {
        &self.account
    }

    pub(crate) fn indexed(&self) -> Indexed {
        self.indexed
    }

    /// The same for everybody who gets this from the same copies.
    pub(crate) fn identity(&self) -> impl fmt::Debug + '_ {
        (self.indexed.access.audience, self.own, &*self.question)
    }

    /// The items as somebody gets them who never touched any.
    pub(crate) async fn for_everybody(&self) -> Result<Answer, ApplicationError> {
        let (question, copies) = (Arc::clone(&self.question), self.copies.clone());
        blocking(move || question.select(copies)).await
    }

    /// The items as the account gets them.
    pub(crate) async fn for_account(&self, state: &Services) -> Result<Answer, ApplicationError> {
        let watched = self.account.watched(state).await?;
        let mut answer = self.for_everybody().await?;
        for part in &mut answer.parts {
            part.touched = part.copy.touched(&watched);
        }
        Ok(answer)
    }
}

impl Answer {
    pub(crate) fn len(&self) -> usize {
        self.parts.iter().map(|part| part.rows.len()).sum()
    }

    pub(crate) fn pages(&self) -> Vec<Page> {
        let parts = self.parts.iter().enumerate();
        let pages = parts.flat_map(|(part, Part { rows, .. })| {
            let starts = (0..rows.len()).step_by(PAGE_SIZE);
            starts.map(move |start| Page {
                part,
                rows: start..rows.len().min(start + PAGE_SIZE),
            })
        });
        pages.collect()
    }

    /// In no particular order. An item without `UserData` that usually has one
    /// is one whose watched state only the backend knows.
    pub(crate) fn items(&self, page: &Page) -> Result<Vec<MediaItem>, ApplicationError> {
        let part = &self.parts[page.part];
        let rows = &part.rows[page.rows.clone()];
        let mut items = part.copy.read(rows)?;
        for (item, row) in items.iter_mut().zip(rows) {
            if let (Some(data), Some(own)) = (&mut item.user_data, part.touched.get(row)) {
                data.put_personal(own);
            }
            self.question.fields.apply(item);
        }
        Ok(items)
    }

    /// What an account with this watched state did with the items. Each comes
    /// with its number in the order of [`Self::pages`].
    pub(crate) fn touched(&self, watched: &Watched) -> Vec<(usize, Arc<UserData>)> {
        let mut touched = Vec::new();
        if self.question.fields.without_user_data {
            return touched;
        }
        let mut start = 0;
        for Part { copy, rows, .. } in &self.parts {
            let part = copy.touched(watched).into_iter();
            touched.extend(part.filter_map(|(position, data)| {
                let row = rows.binary_search(&position).ok()?;
                Some((start + row, data))
            }));
            start += rows.len();
        }
        touched
    }

    /// The ID that clients know item `number` by.
    pub(crate) fn public_id(&self, mut number: usize) -> Result<String, ApplicationError> {
        for Part { copy, rows, .. } in &self.parts {
            match rows.get(number) {
                Some(position) => return copy.public_id(*position),
                None => number -= rows.len(),
            }
        }
        unreachable!("the answer has fewer items")
    }
}

impl Indexer {
    /// The listing `url` from `server` for `session`, if the copies hold all of
    /// it. `library` is the backend's ID of the parent.
    pub(crate) async fn find(
        &self,
        state: &Services,
        server: &Server,
        session: &AuthorizationSession,
        url: &url::Url,
        library: Option<&str>,
    ) -> Option<Found> {
        let backend = self.backend(server)?;
        let question = Question::parse(url, library)?;
        if backend.shape != shape(state, server).await {
            return None;
        }
        let account = backend.account(session);
        let copies = tokio::time::timeout(PATIENCE, backend.find(&account, &question));
        let since = account.access_since();
        let (keys, audience) = copies.await.ok()??;
        let (own, shared): (Vec<_>, Vec<_>) =
            keys.iter().partition(|(key, _)| key.source == Source::Own);
        let own = own.first().map(|(_, copy)| copy.digest());
        let version = shared.iter().map(|(_, copy)| copy.version).max()?;
        let copies: Vec<_> = keys.into_iter().map(|(_, copy)| copy).collect();
        // Jellyfin announces everything that changed so far together, so the last
        // answer tells about all copies.
        let as_of = copies.iter().map(|copy| copy.as_of()).max()?;
        let access = Access { audience, since };
        (!question.is_elsewhere(&copies)).then_some(Found {
            account: Followed { backend, account },
            copies,
            question: Arc::new(question),
            indexed: Indexed { as_of, access },
            version,
            own,
        })
    }
}

impl Backend {
    /// The copies that answer `question`, once they are up to date, and the
    /// digest that everybody shares who gets the same answer.
    async fn find(
        &self,
        account: &Account,
        question: &Question,
    ) -> Option<(Vec<(CopyKey, Arc<SourceCopy>)>, u64)> {
        let mut progress = self.progress.subscribe();
        loop {
            progress.borrow_and_update();
            if self.retired.load(Ordering::Acquire) {
                return None;
            }
            if account.is_planned() && !self.is_behind(account) {
                let (keys, audience) = question.scope.copies(account)?;
                let copies = keys.into_iter().map(|key| {
                    let copy = self.lookup(&key)?;
                    Ok((key, copy))
                });
                match copies.collect::<Result<Vec<_>, Missing>>() {
                    Ok(copies) => {
                        let write = account.last_write();
                        if copies.iter().any(|(_, copy)| copy.lacks(write)) {
                            return None;
                        }
                        let mut grouped = copies.iter().map(|(_, copy)| copy.groups_collections);
                        let differs = question.may_group && grouped.any(|grouped| grouped);
                        return (!differs).then_some((copies, audience));
                    }
                    Err(Missing::Unavailable) => return None,
                    Err(Missing::Reading) => {}
                }
            }
            progress.changed().await.ok()?;
        }
    }

    fn lookup(&self, key: &CopyKey) -> Result<Arc<SourceCopy>, Missing> {
        let copies = self.copies();
        match copies.get(key) {
            Some(CopyState::Ready(copy)) => Ok(Arc::clone(copy)),
            Some(CopyState::Reading) => Err(Missing::Reading),
            Some(CopyState::Failed | CopyState::TooLarge) | None => Err(Missing::Unavailable),
        }
    }
}

enum Missing {
    Reading,
    Unavailable,
}

/// A listing request, if it only asks for what copies hold.
#[derive(Debug)]
struct Question {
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

impl Scope {
    fn copies(&self, account: &Account) -> Option<(Vec<CopyKey>, u64)> {
        let view = account.view()?;
        let key = match self {
            Self::Everything => {
                let copies = view.libraries.iter().chain([&view.own]).cloned();
                return view.complete.then(|| (copies.collect(), view.access));
            }
            Self::Library(id) => view.library(id)?.clone(),
            Self::Directory(name) => view.directory(name),
        };
        let audience = key.audience;
        Some((vec![key], audience))
    }
}

/// What a request wants of each item. Copies hold more.
#[derive(Debug, Default)]
struct Fields {
    path: bool,
    overview: bool,
    provider_ids: bool,
    sort_name: bool,
    without_user_data: bool,
    image_types: Vec<String>,
    image_limit: Option<usize>,
}

impl Question {
    fn parse(url: &url::Url, library: Option<&str>) -> Option<Self> {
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
                        FIELDS.split(',').any(held).then_some(())?;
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
        let answerable = recursive && people.is_none() && question.kinds.iter().all(listed);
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

    /// Asked only for collections or playlists, Jellyfin lists all of them,
    /// whatever library was named.
    fn is_elsewhere(&self, copies: &[Arc<SourceCopy>]) -> bool {
        let linked = |kind: &String| {
            let mut kinds = ["BoxSet", "Playlist"].iter();
            kinds.any(|linked| kind.eq_ignore_ascii_case(linked))
        };
        let listed = |copy: &Arc<SourceCopy>| !copy.select(|kind| self.accepts(kind)).is_empty();
        matches!(self.scope, Scope::Library(_))
            && !self.kinds.is_empty()
            && self.kinds.iter().all(linked)
            && !copies.iter().any(listed)
    }

    fn select(self: Arc<Self>, copies: Vec<Arc<SourceCopy>>) -> Answer {
        // One file can be in several libraries. Jellyfin lists it once.
        let mut seen = HashSet::new();
        let several = copies.len() > 1;
        let parts = copies.into_iter().map(|copy| {
            let mut rows = copy.select(|kind| self.accepts(kind));
            if several {
                rows.retain(|row| seen.insert(copy.id(*row)));
            }
            Part {
                copy,
                rows,
                touched: HashMap::new(),
            }
        });
        Answer {
            parts: parts.collect(),
            question: self,
        }
    }
}

impl Fields {
    fn apply(&self, item: &mut MediaItem) {
        if !self.path {
            item.path = None;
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
