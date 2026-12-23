//! Answer a listing from the copies instead of asking its backend.
use std::{
    collections::HashSet,
    ops::Range,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use jellyswarrm_catalog::{CatalogEndpoint, CatalogQuery};
use jellyswarrm_media::MediaItem;

use super::{
    account::{Account, Watched},
    blocking,
    copy::{Kind, Progress, SourceCopy, FIELDS},
    plan::{CopyKey, DIRECTORIES},
    scan::PAGE_SIZE,
    shape, Backend, CopyState, Indexer,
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

/// A listing the copies hold completely.
pub(crate) struct Answer {
    parts: Vec<Part>,
    indexed: Indexed,
    watched: Arc<Watched>,
    fields: Fields,
}

struct Part {
    copy: Arc<SourceCopy>,
    rows: Vec<u32>,
    progress: Progress,
}

/// A range of [`Answer::items`], small enough to decode at once.
pub(crate) struct Page {
    part: usize,
    rows: Range<usize>,
}

impl Answer {
    pub(crate) fn indexed(&self) -> Indexed {
        self.indexed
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
        let Part {
            copy,
            rows,
            progress,
        } = &self.parts[page.part];
        let mut items = copy.read(&rows[page.rows.clone()], &self.watched, progress)?;
        for item in &mut items {
            self.fields.apply(item);
        }
        Ok(items)
    }
}

impl Indexer {
    /// What `session` gets for the listing `url` from `server`, if the copies
    /// hold all of it. `library` is the backend's ID of the parent.
    pub(crate) async fn read(
        &self,
        state: &Services,
        server: &Server,
        session: &AuthorizationSession,
        url: &url::Url,
        library: Option<&str>,
    ) -> Option<Answer> {
        let backend = self.backend(server)?;
        let question = Question::parse(url, library)?;
        if backend.shape != shape(state, server).await {
            return None;
        }
        let account = backend.account(session);
        let copies = tokio::time::timeout(PATIENCE, backend.find(&account, &question));
        let access_since = account.access_since();
        let (copies, audience) = copies.await.ok()??;
        let fresh_for = self.settings.fresh_for;
        let watched = account.watched(state, &backend.server, fresh_for).await;
        let watched = watched
            .inspect_err(|error| {
                tracing::debug!("Could not load watched state: {error}");
                account.note_failure(error);
            })
            .ok()?;
        let access = Access {
            audience,
            since: access_since,
        };
        let answer = blocking(move || question.select(copies, access, watched)).await;
        answer.ok()?
    }
}

impl Backend {
    /// The copies that answer `question`, once they are up to date, and the
    /// digest that everybody shares who gets the same answer.
    async fn find(
        &self,
        account: &Account,
        question: &Question,
    ) -> Option<(Vec<Arc<SourceCopy>>, u64)> {
        let mut progress = self.progress.subscribe();
        loop {
            progress.borrow_and_update();
            if self.retired.load(Ordering::Acquire) {
                return None;
            }
            if account.is_planned() && !self.is_behind(account) {
                let (keys, audience) = question.scope.copies(account)?;
                let copies: Result<Vec<_>, Missing> =
                    keys.iter().map(|key| self.lookup(key)).collect();
                match copies {
                    Ok(copies) => {
                        let write = account.last_write();
                        if copies.iter().any(|copy| copy.lacks(write)) {
                            return None;
                        }
                        let grouped = |copy: &Arc<SourceCopy>| copy.groups_collections;
                        let differs = question.may_group && copies.iter().any(grouped);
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
struct Question {
    scope: Scope,
    kinds: Vec<String>,
    excluded: Vec<String>,
    media: Vec<String>,
    /// The backend may list collections in place of the movies in them.
    may_group: bool,
    fields: Fields,
}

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
            // An account's own items are never copies of a title.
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
#[derive(Default)]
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

    fn select(
        self,
        copies: Vec<Arc<SourceCopy>>,
        access: Access,
        watched: Arc<Watched>,
    ) -> Option<Answer> {
        // Jellyfin announces everything that changed so far together, so the last
        // answer tells about all copies.
        let as_of = copies.iter().map(|copy| copy.as_of()).max()?;
        // One file can be in several libraries. Jellyfin lists it once.
        let mut seen = HashSet::new();
        let several = copies.len() > 1;
        let parts: Vec<_> = copies
            .into_iter()
            .map(|copy| {
                let mut rows = copy.select(|kind| self.accepts(kind));
                if several {
                    rows.retain(|row| seen.insert(copy.id(*row)));
                }
                Part {
                    rows,
                    progress: copy.progress(&watched),
                    copy,
                }
            })
            .collect();
        // Asked only for collections or playlists, Jellyfin lists all of
        // them, whatever library was named.
        let linked = |kind: &String| {
            let mut kinds = ["BoxSet", "Playlist"].iter();
            kinds.any(|linked| kind.eq_ignore_ascii_case(linked))
        };
        let elsewhere = matches!(self.scope, Scope::Library(_))
            && !self.kinds.is_empty()
            && self.kinds.iter().all(linked)
            && parts.iter().all(|part| part.rows.is_empty());
        (!elsewhere).then_some(Answer {
            parts,
            indexed: Indexed { as_of, access },
            watched,
            fields: self.fields,
        })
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
