//! Item records shared by every viewer of a backend.
//!
//! Each viewer's listing comes from their own backend account, which decides
//! what they may see and holds their watched state. The rest of an item is the
//! same for every viewer, so every listing of an item points at one record in
//! the store's registry, keyed by backend, response shape and backend ID. Each
//! listing adds only an overlay with what belongs to its viewer.
//!
//! A scan whose items are already registered can ask the backend for less: the
//! base item, its `Etag` and the fields whose value depends on the viewer.
//! [`SharedRecords::assemble`] completes such a lean page from the records
//! whose `Etag` still matches. New versions replace records in place, so every
//! listing pointing at them serves the newest data at once. Checked against
//! Jellyfin: items only differ between accounts in `UserData`, the counts
//! and `CanDelete` the lean scan asks for, and in media streams, which
//! follow each viewer's language preferences, so listings that ask for those
//! are not shared.
//!
//! Records live as long as a listing references them. Whoever builds the
//! listing must not register items that hold a caller's credentials.
use crate::item_store::{Encoded, ItemKey, ItemStore};
use jellyswarrm_media::{MediaItem, ServerId};
use std::{
    hash::{Hash, Hasher},
    sync::Arc,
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
/// Parameters besides `Fields` that shape each item of a response. Everything
/// else selects or orders items, which the viewer's own lean scan decides.
const SHAPE_PARAMETERS: &[&str] = &[
    "EnableImages",
    "EnableImageTypes",
    "ImageTypeLimit",
    "EnableUserData",
];
const ETAG: &str = "Etag";
/// A lean page with more unknown items than this share is not worth
/// assembling: the rest of the scan fetches full pages.
const MAX_MISS_RATIO: f64 = 0.5;
/// Unknown items of a lean page worth fetching by ID, which keeps the ID list
/// short enough for proxies with small URL limits.
const MAX_REPAIRED_ITEMS: usize = 32;

/// An item as the backend identifies it, before translation.
pub struct Identity {
    key: ItemKey,
    /// Hash of the backend's `Etag`.
    etag: u64,
}

/// A translated page's registry identities, for the item store.
pub struct PageRecords {
    /// Fields that go to the viewer's overlay.
    pub(crate) personal: Arc<[&'static str]>,
    /// Per item, in page order: its identity, if the backend sent an `Etag`.
    pub(crate) items: Vec<Option<ItemRecord>>,
}

pub(crate) struct ItemRecord {
    pub(crate) key: ItemKey,
    pub(crate) etag: u64,
    /// The registered record the item was completed from, if any.
    pub(crate) known: Option<Encoded>,
}

/// What became of a lean page.
pub enum Assembled {
    /// Most items have no current record: this listing is not worth scanning
    /// lean any further.
    Unknown,
    /// Every item was known: the translated page with the viewer's values,
    /// and the records it was completed from.
    Complete(Vec<MediaItem>, PageRecords),
    /// Slots in this partially translated page that still hold backend items.
    Repair(Vec<MediaItem>, PageRecords, Vec<usize>),
    /// A reliable repair by ID is unavailable.
    Incomplete,
}

impl PageRecords {
    /// Whether item `index` is registered as exactly this version of `identity`.
    pub fn matches(&self, index: usize, identity: &Option<Identity>) -> bool {
        matches!((&self.items[index],identity), (Some(record),Some(id)) if record.key == id.key && record.etag == id.etag)
    }
}

/// How one scan's items are registered: for which backend and response shape,
/// and which of their fields stay out of the shared record.
pub struct SharedRecords {
    server: ServerId,
    shape: u64,
    /// The client asked for `Etag` itself, so it stays in the items.
    client_etag: bool,
    /// Fields of each item that belong to the viewer and go to the
    /// listing's overlay instead of the shared record.
    personal: Arc<[&'static str]>,
}

impl SharedRecords {
    /// Fields every full scan has to ask for. Sorting adds the fields it sorts
    /// by, so asking for all of them keeps every sort of a library on the same
    /// records.
    pub const FIELDS: &'static [&'static str] = &[ETAG, "SortName", "DateCreated"];

    /// The records of a scan of `server` with the query of `url`. `context`
    /// covers everything besides the query that shapes the translated items.
    /// `None` when the items cannot be shared between viewers.
    pub fn for_scan(server: ServerId, url: &url::Url, context: u64) -> Option<Self> {
        let requested = list_values(url, "Fields");
        let requests = |field: &str| {
            requested
                .iter()
                .any(|name| name.eq_ignore_ascii_case(field))
        };
        if PERSONAL_FIELDS.iter().any(|field| requests(field)) {
            return None;
        }
        Some(Self {
            server,
            shape: shape(server, url, context),
            client_etag: requests(ETAG),
            personal: std::iter::once(USER_DATA)
                .chain(
                    VIEWER_FIELDS
                        .iter()
                        .copied()
                        .filter(|field| requests(field)),
                )
                .collect(),
        })
    }

    /// Whether earlier scans registered items of this backend and shape.
    pub fn exist_in(&self, store: &ItemStore) -> bool {
        store.has_shape(self.server, self.shape)
    }

    /// The fields a lean scan still asks for: `Etag` and the viewer's own.
    pub fn lean_fields(&self) -> String {
        // `UserData` is not a requestable field.
        std::iter::once(ETAG)
            .chain(
                self.personal
                    .iter()
                    .copied()
                    .filter(|field| *field != USER_DATA),
            )
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Note each untranslated item's backend ID and `Etag`. The tag leaves the
    /// item unless the client asked for it: translation would map every tag
    /// to an ID.
    pub fn identify(&self, items: &mut [MediaItem]) -> Vec<Option<Identity>> {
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
    pub fn records(&self, identities: Vec<Option<Identity>>) -> PageRecords {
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
    /// fields.
    pub fn assemble(
        &self,
        store: &ItemStore,
        items: Vec<MediaItem>,
        identities: Vec<Option<Identity>>,
    ) -> Assembled {
        let records = store.current_records(identities.iter().map(|identity| {
            identity
                .as_ref()
                .map(|identity| (&identity.key, identity.etag))
        }));
        let misses = records.iter().filter(|record| record.is_none()).count();
        if misses as f64 > items.len() as f64 * MAX_MISS_RATIO {
            return Assembled::Unknown;
        }
        if misses > MAX_REPAIRED_ITEMS || identities.iter().any(Option::is_none) {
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
        let playlist = matches!(lean.item_type, jellyswarrm_media::BaseItemKind::Playlist);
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
        .flat_map(|(_, value)| split_list(&value))
        .collect()
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

/// The response shape: the item-shaping parameters, normalized and with
/// [`SharedRecords::FIELDS`] added, plus the backend and translation context.
fn shape(server: ServerId, url: &url::Url, context: u64) -> u64 {
    let normalize = |values: Vec<String>| {
        let mut values = values
            .into_iter()
            .map(|value| value.to_ascii_lowercase())
            .collect::<Vec<_>>();
        values.sort();
        values.dedup();
        values
    };
    let mut fields = list_values(url, "Fields");
    fields.extend(SharedRecords::FIELDS.iter().map(|field| field.to_string()));
    let mut parameters = url
        .query_pairs()
        .filter(|(key, _)| {
            SHAPE_PARAMETERS
                .iter()
                .any(|parameter| key.eq_ignore_ascii_case(parameter))
        })
        .map(|(key, value)| (key.to_ascii_lowercase(), normalize(split_list(&value))))
        .collect::<Vec<_>>();
    parameters.push(("fields".into(), normalize(fields)));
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
    use crate::{Pagination, StoredListing};
    use serde_json::json;

    fn scan(query: &str) -> Option<SharedRecords> {
        scan_with(query, 0)
    }

    fn scan_with(query: &str, context: u64) -> Option<SharedRecords> {
        let url = format!("http://backend/Items?{query}").parse().unwrap();
        SharedRecords::for_scan(ServerId::new(1), &url, context)
    }

    fn items(tags: &[&str], played: bool) -> Vec<MediaItem> {
        tags.iter()
            .enumerate()
            .map(|(index, tag)| {
                serde_json::from_value(json!({
                    "Id": index.to_string(), "Type": "Movie", "Name": format!("Movie {tag}"),
                    "Etag": tag, "UserData": {"PlaybackPositionTicks": 0, "PlayCount": 0,
                    "IsFavorite": false, "Played": played, "Key": "k", "ItemId": "i"}
                }))
                .unwrap()
            })
            .collect()
    }

    /// Store a page fetched in full, as the first viewer's scan does.
    fn register(store: &Arc<ItemStore>, scan: &SharedRecords, tags: &[&str]) -> StoredListing {
        let mut page = items(tags, false);
        let identities = scan.identify(&mut page);
        let prepared = store
            .prepare(page, Some(scan.records(identities)), |_| Default::default())
            .unwrap();
        let mut listing = StoredListing::new(Arc::clone(store));
        listing.extend_prepared(prepared);
        listing
    }

    fn assemble(store: &ItemStore, scan: &SharedRecords, tags: &[&str]) -> Assembled {
        let mut page = items(tags, true);
        let identities = scan.identify(&mut page);
        scan.assemble(store, page, identities)
    }

    #[test]
    fn scans_share_records_only_for_the_same_response_shape() {
        let store = Arc::default();
        let first = scan("Fields=Overview,ChildCount&EnableImageTypes=Primary&SortBy=Name");
        let _listing = register(&store, &first.unwrap(), &["one"]);
        for same in [
            "fields=childcount&Fields=OVERVIEW,Overview&EnableImageTypes=primary",
            // Sort fields and the tag are requested by every scan anyway.
            "Fields=ChildCount,Overview,SortName&EnableImageTypes=Primary&ParentId=p&Limit=3",
        ] {
            assert!(scan(same).unwrap().exist_in(&store), "{same}");
        }
        for other in [
            "Fields=Overview&EnableImageTypes=Primary",
            "Fields=Overview,ChildCount",
            "Fields=Overview,ChildCount&EnableImageTypes=Primary&EnableUserData=false",
        ] {
            assert!(!scan(other).unwrap().exist_in(&store), "{other}");
        }
        let other = scan_with("Fields=Overview,ChildCount&EnableImageTypes=Primary", 1);
        assert!(!other.unwrap().exist_in(&store));
        // Streams follow each viewer's language preferences.
        assert!(scan("Fields=Overview,mediastreams").is_none());
    }

    #[test]
    fn lean_scans_ask_for_the_viewers_own_fields() {
        let scan = scan("Fields=Overview,childcount,CanDownload,RecursiveItemCount").unwrap();
        assert_eq!(scan.lean_fields(), "Etag,ChildCount,RecursiveItemCount");
    }

    #[test]
    fn lean_pages_are_completed_only_from_current_records() {
        let store = Arc::default();
        let scan = scan("Fields=Overview").unwrap();
        let first = register(&store, &scan, &["one", "two", "three"]);

        let Assembled::Complete(page, records) = assemble(&store, &scan, &["one", "two", "three"])
        else {
            panic!("every record is current");
        };
        // The second viewer adds only their own values to the shared records.
        let mut second = StoredListing::new(Arc::clone(&store));
        second.extend_prepared(
            store
                .prepare(page, Some(records), |_| Default::default())
                .unwrap(),
        );
        assert_eq!(store.stats().keyed, 3);
        for (listing, played) in [(&first, false), (&second, true)] {
            let page = listing.page(Pagination::unbounded());
            assert_eq!(page[0]["Name"], "Movie one");
            assert_eq!(page[0]["UserData"]["Played"], played);
        }

        let Assembled::Repair(page, records, missing) =
            assemble(&store, &scan, &["one", "changed", "three"])
        else {
            panic!("one record is outdated");
        };
        assert_eq!(missing, [1]);
        assert_eq!(page[1].name.as_deref(), Some("Movie changed"));
        // Only the version the lean page named may repair it.
        let repair = |tag| {
            scan.identify(&mut items(&["one", tag], false))
                .pop()
                .unwrap()
        };
        assert!(records.matches(1, &repair("changed")));
        assert!(!records.matches(1, &repair("newer")));

        assert!(matches!(
            assemble(&store, &scan, &["one", "changed", "newer"]),
            Assembled::Unknown
        ));
        store.forget_identities();
        assert!(!scan.exist_in(&store));
    }

    #[test]
    fn a_page_without_every_etag_is_not_completed() {
        let store = Arc::default();
        let scan = scan("").unwrap();
        let _listing = register(&store, &scan, &["one", "two", "three"]);
        let mut page = items(&["one", "two", "three"], true);
        page[2].etag = None;
        let identities = scan.identify(&mut page);
        assert!(matches!(
            scan.assemble(&store, page, identities),
            Assembled::Incomplete
        ));
    }
}
