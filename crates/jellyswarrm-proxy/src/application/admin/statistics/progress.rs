//! Live progress of the running inventory scan. Kept in memory only; saved
//! reports carry the outcome.
use crate::servers::Server;
use jellyswarrm_media::ServerId;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HostStage {
    Waiting,
    Connecting,
    Reading {
        library: String,
        finished_libraries: usize,
        libraries: usize,
        items: usize,
        total: usize,
    },
    Done {
        items: u64,
        /// Read through linked users, who may not see every library.
        partial: bool,
        /// Why the result may be slightly off, such as a library that
        /// changed while it was read.
        note: Option<&'static str>,
    },
    Failed(&'static str),
}

impl HostStage {
    pub(crate) fn finished(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Failed(_))
    }

    /// Libraries weigh the same, since a library's size is known only once its
    /// first page arrives.
    pub(crate) fn percent(&self) -> usize {
        match self {
            Self::Waiting | Self::Connecting => 0,
            Self::Reading {
                finished_libraries,
                libraries,
                items,
                total,
                ..
            } => {
                let current = (100 * items).checked_div(*total).unwrap_or(0).min(100);
                (100 * finished_libraries + current)
                    .checked_div(*libraries)
                    .unwrap_or(0)
                    .min(100)
            }
            Self::Done { .. } | Self::Failed(_) => 100,
        }
    }
}

#[derive(Clone)]
pub(crate) struct HostProgress {
    pub(crate) id: ServerId,
    pub(crate) name: String,
    pub(crate) stage: HostStage,
}

/// The hosts of the running scan, or `None` while no scan runs.
#[derive(Clone, Default)]
pub(crate) struct ScanProgress(Arc<Mutex<Option<Vec<HostProgress>>>>);

impl ScanProgress {
    fn lock(&self) -> MutexGuard<'_, Option<Vec<HostProgress>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn snapshot(&self) -> Option<Vec<HostProgress>> {
        self.lock().clone()
    }

    /// Claims the scan, or returns `None` when one is already running.
    pub(super) fn begin(&self, servers: &[Server]) -> Option<RunningScan> {
        let mut hosts = self.lock();
        if hosts.is_some() {
            return None;
        }
        let waiting = servers.iter().map(|server| HostProgress {
            id: server.id,
            name: server.name.clone(),
            stage: HostStage::Waiting,
        });
        *hosts = Some(waiting.collect());
        Some(RunningScan(self.clone()))
    }
}

/// Ends the scan when dropped, also if its task panics.
pub(super) struct RunningScan(ScanProgress);

impl RunningScan {
    pub(super) fn set(&self, id: ServerId, stage: HostStage) {
        let mut hosts = self.0.lock();
        if let Some(host) = hosts.iter_mut().flatten().find(|host| host.id == id) {
            host.stage = stage;
        }
    }
}

impl Drop for RunningScan {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_advances_through_libraries() {
        let reading = |finished_libraries, items, total| {
            HostStage::Reading {
                library: "Films".into(),
                finished_libraries,
                libraries: 4,
                items,
                total,
            }
            .percent()
        };
        assert_eq!(reading(0, 0, 0), 0);
        assert_eq!(reading(0, 500, 1000), 12);
        assert_eq!(reading(1, 0, 0), 25);
        assert_eq!(reading(3, 10, 10), 100);
        assert_eq!(HostStage::Failed("Offline").percent(), 100);
    }

    #[test]
    fn only_one_scan_runs_at_a_time() {
        let progress = ScanProgress::default();
        let running = progress.begin(&[]).unwrap();
        assert!(progress.begin(&[]).is_none());
        drop(running);
        assert!(progress.snapshot().is_none());
        assert!(progress.begin(&[]).is_some());
    }
}
