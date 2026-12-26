//! Common home rows are computed from the final viewer-visible inventory, once
//! per viewer and only if they ask.
//! Unusual filters and windows still go through normal selection.
use jellyswarrm_media::Playback;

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
                .filter(|(_, data)| data.is_resumable())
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
            let next = relations::next_episodes(self, self.episodes(), false);
            next.map(Vec::into_boxed_slice)
        });
        next_up.as_deref()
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
                let next = self.next_up()?.iter();
                let wanted = next.filter(|next| next.wanted(*cutoff, *resumable));
                let rows: Vec<_> = wanted.map(|next| next.row).collect();
                Some((rows[window(rows.len())].to_vec(), rows.len()))
            }
            _ => None,
        }
    }
}
