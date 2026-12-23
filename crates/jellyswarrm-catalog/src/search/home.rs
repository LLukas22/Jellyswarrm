//! Common home rows are computed from the final viewer-visible inventory, once
//! per viewer and only if they ask.
//! Unusual filters and windows still go through normal selection.
use super::{relations, BaseItemKind, Index, NextEpisode, Pagination, SearchRequest, Selection};

/// Largest `Limit` treated as a bounded row. Home-screen rows ask for 12–24.
pub const MAX_BOUNDED_ROW_LIMIT: usize = 100;

impl Index<'_> {
    /// Rows in progress, the last played first. `None` if a watched state is
    /// missing.
    pub(crate) fn resume(&self) -> Option<&[u32]> {
        let resume = self.personal.resume.get_or_init(|| {
            let rows = self.personal.rows().iter();
            let mut started: Vec<_> = rows
                .filter(|(_, data)| data.playback_position_ticks > 0)
                .map(|(row, data)| (*row, data.last_played_date.as_deref()))
                .collect();
            let id = |row: u32| self.rows.title(row as usize).id;
            started.sort_by(|(row, played), (other, other_played)| {
                jellyswarrm_media::compare_dates(*other_played, *played)
                    .then_with(|| id(*row).cmp(&id(*other)))
            });
            let known = self.inventory.knows_states;
            known.then(|| started.into_iter().map(|(row, _)| row).collect())
        });
        resume.as_deref()
    }

    /// [`Self::resume`] without audio.
    fn video_resume(&self) -> Option<&[u32]> {
        let resume = self.personal.video_resume.get_or_init(|| {
            let mut video = Vec::new();
            for &row in self.resume()? {
                // A missing media type must still fall back to normal filtering.
                let media = self.rows.title(row as usize).media_type.as_deref()?;
                if media.eq_ignore_ascii_case("Video") {
                    video.push(row);
                }
            }
            Some(video.into_boxed_slice())
        });
        resume.as_deref()
    }

    fn episodes(&self) -> impl Iterator<Item = usize> + '_ {
        let rows = 0..self.rows.len();
        rows.filter(|row| self.rows.title(*row).kind == BaseItemKind::Episode)
    }

    fn next_up(&self) -> Option<&[NextEpisode]> {
        let next_up = self.personal.next_up.get_or_init(|| {
            let next = relations::next_episodes(self, self.episodes(), false, None, true);
            next.map(Vec::into_boxed_slice)
        });
        next_up.as_deref()
    }

    /// The first rows of Latest, which is the same for everybody, and how many
    /// there are.
    pub(super) fn find_latest(&self) -> Option<(Box<[usize]>, usize)> {
        if !self.scope.fields.iter().any(|f| f == "datecreated") {
            return None;
        }
        // Jellyfin Web asks for the whole library on parent-scoped Latest.
        // On the global inventory only prepare the grouped episode feed.
        let rows = if self.scope.has_parent {
            (0..self.rows.len()).collect()
        } else {
            self.episodes().collect()
        };
        let mut rows = Selection::GroupedLatest.select(self, rows)?;
        let total = rows.len();
        rows.truncate(MAX_BOUNDED_ROW_LIMIT);
        Some((rows.into_boxed_slice(), total))
    }

    pub(super) fn home_window(
        &self,
        request: &SearchRequest,
        page: Pagination,
    ) -> Option<(Vec<usize>, usize)> {
        if request.home_key.is_none()
            || !request.excluded_kinds.is_empty()
            || request.upcoming_since.is_some()
            || request.exact_name
            || request.term.is_some()
            || request.scope.missing != self.scope.missing
        {
            return None;
        }
        let limit = page.limit?;
        let window = |len: usize| {
            let start = page.start_index.min(len);
            start..start.saturating_add(limit).min(len)
        };
        if request.is_resume()
            && request.scope.sort.is_recently_played()
            && request.scope.kinds.is_empty()
        {
            let mut expected = super::Filters {
                resumable: true,
                ..Default::default()
            };
            let rows = match request.filters.media_types.as_slice() {
                [] => self.resume()?,
                [media] if media.eq_ignore_ascii_case("Video") => {
                    expected.media_types.push(media.clone());
                    self.video_resume()?
                }
                _ => return None,
            };
            let page = rows[window(rows.len())].iter().map(|row| *row as usize);
            return (request.filters == expected).then(|| (page.collect(), rows.len()));
        }
        if request.filters.active() {
            return None;
        }
        match request.selection.as_ref()? {
            Selection::NextUp {
                series: None,
                cutoff,
                resumable,
            } => {
                if cutoff.is_none() && *resumable {
                    let rows = self.next_up()?;
                    return Some((
                        rows[window(rows.len())]
                            .iter()
                            .map(|(_, pos)| *pos)
                            .collect(),
                        rows.len(),
                    ));
                }
                let mut positions = Vec::with_capacity(limit);
                let mut total = 0;
                for (date, pos) in self.next_up()? {
                    if cutoff.is_some_and(|minimum| date.0 < Some(minimum)) {
                        break;
                    }
                    if !resumable && self.state(*pos)?.resumable {
                        continue;
                    }
                    if total >= page.start_index && positions.len() < limit {
                        positions.push(*pos);
                    }
                    total += 1;
                }
                Some((positions, total))
            }
            Selection::GroupedLatest
                if (self.scope.has_parent && request.scope.kinds.is_empty())
                    || (!self.scope.has_parent && request.scope.kinds == ["episode"]) =>
            {
                let (rows, total) = self.inventory.latest.as_ref()?;
                let end = page.start_index.saturating_add(limit).min(*total);
                Some((rows.get(page.start_index.min(end)..end)?.to_vec(), *total))
            }
            _ => None,
        }
    }
}
