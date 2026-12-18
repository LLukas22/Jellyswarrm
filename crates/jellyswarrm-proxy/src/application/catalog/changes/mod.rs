//! Per-source refresh decisions for inventories and home windows. A successful
//! fetch establishes a baseline. Probes and notifications can verify earlier
//! inputs for presentation, but cannot establish inventory evidence.
mod retained;
mod socket;
use crate::protocol::models::ItemsResponseVariants;
use retained::Source;

use super::{library_resolution::CatalogFetchTarget, query::CatalogQuery};
use crate::application::request::response::execute_json_request;
use chrono::{DateTime, Utc};
use futures_util::future::join_all;
pub(super) use socket::Monitors;
use socket::Signal;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

const RECONCILE_AFTER: Duration = Duration::from_secs(1800);

// A retained input keeps the time of its own scan, even if its compressed
// bytes are dropped for lack of space when the next listing is admitted.
#[derive(Clone)]
struct Scan {
    started: Instant,
    count: usize,
    source: Option<Source>,
}

struct Mark {
    signal: Arc<Signal>,
    epoch: AtomicU64,
    claimed: AtomicU64,
    scan: Option<Scan>,
}

pub(super) struct Baseline {
    marks: Vec<Mark>,
    bytes: usize,
}

impl Baseline {
    #[cfg(test)]
    pub(super) fn age_sources(&mut self, elapsed: Duration) {
        for scan in self.marks.iter_mut().filter_map(|mark| mark.scan.as_mut()) {
            scan.started -= elapsed;
        }
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn dirty(&self) -> bool {
        self.marks.iter().any(|m| {
            let epoch = m.epoch.load(Ordering::Relaxed);
            let current = m.signal.read();
            current != epoch && !(epoch == 0 && current == 1)
        })
    }

    // Consume a notification once per snapshot, even if a refresh fails.
    pub(super) fn claim_change(&self) -> bool {
        self.marks.iter().fold(false, |dirty, mark| {
            let current = mark.signal.read();
            let previous = mark.claimed.swap(current, Ordering::Relaxed);
            dirty || current != previous && !(previous == 0 && current == 1)
        })
    }
}

// UserViews and home windows have no equivalent timestamp probe. Only
// trust a continuous stream for a short interval, then verify by reading.
const WINDOW_RECHECK: Duration = Duration::from_secs(120);

/// What can show that a listing is unchanged, decided from its query.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tracking {
    None,
    Inventory,
    Window,
    Stream,
}

enum Check {
    AlwaysFetch,
    /// A home window or library root, trusted for [`WINDOW_RECHECK`].
    Events,
    /// A directory without a timestamp probe. Only a stream that stayed
    /// connected without a library event vouches for it.
    Stream,
    Inventory(Probe),
}

// Each input corresponds to one ordered (backend account, parent) in the
// snapshot key. Its fetch task alone publishes the scan for the next merge.
struct Input {
    signal: Arc<Signal>,
    epoch: u64,
    check: Check,
    reuse: OnceLock<Scan>,
    scanned: OnceLock<Scan>,
}

pub(super) struct Plan {
    inputs: Vec<Input>,
    started: Instant,
    per_source: usize,
    client: reqwest::Client,
}

impl Plan {
    pub(super) fn new(
        monitors: &Monitors,
        client: &reqwest::Client,
        targets: &[CatalogFetchTarget],
        query: &CatalogQuery,
        tracking: Tracking,
        budget: u64,
    ) -> Arc<Self> {
        let has_parent = query
            .parameters()
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("ParentId"));
        let inputs = targets
            .iter()
            .map(|target| {
                let signal = monitors.watch(target);
                let epoch = signal.read();
                let resolved = !has_parent || target.parent.is_some();
                let check = match tracking {
                    Tracking::Inventory if resolved => Check::Inventory(Probe::new(target, query)),
                    Tracking::Window => Check::Events,
                    // A directory scan started without a connected socket can
                    // never be verified later. Skip retaining and compressing it.
                    Tracking::Stream if resolved && epoch % 2 == 1 => Check::Stream,
                    _ => Check::AlwaysFetch,
                };
                Input {
                    epoch,
                    signal,
                    check,
                    reuse: OnceLock::new(),
                    scanned: OnceLock::new(),
                }
            })
            .collect();
        let per_source = if targets.len() > 1 {
            (budget / 8).min(16 * 1024 * 1024) as usize / targets.len()
        } else {
            0
        };
        Arc::new(Self {
            inputs,
            per_source,
            started: Instant::now(),
            client: client.clone(),
        })
    }

    pub(super) fn playback(&self) -> u64 {
        self.inputs
            .iter()
            .map(|i| i.signal.playback.load(Ordering::Acquire))
            .max()
            .unwrap_or_default()
    }

    /// Whether a directory source is kept so that another server's change
    /// does not scan it again.
    pub(super) fn keeps_directory(&self, index: usize) -> bool {
        matches!(self.inputs[index].check, Check::Stream)
    }

    pub(super) fn record(&self, index: usize, count: usize) {
        let _ = self.inputs[index].scanned.set(Scan {
            count,
            started: self.started,
            source: None,
        });
    }

    pub(super) fn capture_listing(
        &self,
        index: usize,
        listing: &super::item_store::StoredListing,
        counted: bool,
    ) {
        let input = &self.inputs[index];
        if matches!(input.check, Check::AlwaysFetch)
            || (!counted && matches!(input.check, Check::Inventory(_)))
        {
            return;
        }
        let _ = input.scanned.set(Scan {
            started: self.started,
            count: listing.len(),
            source: Source::encode_listing(listing, self.per_source, counted),
        });
    }

    pub(super) async fn capture(
        &self,
        index: usize,
        response: ItemsResponseVariants,
    ) -> Result<ItemsResponseVariants, crate::application::error::ApplicationError> {
        let input = &self.inputs[index];
        match input.check {
            Check::AlwaysFetch => return Ok(response),
            Check::Inventory(_) if matches!(response, ItemsResponseVariants::Bare(_)) => {
                return Ok(response)
            }
            _ => {}
        }
        let limit = self.per_source;
        let count = response.len();
        let encode = move || (Source::encode(&response, limit), response);
        let (source, response) = if limit > 0 && count > super::request_policy::UPSTREAM_PAGE_SIZE {
            tokio::task::spawn_blocking(encode)
                .await
                .map_err(|e| crate::application::error::ApplicationError::Internal(e.into()))?
        } else {
            encode()
        };
        let _ = input.scanned.set(Scan {
            started: self.started,
            count,
            source,
        });
        Ok(response)
    }

    pub(super) async fn restore(&self, index: usize) -> Option<ItemsResponseVariants> {
        let input = &self.inputs[index];
        let scan = input.reuse.get()?;
        let source = scan.source.clone()?;
        let response = if scan.count > super::request_policy::UPSTREAM_PAGE_SIZE {
            tokio::task::spawn_blocking(move || source.decode())
                .await
                .ok()??
        } else {
            source.decode()?
        };
        if input.signal.read() != input.epoch {
            return None;
        }
        let _ = input.scanned.set(scan.clone());
        Some(response)
    }

    pub(super) fn baseline(&self, available: usize) -> Baseline {
        // Never displace the finished listing to accommodate optional inputs.
        let mut bytes = 0;
        let marks = self
            .inputs
            .iter()
            .map(|input| {
                let mut scan = input.scanned.get().cloned();
                if let Some(scan) = &mut scan {
                    let size = scan.source.as_ref().map_or(0, Source::size);
                    if size <= available - bytes {
                        bytes += size;
                    } else {
                        scan.source = None;
                    }
                }
                Mark {
                    signal: input.signal.clone(),
                    epoch: AtomicU64::new(input.epoch),
                    claimed: AtomicU64::new(input.epoch),
                    scan,
                }
            })
            .collect();
        Baseline { marks, bytes }
    }

    /// Stage verified inputs for this build. If every source checks out,
    /// keep the finished listing and skip the entire merge.
    pub(super) async fn unchanged(&self, old: &Baseline) -> bool {
        if old.marks.is_empty() || old.marks.len() != self.inputs.len() {
            return false;
        }
        let checks = self
            .inputs
            .iter()
            .zip(&old.marks)
            .map(|(input, before)| async move {
                let Some(scan) = &before.scan else {
                    return false;
                };
                if !input.clean(&self.client, before, scan).await {
                    return false;
                }
                if scan.source.is_some() {
                    let _ = input.reuse.set(scan.clone());
                }
                true
            });
        join_all(checks).await.into_iter().all(|ok| ok)
    }
}

impl Input {
    async fn clean(&self, client: &reqwest::Client, before: &Mark, scan: &Scan) -> bool {
        if !Arc::ptr_eq(&before.signal, &self.signal) {
            return false;
        }
        let max_age = match self.check {
            Check::AlwaysFetch => return false,
            Check::Events => WINDOW_RECHECK,
            Check::Stream | Check::Inventory(_) => RECONCILE_AFTER,
        };
        if scan.started.elapsed() >= max_age {
            return false;
        }
        let epoch = self.signal.read();
        let observed = before.epoch.load(Ordering::Relaxed);
        if observed == epoch && epoch % 2 == 1 {
            return true;
        }
        if observed != epoch && !(observed == 0 && epoch == 1) {
            return false;
        }
        let Check::Inventory(probe) = &self.check else {
            return false;
        };
        let clean = matches!(
            tokio::time::timeout(
                Duration::from_secs(4),
                probe.check(client, scan.started, scan.count)
            )
            .await,
            Ok(Some(true))
        );
        // A stream opened during the cold scan needs one successful probe
        // before its silence can certify the time since that scan.
        if clean && epoch == 1 {
            before.epoch.store(epoch, Ordering::Relaxed);
        }
        clean && self.signal.read() == epoch
    }
}

// Request credentials live only in the pending build, never in the baseline.
struct Probe {
    base: String,
    auth: String,
    params: Vec<(String, String)>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Sample {
    items: Vec<serde::de::IgnoredAny>,
    total_record_count: Option<usize>,
}

impl Probe {
    fn new(target: &CatalogFetchTarget, query: &CatalogQuery) -> Self {
        let mut params = vec![
            ("UserId".into(), target.session.original_user_id.clone()),
            ("Recursive".into(), "true".into()),
            ("Limit".into(), "1".into()),
            ("EnableImages".into(), "false".into()),
            ("EnableUserData".into(), "false".into()),
        ];
        if let Some(parent) = &target.parent {
            params.push(("ParentId".into(), parent.backend.as_str().to_owned()));
        }
        params.extend(
            query
                .parameters()
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("IncludeItemTypes"))
                .cloned(),
        );
        // Count what the scan of a whole library counts.
        if !params
            .iter()
            .any(|(key, _)| super::request_policy::narrows_library(key))
        {
            let (key, value) = super::request_policy::UNGROUPED;
            params.push((key.into(), value.into()));
        }
        Self {
            base: target.server.url.as_str().trim_end_matches('/').to_owned(),
            auth: target.session.to_authorization().to_header_value(),
            params,
        }
    }

    async fn check(
        &self,
        client: &reqwest::Client,
        started: Instant,
        count: usize,
    ) -> Option<bool> {
        #[derive(serde::Deserialize)]
        struct Clock {
            #[serde(rename = "RequestReceptionTime")]
            received: DateTime<Utc>,
        }
        let get = |path| {
            client
                .get(format!("{}/{path}", self.base))
                .header(reqwest::header::AUTHORIZATION, &self.auth)
        };
        // Use the backend's clock and overlap the start of the *scan*, even
        // after multiple skipped refreshes. A timestamp alone misses deletes.
        let clock: Clock = execute_json_request(client, get("GetUtcTime").build().ok()?)
            .await
            .ok()?;
        let since = clock.received.checked_sub_signed(
            chrono::Duration::from_std(started.elapsed() + Duration::from_secs(2)).ok()?,
        )?;
        let items = || get("Items").query(&self.params);
        let totals = items()
            .query(&[("EnableTotalRecordCount", "true")])
            .build()
            .ok()?;
        let edits = items()
            .query(&[
                ("EnableTotalRecordCount", "false"),
                ("MinDateLastSaved", &since.to_rfc3339()),
            ])
            .build()
            .ok()?;
        let (total, changed) = tokio::try_join!(
            execute_json_request::<Sample>(client, totals),
            execute_json_request::<Sample>(client, edits)
        )
        .ok()?;
        Some(
            total.total_record_count == Some(count)
                && total.items.len() == count.min(1)
                && changed.items.is_empty(),
        )
    }
}
