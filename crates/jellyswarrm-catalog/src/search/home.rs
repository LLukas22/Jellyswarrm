//! Common home rows are computed from the final viewer-visible inventory.
//! Unusual filters and windows still go through normal selection.
use super::{relations, BaseItemKind, Index, Pagination, SearchRequest, Selection};

/// Largest `Limit` treated as a bounded row. Home-screen rows ask for 12–24.
pub const MAX_BOUNDED_ROW_LIMIT: usize = 100;

impl Index {
    pub(super) fn build_home_rows(&mut self) {
        use BaseItemKind::Episode;
        // A missing media type must still fall back to normal filtering.
        self.video_resume = self.resume.as_deref().and_then(|rows| {
            let mut video = Vec::new();
            for &pos in rows {
                if self.titles[pos]
                    .media_type
                    .as_deref()?
                    .eq_ignore_ascii_case("Video")
                {
                    video.push(pos);
                }
            }
            Some(video.into_boxed_slice())
        });
        let episodes = self
            .titles
            .iter()
            .enumerate()
            .filter_map(|(i, title)| (title.kind == Episode).then_some(i));
        self.next_up = relations::next_episodes(self, episodes.clone(), None, None, true)
            .map(Vec::into_boxed_slice);
        // Jellyfin Web asks for the whole library on parent-scoped Latest.
        // On the global inventory only prepare the grouped episode feed.
        if self.scope.fields.iter().any(|f| f == "datecreated") {
            let rows = if self.scope.has_parent {
                (0..self.titles.len()).collect()
            } else {
                episodes.collect()
            };
            self.latest = Selection::GroupedLatest.select(self, rows).map(|mut rows| {
                let total = rows.len();
                rows.truncate(MAX_BOUNDED_ROW_LIMIT);
                (rows.into_boxed_slice(), total)
            });
        }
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
                [] => self.resume.as_deref()?,
                [media] if media.eq_ignore_ascii_case("Video") => {
                    expected.media_types.push(media.clone());
                    self.video_resume.as_deref()?
                }
                _ => return None,
            };
            return (request.filters == expected)
                .then(|| (rows[window(rows.len())].to_vec(), rows.len()));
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
                    let rows = self.next_up.as_deref()?;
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
                for (date, pos) in self.next_up.as_deref()? {
                    if cutoff.is_some_and(|minimum| date.0 < Some(minimum)) {
                        break;
                    }
                    if !resumable && self.titles[*pos].state?.2 {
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
                let (rows, total) = self.latest.as_ref()?;
                let end = page.start_index.saturating_add(limit).min(*total);
                Some((rows.get(page.start_index.min(end)..end)?.to_vec(), *total))
            }
            _ => None,
        }
    }
}
