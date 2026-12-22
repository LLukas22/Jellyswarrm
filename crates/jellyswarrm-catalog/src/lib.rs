//! Listings of media items, kept in memory, and the index that answers other
//! requests from them.
//!
//! A media server lists a library slowly and in full. This crate keeps the
//! result, so that one complete listing of a library also answers its sorted,
//! filtered and searched variants, a show's seasons and episodes, and the home
//! rows. It does no I/O: the caller fetches and translates the items, decides
//! who may read a listing and how long it stays valid.
//!
//! # From items to an answer
//!
//! 1. **Store.** [`ItemStore`] turns items into compact records. Equal items,
//!    and items [shared between viewers](SharedRecords), are stored once.
//! 2. **List.** A [`StoredListing`] is an ordered list of those records plus
//!    each viewer's own values. [`StoredListing::finish`] sorts the collected
//!    rows and builds the [`Index`] over them.
//! 3. **Ask.** [`CatalogQuery`] interprets a client's request, and
//!    [`SearchRequest`] states what an index has to cover to answer it.
//!    [`Projection`] does the same for endpoints that do not return a listing.
//! 4. **Select.** If [`SearchRequest::accepts`] an index,
//!    [`StoredListing::search_positions`] finds the rows and
//!    [`StoredListing::render_search_page`] renders only the requested
//!    [page](RawPage).
//!
//! A [`SearchScope`] ties the steps together. It identifies the viewer,
//! sources and fields a listing was built for, so a request never reads rows
//! that belong to another viewer or lack a field it needs.
//!
//! # Where to look
//!
//! | To change | Start in |
//! |---|---|
//! | Which endpoint a path means, what identifies a query | `query` |
//! | Counts, hints, Next Up and other non-listing endpoints | `projection` |
//! | Filters, search and coverage rules | `search` |
//! | Genre and language options, home rows, seasons and episodes | `search/{facets,home,relations}` |
//! | Sort fields and default orders | `sort` |
//! | Row order, viewer overlays, rendering a page | `listing`, `page` |
//! | How records are shared, compressed and counted | `item_store`, `shared_records` |
//! | Labels that tell copies on different servers apart | `presentation` |
//! | The format of a listing on disk | `saved` |
mod error;
mod item_store;
mod listing;
mod page;
mod presentation;
mod projection;
mod query;
mod saved;
mod search;
mod shared_records;
mod sort;

pub use error::CatalogError;
pub use item_store::{ItemStore, PreparedItems, StoreStats};
pub use listing::StoredListing;
pub use page::{Pagination, RawPage, ResponseShape};
pub use presentation::{CatalogItem, ItemNamePolicy, ItemPresentation};
pub use projection::{Criteria, Projection, SearchHints};
pub use query::{has_only_presentation_parameters, CatalogEndpoint, CatalogQuery};
pub use saved::SavedListing;
pub use search::{Index, SearchRequest, SearchScope, Selection, MAX_BOUNDED_ROW_LIMIT};
pub use shared_records::{Assembled, Identity, PageRecords, SharedRecords};
pub use sort::{SortKey, SortPolicy};
