//! Item data shared by every viewer of a backend.
//!
//! Each viewer's listing must come from their own backend account, which
//! decides what they may see and holds their watched state. The rest of an
//! item is the same for every viewer, so every listing of an item points at
//! one record in the item store's registry, keyed by backend, response shape
//! and backend ID. Each listing adds only an overlay with what belongs to its
//! viewer.
//!
//! Once one viewer's listing registered a library's items, the next scan of
//! any viewer is "lean": the backend returns only the base item, its `Etag`
//! and the fields whose value depends on the viewer, without images. Items
//! whose `Etag` still matches their record need nothing else and skip
//! translation. Small changes fetch just the affected IDs. Otherwise the
//! whole page is fetched again. New versions replace records in place, so every
//! listing pointing at them serves the newest data at once. Checked against
//! Jellyfin: items only differ between accounts in `UserData`, the counts
//! and `CanDelete` the lean scan asks for, and in media streams, which
//! follow each viewer's language preferences, so listings that ask for those
//! are not shared.
//!
//! Records are only registered for scans built with the shared listing
//! token or none, so they never hold a caller's credentials, and are keyed
//! by the response shape: the requested fields, image options and everything
//! that shapes translation. They live as long as a listing references them.
use super::item_store::{Encoded, ItemKey, ItemStore};
use crate::{
    domain::ids::ServerId, protocol::models::MediaItem, protocol::url::ensure_query_list_value,
};
use std::{
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

/// Fields whose value depends on the viewer or can change without the item's
/// `Etag` changing. A lean scan still asks for those the client asked for.
/// `CanDownload` is not among them: translation always disables it.
const VIEWER_FIELDS: &[&str] = &[
    "CanDelete",
    "ChildCount",
    "RecursiveItemCount",
    "DateLastMediaAdded",
    "SpecialFeatureCount",
];
const USER_DATA: &str = "UserData";
/// Fields that reflect the viewer's settings throughout, such as the audio
/// and subtitle streams chosen by their language preferences. Listings that
/// ask for them are not shared.
const PERSONAL_FIELDS: &[&str] = &["MediaSources", "MediaStreams"];
/// Viewer fields kept in an item's untyped fields, which translation leaves
/// unchanged.
const PASSED_VIEWER_FIELDS: &[&str] = &[
    "RecursiveItemCount",
    "DateLastMediaAdded",
    "SpecialFeatureCount",
];
/// Query parameters that only shape image fields, which a lean scan omits.
const IMAGE_PARAMETERS: &[&str] = &["EnableImageTypes", "ImageTypeLimit"];
/// Parameters that shape each item of a response. Everything else selects or
/// orders items, which the viewer's own lean scan decides.
const SHAPE_PARAMETERS: &[&str] = &[
    "Fields",
    "EnableImages",
    "EnableImageTypes",
    "ImageTypeLimit",
    "EnableUserData",
];
const ETAG: &str = "Etag";
/// Fields the proxy asks for when it sorts by them.
const SORT_FIELDS: &[&str] = &["SortName", "DateCreated"];
/// A lean page with more unknown items than this share is not worth
/// assembling: the rest of the scan fetches full pages.
const MAX_MISS_RATIO: f64 = 0.5;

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
    /// translated items, and `shared` whether the scan's items can hold no
    /// caller's credentials. `None` when the scan cannot share item data.
    pub(super) fn plan(
        &self,
        server: ServerId,
        request: &reqwest::Request,
        context: u64,
        shared: bool,
    ) -> Option<SharedScan> {
        if !shared || self.disabled {
            return None;
        }
        let mut full = request.try_clone()?;
        let client_fields = list_values(full.url(), "Fields");
        if client_fields.iter().any(|field| {
            PERSONAL_FIELDS
                .iter()
                .any(|personal| personal.eq_ignore_ascii_case(field))
        }) {
            return None;
        }
        let client_etag = client_fields
            .iter()
            .any(|field| field.eq_ignore_ascii_case(ETAG));
        let viewer_fields = VIEWER_FIELDS
            .iter()
            .copied()
            .filter(|viewer| {
                client_fields
                    .iter()
                    .any(|field| viewer.eq_ignore_ascii_case(field))
            })
            .collect::<Vec<_>>();
        ensure_query_list_value(full.url_mut(), "Fields", ETAG);
        // Sorting adds the fields it sorts by. Asking for all of them keeps
        // every sort of a library on the same records.
        for field in SORT_FIELDS {
            ensure_query_list_value(full.url_mut(), "Fields", field);
        }
        let shape = shape(server, full.url(), context);
        let lean = self.store.has_shape(server, shape).then(|| {
            let mut lean = full.try_clone()?;
            let fields = std::iter::once(ETAG)
                .chain(viewer_fields.iter().copied())
                .collect::<Vec<_>>()
                .join(",");
            let pairs = lean
                .url()
                .query_pairs()
                .filter(|(key, _)| {
                    !key.eq_ignore_ascii_case("Fields")
                        && !key.eq_ignore_ascii_case("EnableImages")
                        && !IMAGE_PARAMETERS
                            .iter()
                            .any(|parameter| key.eq_ignore_ascii_case(parameter))
                })
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect::<Vec<_>>();
            lean.url_mut()
                .query_pairs_mut()
                .clear()
                .extend_pairs(pairs)
                .append_pair("Fields", &fields)
                .append_pair("EnableImages", "false");
            Some(lean)
        });
        let lean = lean.flatten();
        Some(SharedScan {
            server,
            shape,
            client_etag,
            personal: std::iter::once(USER_DATA).chain(viewer_fields).collect(),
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

/// One scan's use of shared records.
pub(super) struct SharedScan {
    server: ServerId,
    shape: u64,
    /// The client asked for `Etag` itself, so it stays in the items.
    client_etag: bool,
    /// Fields of each item that belong to the viewer and go to the
    /// listing's overlay instead of the shared record.
    personal: Arc<[&'static str]>,
    /// The scan's request, asking for `Etag` as well.
    full: reqwest::Request,
    /// The lean request, if records for this shape exist.
    lean: Option<reqwest::Request>,
    /// Pages are still requested lean. Cleared once a lean page turned out
    /// mostly unknown.
    lean_pages: AtomicBool,
}

/// An item as the backend identifies it, before translation.
pub(super) struct Identity {
    key: ItemKey,
    /// Hash of the backend's `Etag`.
    etag: u64,
}

/// A translated page's registry identities, for the item store.
pub(super) struct PageRecords {
    /// Fields that go to the viewer's overlay.
    pub(super) personal: Arc<[&'static str]>,
    /// Per item, in page order: its identity, if the backend sent an `Etag`.
    pub(super) items: Vec<Option<ItemRecord>>,
}

pub(super) struct ItemRecord {
    pub(super) key: ItemKey,
    pub(super) etag: u64,
    /// The registered record the item was completed from, if any.
    pub(super) known: Option<Encoded>,
}

/// What became of a lean page.
pub(super) enum Assembled {
    /// Every item was known: the translated page with the viewer's values,
    /// and the records it was completed from.
    Complete(Vec<MediaItem>, PageRecords),
    /// Slots in this partially translated page that still hold backend items.
    Repair(Vec<MediaItem>, PageRecords, Vec<usize>),
    /// A reliable repair by ID is unavailable.
    Incomplete,
}

impl PageRecords {
    pub(super) fn matches(&self, index: usize, identity: &Option<Identity>) -> bool {
        matches!((&self.items[index],identity), (Some(record),Some(id)) if record.key == id.key && record.etag == id.etag)
    }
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

    pub(super) fn is_lean(&self) -> bool {
        self.lean_pages.load(Ordering::Relaxed)
    }

    /// Note each untranslated item's backend ID and `Etag`. The tag leaves the
    /// item unless the client asked for it: translation would map every tag
    /// to an ID.
    pub(super) fn identify(&self, items: &mut [MediaItem]) -> Vec<Option<Identity>> {
        items
            .iter_mut()
            .map(|item| {
                let etag = if self.client_etag {
                    item.etag.clone()
                } else {
                    item.etag.take()
                };
                etag.map(|etag| Identity {
                    key: ItemKey::new(self.server, self.shape, &item.id),
                    etag: etag_hash(&etag),
                })
            })
            .collect()
    }

    /// The identities of a page fetched in full, for registering its
    /// translated items.
    pub(super) fn records(&self, identities: Vec<Option<Identity>>) -> PageRecords {
        PageRecords {
            personal: Arc::clone(&self.personal),
            items: identities
                .into_iter()
                .map(|identity| {
                    identity.map(|Identity { key, etag }| ItemRecord {
                        key,
                        etag,
                        known: None,
                    })
                })
                .collect(),
        }
    }

    /// Build the translated page for an untranslated lean page from the
    /// registered records, with the viewer's own `UserData` and viewer
    /// fields. Gives up on the remaining lean pages if most items were
    /// unknown.
    pub(super) fn assemble(
        &self,
        shared: &SharedItems,
        items: Vec<MediaItem>,
        identities: Vec<Option<Identity>>,
    ) -> Assembled {
        let store = &shared.store;
        let records = store.current_records(identities.iter().map(|identity| {
            identity
                .as_ref()
                .map(|identity| (&identity.key, identity.etag))
        }));
        let misses = records.iter().filter(|record| record.is_none()).count();
        if misses as f64 > items.len() as f64 * MAX_MISS_RATIO {
            self.lean_pages.store(false, Ordering::Relaxed);
            return Assembled::Incomplete;
        }
        // Keep the ID list short enough for proxies with small URL limits.
        if misses > 32 || identities.iter().any(Option::is_none) {
            return Assembled::Incomplete;
        }
        let mut missing = Vec::with_capacity(misses);
        let mut assembled = Vec::with_capacity(items.len());
        let mut page = Vec::with_capacity(items.len());
        for ((lean, identity), record) in items.into_iter().zip(identities).zip(records) {
            let Identity { key, etag } = identity.expect("identities checked above");
            let Some(record) = record else {
                missing.push(page.len());
                assembled.push(lean);
                page.push(Some(ItemRecord {
                    key,
                    etag,
                    known: None,
                }));
                continue;
            };
            let Ok(mut item) = serde_json::from_slice::<MediaItem>(&store.json(&record)) else {
                return Assembled::Incomplete;
            };
            apply_viewer_values(&mut item, lean);
            assembled.push(item);
            page.push(Some(ItemRecord {
                key,
                etag,
                known: Some(record),
            }));
        }
        let records = PageRecords {
            personal: Arc::clone(&self.personal),
            items: page,
        };
        if missing.is_empty() {
            Assembled::Complete(assembled, records)
        } else {
            Assembled::Repair(assembled, records, missing)
        }
    }
}

fn etag_hash(etag: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    etag.hash(&mut hasher);
    hasher.finish()
}

/// Copy what belongs to the viewer from their lean item, as translation
/// would leave it: `UserData` and the counts pass through unchanged, and
/// only a playlist's `CanDelete` keeps its value.
fn apply_viewer_values(item: &mut MediaItem, mut lean: MediaItem) {
    item.user_data = lean.user_data;
    if lean.child_count.is_some() {
        item.child_count = lean.child_count;
    }
    if let Some(can_delete) = lean.can_delete {
        let playlist = matches!(
            lean.item_type,
            crate::protocol::models::enums::BaseItemKind::Playlist
        );
        item.can_delete = Some(can_delete && playlist);
    }
    for field in PASSED_VIEWER_FIELDS {
        if let Some(value) = lean.extra.remove(*field) {
            item.extra.insert((*field).to_string(), value);
        }
    }
}

fn list_values(url: &url::Url, key: &str) -> Vec<String> {
    url.query_pairs()
        .filter(|(name, _)| name.eq_ignore_ascii_case(key))
        .flat_map(|(_, value)| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The response shape: the item-shaping parameters, normalized, plus the
/// backend and translation context.
fn shape(server: ServerId, url: &url::Url, context: u64) -> u64 {
    let mut parameters = url
        .query_pairs()
        .filter(|(key, _)| {
            SHAPE_PARAMETERS
                .iter()
                .any(|parameter| key.eq_ignore_ascii_case(parameter))
        })
        .map(|(key, value)| {
            let mut values = value
                .split(',')
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>();
            values.sort();
            values.dedup();
            (key.to_ascii_lowercase(), values)
        })
        .collect::<Vec<_>>();
    parameters.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    server.hash(&mut hasher);
    context.hash(&mut hasher);
    parameters.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    fn all() -> crate::application::catalog::postprocessing::Pagination {
        crate::application::catalog::postprocessing::Pagination {
            start_index: 0,
            limit: None,
        }
    }

    /// Register a translated full page in a new listing, as a scan does.
    fn register(
        store: &Arc<ItemStore>,
        scan: &SharedScan,
        mut items: Vec<MediaItem>,
        translate: impl Fn(&mut MediaItem),
    ) -> super::super::item_store::StoredListing {
        let identities = scan.identify(&mut items);
        items.iter_mut().for_each(translate);
        let prepared = store
            .prepare(items, Some(scan.records(identities)), |_| {
                Default::default()
            })
            .unwrap();
        let mut listing = super::super::item_store::StoredListing::new(Arc::clone(store));
        listing.extend_prepared(prepared);
        listing
    }

    #[test]
    fn lean_scans_ask_only_for_viewer_fields_and_reuse_records() {
        let store = Arc::<ItemStore>::default();
        let shared = SharedItems::new(Arc::clone(&store), false);
        let server = ServerId::new(1);
        let query = "ParentId=p&Fields=Overview,ChildCount,CanDownload,RecursiveItemCount&EnableImageTypes=Primary&SortBy=SortName";
        let first = shared.plan(server, &request(query), 0, true).unwrap();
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
        let rendered = listing.page(all());
        assert_eq!(rendered[0]["UserData"]["Played"], false);
        assert_eq!(rendered[0]["ChildCount"], 3);

        // Same shape, another sort and another viewer: lean.
        let second = shared
            .plan(
                server,
                &request("SortBy=DateCreated&EnableImageTypes=Primary&Fields=RecursiveItemCount,CanDownload,ChildCount,Overview&ParentId=p"),
                0,
                true,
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
        let identities = second.identify(&mut page);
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
        let mut other = super::super::item_store::StoredListing::new(Arc::clone(&store));
        other.extend_prepared(prepared);
        assert_eq!(store.stats().keyed, 1);
        assert_eq!(store.stats().records, before.records + 1);
        let rendered = other.page(all());
        assert_eq!(rendered[0], assembled);

        // A changed item is not assembled, and most items unknown ends lean
        // paging for the rest of the scan.
        let mut changed = vec![item(json!({"Id": "b1", "Type": "Series", "Etag": "tag-2"}))];
        let identities = second.identify(&mut changed);
        assert!(matches!(
            second.assemble(&shared, changed, identities),
            Assembled::Incomplete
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
            let rendered = listing.page(all());
            assert_eq!(rendered[0]["Overview"], "New plot");
            assert_eq!(rendered[0]["UserData"]["Played"], played);
            assert_eq!(rendered[0]["ChildCount"], child_count);
        }
        drop((listing, other, third));
        assert_eq!(store.stats(), Default::default());
        assert!(!shared
            .plan(server, &request(query), 0, true)
            .unwrap()
            .is_lean());

        // Streams follow each viewer's language preferences.
        assert!(shared
            .plan(server, &request("Fields=Overview,mediasources"), 0, true)
            .is_none());

        // Another translation context or a caller's own token shares nothing.
        let _listing = register(
            &store,
            &first,
            vec![backend_item("tag-1", "Plot")],
            translate,
        );
        assert!(shared
            .plan(server, &request(query), 0, true)
            .unwrap()
            .is_lean());
        assert!(!shared
            .plan(server, &request(query), 1, true)
            .unwrap()
            .is_lean());
        assert!(shared.plan(server, &request(query), 0, false).is_none());
        // Forgotten identities are not found again.
        shared.clear();
        assert!(!shared
            .plan(server, &request(query), 0, true)
            .unwrap()
            .is_lean());
    }
}
