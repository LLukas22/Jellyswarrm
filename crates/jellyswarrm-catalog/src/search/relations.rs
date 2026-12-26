//! Navigation is indexed after reconciliation, so all keys here are the
//! client-visible IDs of this viewer's actual copies and groups.
use super::{BaseItemKind, Index, MediaItem, ScopeKeys, SearchRequest};
use jellyswarrm_media::ItemId;
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

/// Where an episode, season, track or photo belongs.
#[derive(PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) parent: ItemId,
    /// [`ItemId::NONE`] if it does not say.
    season: ItemId,
    number: Option<(i64, i64)>,
}

impl Link {
    pub(super) fn new(item: &MediaItem) -> Option<Box<Self>> {
        use BaseItemKind::*;
        let parent = match item.item_type {
            Episode => item.series_id.as_deref(),
            Season => item.series_id.as_deref().or(item.parent_id.as_deref()),
            Audio => item
                .extra
                .get("AlbumId")
                .and_then(|v| v.as_str())
                .or(item.parent_id.as_deref()),
            Photo => item.extra.get("AlbumId").and_then(|v| v.as_str()),
            _ => None,
        }?;
        let season = item.number("ParentIndexNumber");
        let season = match item.item_type {
            Episode => season,
            _ => season.or(Some(i64::MAX)),
        };
        let number = season.zip(item.number("IndexNumber"));
        Some(Box::new(Self {
            parent: ItemId::new(parent),
            season: ItemId::of(item.season_id.as_deref()),
            number,
        }))
    }
}

/// Reads that follow relationships between items.
pub enum Selection {
    /// The seasons or episodes of a series, or the tracks of an album.
    Children {
        parent: String,
        album: bool,
        season: Option<String>,
        number: Option<i64>,
        anchor: Option<String>,
    },
    /// The next unwatched episode of each started series.
    NextUp {
        series: Option<String>,
        /// Unix time in milliseconds of the oldest watch date to consider.
        cutoff: Option<i64>,
        resumable: bool,
    },
    /// Newest items first, one row per series or album. See [`new_in_show`].
    GroupedLatest,
}

impl Selection {
    pub(super) fn parent(&self) -> Option<&str> {
        match self {
            Self::Children { parent, .. } => Some(parent),
            Self::NextUp { series, .. } => series.as_deref(),
            Self::GroupedLatest => None,
        }
    }

    pub(super) fn accepts(&self, index: &Index, keys: &ScopeKeys, request: &SearchRequest) -> bool {
        let inventory = index.scope;
        if let Some(id) = self.parent() {
            // Different library scopes can publish different parent IDs. A
            // match requires the requested series in this very inventory.
            let expected = if matches!(self, Self::Children { album: true, .. }) {
                BaseItemKind::MusicAlbum
            } else {
                BaseItemKind::Series
            };
            if !inventory.complete_links
                || request
                    .scope
                    .kinds
                    .iter()
                    .any(|kind| index.rows.has_unlinked(kind))
                || (request.scope.has_parent && request.keys.items != keys.items)
                || !request.accepts_ids(index, keys)
                || !index
                    .position(id)
                    .is_some_and(|p| index.rows.title(p).kind == expected)
            {
                return false;
            }
        } else if request.keys.items != keys.items
            || request.scope.separate_copies != inventory.separate_copies
        {
            return false;
        }
        // Nor does it know the episodes of a season it has under another ID.
        if let Self::Children {
            season: Some(id), ..
        } = self
        {
            if index.position(id).is_none() {
                return false;
            }
        }
        let covers =
            |kind: &str| inventory.kinds.is_empty() || inventory.kinds.iter().any(|k| k == kind);
        if matches!(self, Self::GroupedLatest)
            && request.scope.kinds.iter().any(|k| {
                let containers = ["series", "season", "musicalbum", "photoalbum", "playlist"];
                containers.contains(&k.as_str())
            })
        {
            return false;
        }
        if matches!(self, Self::GroupedLatest) && request.scope.kinds.is_empty() {
            // A typed parent grid only covers Latest when it includes the
            // full set of leaf kinds for that library.
            return request.scope.has_parent
                && (inventory.library_feed || inventory.kinds.is_empty());
        }
        // New episodes can be listed as their season, and photos as their album.
        let grouped = |kind: &str| {
            matches!(self, Self::GroupedLatest)
                && match kind {
                    "episode" => !covers("season"),
                    "photo" => !covers("photoalbum"),
                    _ => false,
                }
        };
        let mut kinds = request.scope.kinds.iter();
        kinds.all(|kind| covers(kind) && !grouped(kind))
    }

    pub(super) fn select(&self, index: &Index, rows: Vec<usize>) -> Option<Vec<usize>> {
        match self {
            Self::Children {
                album,
                season,
                number,
                anchor,
                ..
            } => {
                let season = season.as_deref().map(ItemId::new);
                let mut children = Vec::new();
                for pos in rows {
                    let link = index.rows.title(pos).link.as_ref()?;
                    if let Some(season) = season {
                        if link.season == ItemId::NONE {
                            return None;
                        }
                        if link.season != season {
                            continue;
                        }
                    }
                    let ordinal = if *album {
                        link.number.unwrap_or_default()
                    } else {
                        link.number?
                    };
                    if number.is_some_and(|n| n != ordinal.0) {
                        continue;
                    }
                    children.push((ordinal, pos));
                }
                children.sort_unstable();
                let start = if let Some(anchor) = anchor {
                    let pos = index.position(anchor)?;
                    children.iter().position(|(_, i)| *i == pos)?
                } else {
                    0
                };
                Some(children.into_iter().skip(start).map(|(_, i)| i).collect())
            }
            Self::GroupedLatest => {
                // Keep one date per displayed parent before sorting. A
                // series with thousands of episodes contributes one row.
                let mut newest = HashMap::new();
                let mut photos = HashMap::<_, Vec<_>>::new();
                let mut shows = HashMap::<_, Vec<_>>::new();
                for pos in rows {
                    use BaseItemKind::*;
                    let title = index.rows.title(pos);
                    let parent = |kind: BaseItemKind| {
                        let parent = index.rows.parent(pos);
                        parent.filter(|parent| index.rows.title(*parent).kind == kind)
                    };
                    match title.kind {
                        Episode => {
                            let episodes = shows.entry(parent(Series)?).or_default();
                            episodes.push((title.created?, pos));
                        }
                        Audio => {
                            let album = parent(MusicAlbum)?;
                            newest.insert(album, index.rows.title(album).created?);
                        }
                        Photo => {
                            let album = parent(PhotoAlbum).unwrap_or(pos);
                            let photos = photos.entry(album).or_default();
                            photos.push((title.created?, pos));
                        }
                        Movie | MusicVideo | Video | Book | AudioBook | Trailer => {
                            newest.insert(pos, title.created?);
                        }
                        _ => return None,
                    }
                }
                for (album, photos) in photos {
                    let &(date, photo) = photos.iter().max()?;
                    newest.insert(if photos.len() > 1 { album } else { photo }, date);
                }
                for (series, episodes) in shows {
                    let (shown, date) = new_in_show(index, series, &episodes)?;
                    newest.insert(shown, date);
                }
                let mut dated = newest
                    .into_iter()
                    .map(|(target, date)| (Reverse(date), target))
                    .collect::<Vec<_>>();
                dated.sort_unstable();
                Some(dated.into_iter().map(|(_, target)| target).collect())
            }
            Self::NextUp {
                series,
                cutoff,
                resumable,
            } => {
                let next = next_episodes(index, rows, series.is_some())?;
                // Whoever names a show wants its next episode in any case.
                let cutoff = cutoff.filter(|_| series.is_none());
                let wanted = next.iter().filter(|next| next.wanted(cutoff, *resumable));
                Some(wanted.map(|next| next.row).collect())
            }
        }
    }
}

/// What Latest lists for the new `episodes` of a show, with their dates: the
/// only one of them, or else their season. It is the show itself if they are
/// from several seasons, or if there is just one.
fn new_in_show(index: &Index, series: usize, episodes: &[(i64, usize)]) -> Option<(usize, i64)> {
    /// What came within a day of the newest episode was added with it.
    const TOGETHER: i64 = 24 * 60 * 60 * 1000;
    let &(date, newest) = episodes.iter().max()?;
    let season = |row: usize| {
        let link = index.rows.title(row).link.as_ref();
        link.map_or(ItemId::NONE, |link| link.season)
    };
    let recent = || episodes.iter().filter(|(at, _)| *at >= date - TOGETHER);
    let mut seasons: HashSet<_> = recent().map(|(_, row)| season(*row)).collect();
    seasons.remove(&ItemId::NONE);
    if seasons.len() > 1 {
        return Some((series, date));
    }
    let Some(only) = seasons.into_iter().next() else {
        return Some((newest, date));
    };
    let (mut in_season, mut all_seasons) = (0, 0);
    for row in index.rows.children(series).iter().map(|row| *row as usize) {
        match index.rows.title(row).kind {
            BaseItemKind::Season => all_seasons += 1,
            BaseItemKind::Episode if season(row) == only => in_season += 1,
            _ => {}
        }
    }
    let shown = if in_season > 1 && recent().count() == 1 {
        newest
    } else if all_seasons > 1 {
        index.rows.position(only)?
    } else {
        series
    };
    Some((shown, date))
}

/// What to watch next of a show that somebody started.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NextEpisode {
    /// When the episode before it was watched. A show without a watched one
    /// comes last.
    after: Reverse<Option<i64>>,
    /// When any of its episodes was last played, also if only for a moment.
    played: Reverse<Option<i64>>,
    pub(super) row: usize,
    resumable: bool,
}

impl NextEpisode {
    pub(super) fn wanted(&self, cutoff: Option<i64>, resumable: bool) -> bool {
        (resumable || !self.resumable) && cutoff.is_none_or(|cutoff| self.played.0 >= Some(cutoff))
    }
}

/// `rows` are the episodes of all series, or of `one_series`.
pub(super) fn next_episodes(
    index: &Index,
    rows: impl IntoIterator<Item = usize>,
    one_series: bool,
) -> Option<Vec<NextEpisode>> {
    let mut shows = HashMap::<ItemId, (Option<i64>, Vec<_>)>::new();
    for row in rows {
        let title = index.rows.title(row);
        if title.missing {
            continue;
        }
        let link = title.link.as_ref()?;
        let number = link.number?;
        let (played, episodes) = shows.entry(link.parent).or_default();
        *played = index.played_at(row).max(*played);
        if number.0 > 0 && number.1 > 0 {
            episodes.push((number, row, index.state(row)?));
        }
    }
    // An inventory without regular episodes cannot establish
    // coverage of the server's Next Up feed.
    if shows.values().all(|(_, episodes)| episodes.is_empty()) {
        return None;
    }
    let mut next = Vec::new();
    for (played, mut episodes) in shows.into_values() {
        episodes.sort_unstable_by_key(|(number, row, _)| (*number, *row));
        if episodes.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return None;
        }
        let watched = episodes.iter().rposition(|(.., state)| state.played);
        let after = watched.and_then(|last| index.played_at(episodes[last].1));
        // Without a date there is no telling where the show belongs. A single
        // one that nobody started is up to its server.
        let unclear = match watched {
            Some(_) => after.is_none() && !one_series,
            None => one_series || played.is_none() && episodes.iter().any(|(.., s)| s.resumable),
        };
        if unclear {
            return None;
        }
        if watched.is_none() && played.is_none() {
            continue;
        }
        if let Some((_, row, state)) = episodes.get(watched.map_or(0, |last| last + 1)) {
            next.push(NextEpisode {
                after: Reverse(after),
                played: Reverse(played),
                row: *row,
                resumable: state.resumable,
            });
        }
    }
    next.sort_unstable();
    Some(next)
}
