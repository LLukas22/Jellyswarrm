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
//! 1. **Store.** [`ItemStore`] turns items into compact records. Equal items
//!    are stored once.
//! 2. **List.** An [`ItemList`] collects the records. [`ItemList::finish`] puts
//!    them in order and makes a [`StoredListing`] with an [`Index`] over them.
//!    It holds nothing personal, so everybody who may see the same items can use
//!    it: [`StoredListing::for_viewer`] adds what somebody did with some of them.
//! 3. **Ask.** [`CatalogQuery`] interprets a client's request, and
//!    [`SearchRequest`] states what an index has to cover to answer it.
//!    [`Projection`] does the same for endpoints that do not return a listing.
//! 4. **Select.** If [`SearchRequest::accepts`] an index,
//!    [`StoredListing::search_positions`] finds the rows and
//!    [`StoredListing::render_search_page`] renders only the requested
//!    [page](RawPage).
//!
//! A [`SearchScope`] ties the steps together. It tells the items and fields a
//! listing was built with, so a request never reads rows that lack one it needs.
//! [`ScopeKeys`] identify the viewer and the sources. The caller keeps them next
//! to the listing, so that a request never reads what belongs to another viewer.
//!
//! # Where to look
//!
//! | To change | Start in |
//! |---|---|
//! | Which endpoint a path means, what identifies a query | `query` |
//! | Counts, hints, Next Up and other non-listing endpoints | `projection` |
//! | Filters, search and coverage rules | `search` |
//! | Genre and language options, home rows, seasons and episodes | `search/{facets,home,relations}` |
//! | Movie recommendations, and the names they need | `search/similar`, `credits` |
//! | Sort fields and default orders | `sort` |
//! | Collecting items | `item_list` |
//! | The rows everybody shares, alternate orders | `rows` |
//! | What one viewer did with the items | `personal` |
//! | Answering from a listing, rendering a page | `listing`, `page` |
//! | How records are shared, compressed and counted | `item_store` |
//! | Labels that tell copies on different servers apart | `presentation` |
//! | The format of an item list on disk | `saved` |
mod credits;
mod error;
mod item_list;
mod item_store;
mod listing;
mod page;
mod personal;
mod presentation;
mod projection;
mod query;
mod rows;
mod saved;
mod search;
mod sort;

pub use credits::{shorten_credits, CREDITS, CREDITS_SOURCES};
pub use error::CatalogError;
pub use item_list::ItemList;
pub use item_store::{ItemStore, PreparedItems, StoreStats};
pub use listing::StoredListing;
pub use page::{Pagination, RawPage, ResponseShape};
pub use presentation::{CatalogItem, ItemNamePolicy, ItemPresentation};
pub use projection::{Criteria, Projection, SearchHints};
pub use query::{
    asks_only_for_lists, has_only_presentation_parameters, CatalogEndpoint, CatalogQuery,
};
pub use saved::SavedItems;
pub use search::{
    no_item_counts, Index, Reason, Recommendation, ScopeKeys, SearchRequest, SearchScope,
    Selection, MAX_BOUNDED_ROW_LIMIT,
};
pub use sort::{SortKey, SortPolicy};
