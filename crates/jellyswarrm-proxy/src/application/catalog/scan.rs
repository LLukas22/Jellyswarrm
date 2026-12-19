//! Completeness tracking for catalog scans.
use crate::application::error::ApplicationError;
use crate::protocol::models::ItemsResponseVariants;

pub(super) const MAX_SCAN_ITEMS: usize = 100_000;
pub(super) const MAX_SCAN_PAGES: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartialReason {
    Changed,
    Stalled,
    Failed,
    Deadline,
    Budget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchOutcome {
    /// A verified snapshot input is suitable for display only. It must not
    /// overwrite observations or prune membership at a newer generation.
    Reused,
    Complete,
    BoundedFeed,
    Partial(PartialReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceOutcome {
    pub(crate) server_id: crate::domain::ids::ServerId,
    pub(crate) parent_id: Option<crate::domain::ids::BackendItemId>,
    pub(crate) outcome: FetchOutcome,
}

/// One authoritative fetch report. Unavailable targets are retained even when
/// planning could not supply their source identity. Totals/completeness are
/// derived, never independently mutable flags alongside these outcomes.
#[derive(Debug, Clone)]
pub(crate) struct CatalogReport {
    outcomes: Vec<SourceOutcome>,
    unavailable_targets: usize,
}

impl CatalogReport {
    pub(crate) fn new(outcomes: Vec<SourceOutcome>, unavailable_targets: usize) -> Self {
        Self {
            outcomes,
            unavailable_targets,
        }
    }
    pub(crate) fn outcomes(&self) -> &[SourceOutcome] {
        &self.outcomes
    }
    pub(super) fn incomplete_source(&mut self, server: crate::domain::ids::ServerId) {
        for source in &mut self.outcomes {
            if source.server_id == server {
                source.outcome = FetchOutcome::Partial(PartialReason::Failed);
            }
        }
    }

    pub(crate) fn failure_count(&self) -> usize {
        self.unavailable_targets
            + self
                .outcomes
                .iter()
                .filter(|source| matches!(source.outcome, FetchOutcome::Partial(_)))
                .count()
    }
    /// Every source that was asked answered in full. Servers known to be
    /// unavailable do not count against the result, whose key names the
    /// servers it was built from, but at least one source must have answered.
    pub(super) fn can_cache_window(&self) -> bool {
        (self.unavailable_targets == 0 || !self.outcomes.is_empty())
            && !self
                .outcomes
                .iter()
                .any(|source| matches!(source.outcome, FetchOutcome::Partial(_)))
    }
    pub(super) fn can_cache_listing(&self) -> bool {
        self.can_cache_window()
            && self
                .outcomes
                .iter()
                .all(|s| matches!(s.outcome, FetchOutcome::Complete | FetchOutcome::Reused))
    }
}

/// Shared validation for catalog and library-inventory scans. An uncounted
/// page is not proof of completion unless it is empty.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CountShape {
    Counted,
    Uncounted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScanStep {
    Continue,
    Complete,
}

/// What paging validation needs of an upstream page, taken before the page
/// is translated.
pub(crate) struct PageMeta {
    /// `StartIndex` and `TotalRecordCount` of a counted page.
    count: Option<(i64, i64)>,
    /// The page is counted, but its `TotalRecordCount` does not count the
    /// rows it pages through. Only an empty page then ends the scan.
    unreliable_total: bool,
    /// Backend item IDs, in order.
    ids: Vec<String>,
}

impl PageMeta {
    pub(crate) fn of(page: &ItemsResponseVariants) -> Self {
        Self {
            count: match page {
                ItemsResponseVariants::WithCount(page) => {
                    Some((page.start_index.into(), page.total_record_count.into()))
                }
                ItemsResponseVariants::Bare(_) => None,
            },
            unreliable_total: false,
            ids: page.items().iter().map(|item| item.id.clone()).collect(),
        }
    }

    /// Jellyfin's `/Years` reports the number of media items behind the
    /// years as `TotalRecordCount`, not the number of years it lists. Such a
    /// count proves nothing, so the scan must end on an empty page instead.
    /// The page keeps its counted shape for the client response.
    pub(crate) fn of_listing(page: &ItemsResponseVariants, url: &url::Url) -> Self {
        let mut meta = Self::of(page);
        meta.unreliable_total = url
            .path()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|segment| segment.eq_ignore_ascii_case("Years"));
        meta
    }

    pub(crate) fn is_counted(&self) -> bool {
        self.count.is_some()
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    /// A total the scan can rely on to bound paging.
    pub(crate) fn total(&self) -> Option<usize> {
        self.count
            .filter(|_| !self.unreliable_total)
            .map(|(_, total)| total.max(0) as usize)
    }
}

#[derive(Default)]
pub(super) struct ScanProgress {
    paging: jellyfin_api::library_pagination::LibraryPagination,
    pages: usize,
    count_shape: Option<CountShape>,
}

impl ScanProgress {
    pub(crate) fn offset(&self) -> usize {
        self.paging.fetched_count()
    }

    #[cfg(test)]
    pub(crate) fn accept(
        &mut self,
        page: &ItemsResponseVariants,
    ) -> Result<ScanStep, ApplicationError> {
        self.accept_meta(&PageMeta::of(page))
    }

    pub(crate) fn accept_meta(&mut self, page: &PageMeta) -> Result<ScanStep, ApplicationError> {
        let counted = page.count.is_some();
        let shape = if counted {
            CountShape::Counted
        } else {
            CountShape::Uncounted
        };
        if self.count_shape.is_some_and(|previous| previous != shape)
            || page.ids.iter().any(String::is_empty)
        {
            return Err(incomplete(PartialReason::Changed));
        }
        self.count_shape = Some(shape);
        self.pages += 1;
        // A stable counted response already bounds the scan. Only uncounted
        // sources need a fixed work budget to detect an endless inventory.
        if (!counted || page.unreliable_total)
            && (self.pages > MAX_SCAN_PAGES
                || self.offset().saturating_add(page.ids.len()) > MAX_SCAN_ITEMS)
        {
            return Err(incomplete(PartialReason::Budget));
        }
        let total = match page.count {
            Some((start_index, total_record_count)) => {
                if start_index < 0
                    || start_index as usize != self.offset()
                    || total_record_count < 0
                {
                    return Err(incomplete(PartialReason::Changed));
                }
                (!page.unreliable_total).then_some(total_record_count as usize)
            }
            None => None,
        };
        let old_offset = self.offset();
        let complete = self
            .paging
            .accept_page(total, page.ids.iter().map(String::as_str))
            .map_err(|error| ApplicationError::IncompleteCatalog {
                reason: if page.ids.is_empty() {
                    PartialReason::Stalled
                } else {
                    PartialReason::Changed
                },
                cause: Some(Box::new(ApplicationError::Internal(error.into()))),
            })?;
        if total.is_some_and(|total| self.offset() > total) {
            return Err(incomplete(PartialReason::Changed));
        }
        if self.offset() == old_offset && complete != Some(true) {
            return Err(incomplete(PartialReason::Stalled));
        }
        Ok(if complete == Some(true) {
            ScanStep::Complete
        } else {
            ScanStep::Continue
        })
    }
}

fn incomplete(reason: PartialReason) -> ApplicationError {
    ApplicationError::IncompleteCatalog {
        reason,
        cause: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn report_derives_completeness_without_losing_unavailable_targets() {
        let source = |outcome| SourceOutcome {
            server_id: crate::domain::ids::ServerId::new(1),
            parent_id: Some("opaque-library".into()),
            outcome,
        };
        let complete = CatalogReport::new(vec![source(FetchOutcome::Complete)], 0);
        assert_eq!(complete.failure_count(), 0);
        assert!(complete.can_cache_listing());
        let bounded = CatalogReport::new(vec![source(FetchOutcome::BoundedFeed)], 0);
        assert!(bounded.can_cache_window());
        assert!(!bounded.can_cache_listing());
        let unavailable = CatalogReport::new(vec![source(FetchOutcome::Complete)], 2);
        assert_eq!(unavailable.failure_count(), 2);
        assert!(unavailable.can_cache_listing());
        let empty = CatalogReport::new(Vec::new(), 1);
        assert!(!empty.can_cache_window());
        assert!(!empty.can_cache_listing());
        let partial = CatalogReport::new(
            vec![source(FetchOutcome::Partial(PartialReason::Deadline))],
            1,
        );
        assert_eq!(partial.failure_count(), 2);
        assert!(!partial.can_cache_window());
        assert!(!partial.can_cache_listing());
        assert_eq!(
            partial.outcomes()[0].outcome,
            FetchOutcome::Partial(PartialReason::Deadline)
        );
    }

    fn accepts(
        progress: &mut ScanProgress,
        page: &ItemsResponseVariants,
    ) -> Result<bool, PartialReason> {
        progress
            .accept(page)
            .map(|step| step == ScanStep::Complete)
            .map_err(|error| match error {
                ApplicationError::IncompleteCatalog { reason, .. } => reason,
                _ => unreachable!("scan validation only produces incomplete inventory errors"),
            })
    }

    fn page(ids: &[&str], total: i32, offset: i32) -> ItemsResponseVariants {
        serde_json::from_value(json!({"Items": ids.iter().map(|id| json!({"Id": id, "Type": "Movie"})).collect::<Vec<_>>(), "TotalRecordCount": total, "StartIndex": offset})).unwrap()
    }

    #[test]
    fn rejects_changed_inventories_and_false_completion() {
        for next in [
            page(&["c"], 4, 2),
            page(&["c"], 3, 0),
            page(&["b"], 3, 2),
            page(&[], 3, 2),
            page(&["c", "d"], 3, 2),
            page(&[""], 3, 2),
            page(&["c"], -1, 2),
            ItemsResponseVariants::Bare(Vec::new()),
        ] {
            let mut progress = ScanProgress::default();
            assert!(!accepts(&mut progress, &page(&["a", "b"], 3, 0)).unwrap());
            assert!(accepts(&mut progress, &next).is_err(), "{next:?}");
        }
    }

    #[test]
    fn caps_work_and_accepts_short_pages_only_with_completion_evidence() {
        let mut progress = ScanProgress::default();
        assert!(!accepts(&mut progress, &page(&["a"], 2, 0)).unwrap());
        assert!(accepts(&mut progress, &page(&["b"], 2, 1)).unwrap());
        let mut progress = ScanProgress::default();
        assert!(!accepts(
            &mut progress,
            &ItemsResponseVariants::Bare(page(&["a"], 1, 0).into_items())
        )
        .unwrap());
        assert!(accepts(&mut progress, &ItemsResponseVariants::Bare(Vec::new())).unwrap());
        progress.pages = MAX_SCAN_PAGES;
        assert_eq!(
            accepts(&mut progress, &ItemsResponseVariants::Bare(Vec::new())),
            Err(PartialReason::Budget)
        );
        let mut progress = ScanProgress::default();
        let oversized = ItemsResponseVariants::Bare(
            (0..=MAX_SCAN_ITEMS)
                .map(|index| {
                    serde_json::from_value(json!({"Id": index.to_string(), "Type": "Movie"}))
                        .unwrap()
                })
                .collect(),
        );
        assert_eq!(
            accepts(&mut progress, &oversized),
            Err(PartialReason::Budget)
        );
        // Large, counted libraries must remain browsable past the defensive
        // limits intended for sources that provide no completion evidence.
        let counted =
            ItemsResponseVariants::WithCount(crate::protocol::models::ItemsResponseWithCount {
                total_record_count: oversized.len() as i32,
                start_index: 0,
                items: oversized.into_items(),
            });
        let mut progress = ScanProgress {
            pages: MAX_SCAN_PAGES,
            ..Default::default()
        };
        assert!(accepts(&mut progress, &counted).unwrap());
    }
}
