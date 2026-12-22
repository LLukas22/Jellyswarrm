//! Scans that reuse the item data other viewers' scans left behind.
//!
//! The records themselves, and what of an item belongs to its viewer, are
//! [`jellyswarrm_catalog::SharedRecords`]. This module turns that into backend
//! requests. Once one viewer's listing registered a library's items, the next
//! scan of any viewer is "lean": the backend returns only the base item, its
//! `Etag` and the fields whose value depends on the viewer, without images.
//! Items whose `Etag` still matches their record need nothing else and skip
//! translation. Small changes fetch just the affected IDs. Otherwise the
//! whole page is fetched again.
//!
//! Records are only registered for scans built with the shared listing
//! token or none, so they never hold a caller's credentials.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use jellyswarrm_catalog::{Assembled, Identity, ItemStore, SharedRecords};
use jellyswarrm_media::{MediaItem, ServerId};

use crate::{
    index::snapshots::SHARED_TOKEN,
    protocol::url::{ensure_query_list_values, remove_query},
};

/// Query parameters a lean scan replaces or, for those that only shape image
/// fields, omits.
const FULL_SCAN_PARAMETERS: &[&str] = &[
    "Fields",
    "EnableImages",
    "EnableImageTypes",
    "ImageTypeLimit",
];

pub(crate) struct SharedItems {
    /// Registers the records, with the listings' records.
    store: Arc<ItemStore>,
    /// Listings are not cached: scans never go lean.
    disabled: bool,
}

impl SharedItems {
    pub(crate) fn new(store: Arc<ItemStore>, disabled: bool) -> Self {
        Self { store, disabled }
    }

    /// Plan a scan of `request`, a backend request with its final query.
    /// `context` covers everything besides the request that shapes the
    /// translated items. `None` when the scan cannot share item data: delivery
    /// URLs carry its `token`, and only the shared listing token, or none, can
    /// be handed to other viewers.
    pub(super) fn plan(
        &self,
        server: ServerId,
        request: &reqwest::Request,
        context: u64,
        token: Option<&str>,
    ) -> Option<SharedScan> {
        if self.disabled || token.is_some_and(|token| token != SHARED_TOKEN) {
            return None;
        }
        let records = SharedRecords::for_scan(server, request.url(), context)?;
        let mut full = request.try_clone()?;
        ensure_query_list_values(full.url_mut(), "Fields", SharedRecords::FIELDS);
        let lean = records
            .exist_in(&self.store)
            .then(|| lean_request(&full, &records.lean_fields()))
            .flatten();
        Some(SharedScan {
            records,
            full,
            lean_pages: AtomicBool::new(lean.is_some()),
            lean,
        })
    }

    /// Stop finding registered records, for example because a backend's
    /// address changed. Listings that point at them keep serving them.
    pub(crate) fn clear(&self) {
        self.store.forget_identities();
    }

    /// Registered records.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.store.stats().keyed
    }
}

/// `full` asking for `fields` alone, without images.
fn lean_request(full: &reqwest::Request, fields: &str) -> Option<reqwest::Request> {
    let mut lean = full.try_clone()?;
    remove_query(lean.url_mut(), FULL_SCAN_PARAMETERS);
    lean.url_mut()
        .query_pairs_mut()
        .append_pair("Fields", fields)
        .append_pair("EnableImages", "false");
    Some(lean)
}

/// One scan's use of shared records.
pub(super) struct SharedScan {
    /// How the scan's items are registered.
    pub(super) records: SharedRecords,
    /// The scan's request, asking for [`SharedRecords::FIELDS`] as well.
    full: reqwest::Request,
    /// The lean request, if records for this shape exist.
    lean: Option<reqwest::Request>,
    /// Pages are still requested lean. Cleared once a lean page turned out
    /// mostly unknown.
    lean_pages: AtomicBool,
}

impl SharedScan {
    /// The request to page through: lean while records are expected to cover
    /// the listing, otherwise full.
    pub(super) fn request(&self) -> (bool, &reqwest::Request) {
        match &self.lean {
            Some(lean) if self.is_lean() => (true, lean),
            _ => (false, &self.full),
        }
    }

    pub(super) fn full_request(&self) -> &reqwest::Request {
        &self.full
    }

    fn is_lean(&self) -> bool {
        self.lean_pages.load(Ordering::Relaxed)
    }

    /// Complete an untranslated lean page from the registered records. Gives
    /// up on the remaining lean pages if most items were unknown.
    pub(super) fn assemble(
        &self,
        shared: &SharedItems,
        items: Vec<MediaItem>,
        identities: Vec<Option<Identity>>,
    ) -> Assembled {
        let assembled = self.records.assemble(&shared.store, items, identities);
        if matches!(assembled, Assembled::Unknown) {
            self.lean_pages.store(false, Ordering::Relaxed);
        }
        assembled
    }
}

#[cfg(test)]
mod tests {
    use jellyswarrm_catalog::{Pagination, StoredListing};
    use serde_json::json;

    use super::*;

    fn item(value: serde_json::Value) -> MediaItem {
        serde_json::from_value(value).unwrap()
    }

    fn request(query: &str) -> reqwest::Request {
        reqwest::Request::new(
            reqwest::Method::GET,
            format!("http://backend/Items?{query}").parse().unwrap(),
        )
    }

    fn user_data(played: bool) -> serde_json::Value {
        json!({"PlaybackPositionTicks": 0, "PlayCount": u8::from(played), "IsFavorite": false,
               "Played": played, "Key": "k", "ItemId": "b1"})
    }

    /// Register a translated full page in a new listing, as a scan does.
    fn register(
        store: &Arc<ItemStore>,
        scan: &SharedScan,
        mut items: Vec<MediaItem>,
        translate: impl Fn(&mut MediaItem),
    ) -> StoredListing {
        let identities = scan.records.identify(&mut items);
        items.iter_mut().for_each(translate);
        let prepared = store
            .prepare(items, Some(scan.records.records(identities)), |_| {
                Default::default()
            })
            .unwrap();
        let mut listing = StoredListing::new(Arc::clone(store));
        listing.extend_prepared(prepared);
        listing
    }

    #[test]
    fn full_scans_merge_record_fields_into_the_client_list_once() {
        let shared = SharedItems::new(Arc::default(), false);
        let request = request("Fields=Overview,datecreated&X-Future=a&fields=ETAG&x-future=b");
        let scan = shared.plan(ServerId::new(1), &request, 0, None).unwrap();
        assert_eq!(
            scan.full_request().url().query(),
            Some("X-Future=a&x-future=b&Fields=Overview%2Cdatecreated%2CETAG%2CSortName")
        );
    }

    #[test]
    fn lean_scans_ask_only_for_viewer_fields_and_reuse_records() {
        let store = Arc::<ItemStore>::default();
        let shared = SharedItems::new(Arc::clone(&store), false);
        let server = ServerId::new(1);
        let query = "ParentId=p&Fields=Overview,ChildCount,CanDownload,RecursiveItemCount&EnableImageTypes=Primary&SortBy=SortName";
        let first = shared.plan(server, &request(query), 0, None).unwrap();
        assert!(!first.is_lean());
        assert!(first.full_request().url().as_str().contains("Etag"));
        // A backend item, then translated: its ID becomes a virtual one.
        let backend_item = |etag: &str, overview: &str| {
            item(json!({
                "Id": "b1", "Type": "Series", "Name": "Show", "Overview": overview,
                "ChildCount": 3, "RecursiveItemCount": 30, "CanDownload": true, "Etag": etag,
                "ImageTags": {"Primary": "img"},
                "ImageBlurHashes": {"Primary": {"img": "hash"}, "Backdrop": {"b": "hash"}},
                "UserData": user_data(false)
            }))
        };
        let translate = |item: &mut MediaItem| {
            assert!(item.etag.is_none());
            item.id = "v1".into();
            item.can_download = Some(false);
        };
        let listing = register(
            &store,
            &first,
            vec![backend_item("tag-1", "Plot")],
            translate,
        );
        assert_eq!(shared.len(), 1);
        let rendered = listing.page(Pagination::unbounded());
        assert_eq!(rendered[0]["UserData"]["Played"], false);
        assert_eq!(rendered[0]["ChildCount"], 3);

        // Same shape, another sort and another viewer: lean.
        let second = shared
            .plan(
                server,
                &request("SortBy=DateCreated&EnableImageTypes=Primary&Fields=RecursiveItemCount,CanDownload,ChildCount,Overview&ParentId=p"),
                0,
                None,
            )
            .unwrap();
        let lean = second.request().1.url().clone();
        let pairs = lean.query_pairs().collect::<Vec<_>>();
        assert!(pairs.contains(&("Fields".into(), "Etag,ChildCount,RecursiveItemCount".into())));
        assert!(pairs.contains(&("EnableImages".into(), "false".into())));
        assert!(!pairs.iter().any(|(key, _)| key == "EnableImageTypes"));
        let mut page = vec![item(json!({
            "Id": "b1", "Type": "Series", "Name": "Show", "ChildCount": 2,
            "RecursiveItemCount": 20, "Etag": "tag-1",
            "ImageBlurHashes": {"Primary": {"img": "hash"}},
            "UserData": user_data(true)
        }))];
        let identities = second.records.identify(&mut page);
        let Assembled::Complete(page, records) = second.assemble(&shared, page, identities) else {
            panic!("known item");
        };
        let assembled = serde_json::to_value(&page[0]).unwrap();
        assert_eq!(assembled["Id"], "v1");
        assert_eq!(assembled["Overview"], "Plot");
        assert_eq!(assembled["CanDownload"], false);
        assert_eq!(assembled["ImageTags"]["Primary"], "img");
        assert_eq!(assembled["ImageBlurHashes"]["Backdrop"]["b"], "hash");
        assert_eq!(assembled["ChildCount"], 2);
        assert_eq!(assembled["RecursiveItemCount"], 20);
        assert_eq!(assembled["UserData"]["Played"], true);
        assert!(assembled.get("Etag").is_none());

        // The second viewer's listing points at the same record and adds
        // only their own values.
        let before = store.stats();
        let prepared = store
            .prepare(page, Some(records), |_| Default::default())
            .unwrap();
        let mut other = StoredListing::new(Arc::clone(&store));
        other.extend_prepared(prepared);
        assert_eq!(store.stats().keyed, 1);
        assert_eq!(store.stats().records, before.records + 1);
        let rendered = other.page(Pagination::unbounded());
        assert_eq!(rendered[0], assembled);

        // A changed item is not assembled, and most items unknown ends lean
        // paging for the rest of the scan.
        let mut changed = vec![item(json!({"Id": "b1", "Type": "Series", "Etag": "tag-2"}))];
        let identities = second.records.identify(&mut changed);
        assert!(matches!(
            second.assemble(&shared, changed, identities),
            Assembled::Unknown
        ));
        assert!(!second.is_lean());

        // Fetching the new version in full replaces the record in place:
        // both earlier listings serve it, each with its viewer's values.
        let third = register(
            &store,
            &second,
            vec![backend_item("tag-2", "New plot")],
            translate,
        );
        assert_eq!(store.stats().keyed, 1);
        for (listing, played, child_count) in [(&listing, false, 3), (&other, true, 2)] {
            let rendered = listing.page(Pagination::unbounded());
            assert_eq!(rendered[0]["Overview"], "New plot");
            assert_eq!(rendered[0]["UserData"]["Played"], played);
            assert_eq!(rendered[0]["ChildCount"], child_count);
        }
        drop((listing, other, third));
        assert_eq!(store.stats(), Default::default());
        assert!(!shared
            .plan(server, &request(query), 0, None)
            .unwrap()
            .is_lean());

        // Streams follow each viewer's language preferences.
        assert!(shared
            .plan(server, &request("Fields=Overview,mediasources"), 0, None)
            .is_none());

        // Another translation context or a caller's own token shares nothing.
        let _listing = register(
            &store,
            &first,
            vec![backend_item("tag-1", "Plot")],
            translate,
        );
        assert!(shared
            .plan(server, &request(query), 0, None)
            .unwrap()
            .is_lean());
        assert!(!shared
            .plan(server, &request(query), 1, None)
            .unwrap()
            .is_lean());
        let own = shared.plan(server, &request(query), 0, Some("caller"));
        assert!(own.is_none());
        // Forgotten identities are not found again.
        shared.clear();
        assert!(!shared
            .plan(server, &request(query), 0, None)
            .unwrap()
            .is_lean());
    }
}
