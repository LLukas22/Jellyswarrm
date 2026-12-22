//! What a listing's sources returned, and what that proves.
use crate::{indexer::scan::PartialReason, media::storage::ReconciliationGeneration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchOutcome {
    Complete,
    /// Complete, from the library index, which last heard from the backend
    /// then. It does not know the watched state of every folder, and leaves out
    /// `UserData` then.
    Indexed(ReconciliationGeneration),
    BoundedFeed,
    Partial(PartialReason),
}

impl FetchOutcome {
    pub(super) fn is_complete(self) -> bool {
        matches!(self, Self::Complete | Self::Indexed(_))
    }

    /// When the library index last heard from the backend, if this is from it.
    pub(super) fn as_of(self) -> Option<ReconciliationGeneration> {
        match self {
            Self::Indexed(as_of) => Some(as_of),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceOutcome {
    pub(crate) server_id: jellyswarrm_media::ServerId,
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
    pub(super) fn incomplete_source(&mut self, server: jellyswarrm_media::ServerId) {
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
                .all(|source| source.outcome.is_complete())
    }
    pub(super) fn is_indexed(&self) -> bool {
        let mut outcomes = self.outcomes.iter();
        outcomes.any(|source| source.outcome.as_of().is_some())
    }
    /// Nothing but the library index can change it.
    pub(super) fn is_only_indexed(&self) -> bool {
        let mut outcomes = self.outcomes.iter();
        self.unavailable_targets == 0
            && self.is_indexed()
            && outcomes.all(|source| source.outcome.as_of().is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_derives_completeness_without_losing_unavailable_targets() {
        let source = |outcome| SourceOutcome {
            server_id: jellyswarrm_media::ServerId::new(1),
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
}
