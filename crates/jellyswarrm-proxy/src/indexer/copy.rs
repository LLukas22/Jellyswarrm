//! Tie each immutable library copy to the proxy's reconciliation clock and
//! track writes that its backend has yet to confirm.
use jellyswarrm_catalog::CatalogError;
use jellyswarrm_index::{Batch, LibraryCopy, PreparedPage};
use jellyswarrm_media::ItemsResponseVariants;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use super::{
    lock, next_revision,
    scan::{Pages, Scan, PAGE_SIZE},
};
use crate::{
    error::ApplicationError,
    media::storage::ReconciliationGeneration,
    servers::Server,
    services::Services,
    statistics::inventory::{Index, IndexedItem},
};

pub(super) struct SourceCopy {
    pub(super) data: Arc<LibraryCopy>,
    pub(super) version: u64,
    /// When the backend was last known to hold exactly this.
    as_of: Mutex<ReconciliationGeneration>,
    /// The first client write that is not in here because the backend could
    /// not be asked about it. The highest number if there is none.
    lacks: AtomicU64,
}

impl SourceCopy {
    pub(super) fn new(data: LibraryCopy, as_of: ReconciliationGeneration) -> Self {
        Self {
            data: Arc::new(data),
            version: next_revision(),
            as_of: Mutex::new(as_of),
            lacks: AtomicU64::new(u64::MAX),
        }
    }

    pub(super) fn as_of(&self) -> ReconciliationGeneration {
        *lock(&self.as_of)
    }

    /// The backend still held exactly this at `as_of`.
    pub(super) fn is_current(&self, as_of: ReconciliationGeneration) {
        *lock(&self.as_of) = as_of;
        self.lacks.store(u64::MAX, Ordering::Release);
    }

    /// The write numbered `write` and later ones are not in here.
    pub(super) fn missed(&self, write: u64) {
        self.lacks.fetch_min(write, Ordering::AcqRel);
    }

    /// Whether it can lack what an account did whose last write was `write`.
    pub(super) fn lacks(&self, write: u64) -> bool {
        self.lacks.load(Ordering::Acquire) <= write
    }

    /// Add what the admin statistics count to `index`.
    pub(super) fn index(&self, index: &mut Index) -> Result<(), CatalogError> {
        // Decoding everything at once would hold the library twice.
        for start in (0..self.data.len()).step_by(PAGE_SIZE) {
            let rows = start..self.data.len().min(start + PAGE_SIZE);
            let items = self.data.items().media_items(rows.clone());
            for (item, row) in items.zip(rows) {
                let item = IndexedItem::new(&self.data.id(row).to_string(), &item?);
                index.extend(item.map(|item| (item.id().to_owned(), item)));
            }
        }
        Ok(())
    }
}

/// A complete scan, with the generation taken before its first request.
pub(super) struct ScanBatch {
    pub(super) data: Batch,
    pub(super) requests: usize,
    pub(super) as_of: ReconciliationGeneration,
}

impl ScanBatch {
    /// Read `request` to its end. A page of a changing library can make this
    /// fail, and a later attempt succeed.
    pub(super) async fn read(
        state: &Services,
        server: &Server,
        request: reqwest::Request,
    ) -> Result<Self, ApplicationError> {
        let store = &state.indexer.store;
        let mut batch = Self {
            data: Batch::new(Arc::clone(store)),
            requests: 0,
            as_of: state.media_storage.begin_media_reconciliation().await?,
        };
        let scan = Scan {
            state,
            server,
            request,
            // Listings hold no delivery URLs, which would need one.
            token: None,
            pages: Pages::Translated,
        };
        let store = Arc::clone(store);
        let prepare =
            move |page: ItemsResponseVariants| Ok(PreparedPage::new(&store, page.into_items())?);
        scan.run(prepare, |ids, page| {
            batch.requests += 1;
            batch.data.append(ids, page);
        })
        .await?;
        Ok(batch)
    }

    pub(super) fn finish(self, grouped: Option<usize>) -> Arc<SourceCopy> {
        Arc::new(SourceCopy::new(
            LibraryCopy::new(self.data, grouped),
            self.as_of,
        ))
    }
}
