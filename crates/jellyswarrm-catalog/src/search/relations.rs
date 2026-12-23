//! Navigation is indexed after reconciliation, so all keys here are the
//! client-visible IDs of this viewer's actual copies and groups.
use super::{BaseItemKind, Index, MediaItem, ScopeKeys, SearchRequest};
use jellyswarrm_media::ItemId;
use std::collections::HashMap;

/// Where an episode, season or track belongs.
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
    /// Newest items first, one row per series or album.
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
            && request
                .scope
                .kinds
                .iter()
                .any(|k| matches!(k.as_str(), "series" | "season" | "musicalbum" | "playlist"))
        {
            return false;
        }
        if matches!(self, Self::GroupedLatest) && request.scope.kinds.is_empty() {
            // A typed parent grid only covers Latest when it includes the
            // full set of leaf kinds for that library.
            return request.scope.has_parent
                && (inventory.library_feed || inventory.kinds.is_empty());
        }
        request.scope.kinds.iter().all(|kind| covers(kind))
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
                for pos in rows {
                    use BaseItemKind::*;
                    let title = index.rows.title(pos);
                    let target = match title.kind {
                        Episode | Audio => {
                            let parent = index.rows.parent(pos)?;
                            let expected = if title.kind == Episode {
                                Series
                            } else {
                                MusicAlbum
                            };
                            if index.rows.title(parent).kind != expected {
                                return None;
                            }
                            parent
                        }
                        // Jellyfin lists no folders here, only what is in them.
                        Series | Season | MusicAlbum | Playlist | BoxSet | Folder | MusicArtist
                        | PhotoAlbum
                            if !index.scope.kinds.is_empty() || index.scope.has_parent =>
                        {
                            continue
                        }
                        Series | Season | MusicAlbum | Playlist => return None,
                        Movie | MusicVideo | Video | Book | AudioBook | Photo | Trailer => pos,
                        _ => return None,
                    };
                    let date = title.created?;
                    let latest = newest.entry(target).or_insert(date);
                    *latest = (*latest).max(date);
                }
                let mut dated = newest
                    .into_iter()
                    .map(|(target, date)| (std::cmp::Reverse(date), target))
                    .collect::<Vec<_>>();
                dated.sort_unstable();
                Some(dated.into_iter().map(|(_, target)| target).collect())
            }
            Self::NextUp {
                series,
                cutoff,
                resumable,
            } => {
                let one_series = series.is_some();
                let next = next_episodes(index, rows, one_series, *cutoff, *resumable)?;
                Some(next.into_iter().map(|(_, pos)| pos).collect())
            }
        }
    }
}

pub(crate) type NextEpisode = (std::cmp::Reverse<Option<i64>>, usize);

/// `rows` are the episodes of all series, or of `one_series`.
pub(super) fn next_episodes(
    index: &Index,
    rows: impl IntoIterator<Item = usize>,
    one_series: bool,
    cutoff: Option<i64>,
    resumable: bool,
) -> Option<Vec<NextEpisode>> {
    let mut shows = HashMap::<ItemId, Vec<_>>::new();
    for pos in rows {
        let title = index.rows.title(pos);
        if title.missing {
            continue;
        }
        let link = title.link.as_ref()?;
        let number = link.number?;
        if number.0 <= 0 || number.1 <= 0 {
            continue;
        }
        let state = index.state(pos)?;
        shows
            .entry(link.parent)
            .or_default()
            .push((number, pos, state.played, state.resumable));
    }
    // An inventory without regular episodes cannot establish
    // coverage of the server's Next Up feed.
    if shows.is_empty() {
        return None;
    }
    let mut next = Vec::new();
    for mut episodes in shows.into_values() {
        episodes.sort_unstable_by_key(|e| e.0);
        if episodes.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return None;
        }
        let Some(last) = episodes.iter().rposition(|e| e.2) else {
            if one_series || episodes.iter().any(|e| e.3) {
                return None;
            }
            continue;
        };
        // Gaps in watched history and conflicting progress need
        // the owning server's episode advancement policy.
        if episodes[..last].iter().any(|e| !e.2) || episodes.iter().skip(last + 2).any(|e| e.3) {
            return None;
        }
        let Some(candidate) = episodes.get(last + 1) else {
            continue;
        };
        if !resumable && candidate.3 {
            continue;
        }
        let date = index.played_at(episodes[last].1);
        if let Some(minimum) = cutoff {
            if date? < minimum {
                continue;
            }
        }
        if date.is_none() && !one_series {
            return None;
        }
        next.push((std::cmp::Reverse(date), candidate.1));
    }
    next.sort_unstable();
    Some(next)
}
