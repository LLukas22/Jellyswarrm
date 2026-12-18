//! What a host holds. Items and titles come from the catalog index, sizes and
//! video formats from the host's last scan.
use super::{
    rankings::{Formats, HostedTitle, Title},
    Totals, KINDS,
};
use crate::{domain::ids::normalize_media_id, protocol::models::MediaItem};
use jellyfin_api::models::BaseItem;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Position in [`KINDS`], or `None` for items the statistics leave out.
fn kind_index(kind: &str) -> Option<u8> {
    let position = KINDS.iter().position(|(known, _)| *known == kind)?;
    u8::try_from(position).ok()
}

pub(crate) fn is_file(kind: &str) -> bool {
    matches!(kind, "Movie" | "Episode" | "Audio" | "Book")
}

/// Episodes a host knows about but does not have.
fn is_missing_episode(kind: &str, location: Option<&serde_json::Value>) -> bool {
    kind == "Episode" && location.is_some_and(|location| location == "Virtual")
}

/// An item one linked account can see.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct IndexedItem {
    pub(super) id: String,
    pub(super) kind: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<Title>,
}

impl IndexedItem {
    /// `id` is the backend's, which translation replaces in `item`.
    pub(crate) fn new(id: &str, item: &MediaItem) -> Option<Self> {
        let kind = item.item_type.as_str();
        if is_missing_episode(kind, item.extra.get("LocationType")) {
            return None;
        }
        Some(Self {
            id: normalize_media_id(id),
            kind: kind_index(kind)?,
            title: Title::new(
                kind,
                item.name.as_deref().unwrap_or_default(),
                item.production_year,
                item.provider_ids.clone(),
            ),
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

/// What a scan adds to an item.
#[derive(Serialize, Deserialize)]
pub(crate) struct ScannedItem {
    pub(super) id: String,
    pub(super) kind: u8,
    pub(crate) bytes: u64,
    /// Media sources without a size.
    pub(super) missing: u64,
    pub(super) formats: Formats,
    /// In the catalog index at the time. Once it leaves the index it is gone
    /// from the host. Other items are hidden from every linked account.
    pub(super) indexed: bool,
    /// Kept only for items the index lacks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<Title>,
}

/// Name, files and bytes.
pub(crate) type LibrarySize = (String, u64, u64);

/// What one host's scan read.
#[derive(Default)]
pub(crate) struct Scan {
    pub(crate) libraries: Vec<LibrarySize>,
    pub(crate) items: Vec<ScannedItem>,
    /// Read through linked users, who may not see every library.
    pub(crate) partial: bool,
    /// Why the result may be slightly off although the scan finished, such
    /// as a library that changed while it was read.
    pub(crate) note: Option<&'static str>,
}

impl Scan {
    /// Adds an item. Files in `sources` were already counted, and items in
    /// `indexed` already have a title.
    pub(crate) fn observe(
        &mut self,
        item: BaseItem,
        sources: &mut HashSet<String>,
        indexed: &HashSet<String>,
    ) {
        let Some(kind) = kind_index(&item.type_) else {
            return;
        };
        if is_missing_episode(&item.type_, item.extra.get("LocationType")) {
            return;
        }
        let id = normalize_media_id(&item.id);
        let indexed = indexed.contains(&id);
        let title = (!indexed).then(|| {
            let provider_ids = item.extra.get("ProviderIds").cloned();
            Title::new(&item.type_, &item.name, item.production_year, provider_ids)
        });
        let (bytes, missing) = sizes(&item, sources);
        self.items.push(ScannedItem {
            id,
            kind,
            bytes,
            missing,
            formats: Formats::from_item(&item),
            indexed,
            title: title.flatten(),
        });
    }
}

/// Bytes of the item's files not in `sources` yet, and how many lack a size.
pub(crate) fn sizes(item: &BaseItem, sources: &mut HashSet<String>) -> (u64, u64) {
    let (mut bytes, mut missing) = (0, 0);
    let mut add = |size: Option<u64>| match size {
        Some(size) => bytes += size,
        None => missing += 1,
    };
    if !is_file(&item.type_) {
        return (0, 0);
    }
    let media = item.extra.get("MediaSources").and_then(|v| v.as_array());
    if let Some(media) = media.filter(|v| !v.is_empty()) {
        for source in media {
            if source["Path"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| source["Id"].as_str().filter(|s| !s.is_empty()))
                .is_some_and(|key| !sources.insert(key.to_owned()))
            {
                continue;
            }
            add(source["Size"].as_u64());
        }
    } else {
        add(item.extra.get("Size").and_then(|v| v.as_u64()));
    }
    (bytes, missing)
}

pub(crate) type Index = HashMap<String, IndexedItem>;

/// Joins a host's index, if any account has one, with its last scan.
pub(super) fn combine(
    host: i64,
    index: Option<Index>,
    scan: Option<Vec<ScannedItem>>,
) -> (Totals, Vec<HostedTitle>) {
    let mut totals = Totals::default();
    let mut titles = Vec::new();
    let mut count = |kind: u8| {
        let (kind, _) = KINDS[usize::from(kind)];
        *totals.counts.entry(kind.to_owned()).or_default() += 1;
    };
    let scanned = scan.is_some();
    let has_index = index.is_some();
    let mut index = index.unwrap_or_default();
    let (mut bytes, mut missing) = (0, 0);
    for item in scan.into_iter().flatten() {
        let title = match index.remove(&item.id) {
            Some(known) => known.title,
            None if item.indexed && has_index => continue,
            None => item.title,
        };
        count(item.kind);
        bytes += item.bytes;
        missing += item.missing;
        titles.extend(title.map(|title| HostedTitle {
            host,
            item_id: item.id,
            title,
            formats: Some(item.formats),
        }));
    }
    for (item_id, item) in index {
        count(item.kind);
        let (kind, _) = KINDS[usize::from(item.kind)];
        missing += u64::from(scanned && is_file(kind));
        titles.extend(item.title.map(|title| HostedTitle {
            host,
            item_id,
            title,
            formats: None,
        }));
    }
    totals.bytes = bytes;
    totals.missing_sizes = missing;
    (totals, titles)
}

/// Compressed JSON. Equal items always give equal bytes.
pub(super) fn pack<T: Serialize>(items: &[T]) -> std::io::Result<Vec<u8>> {
    let mut writer = zstd::Encoder::new(Vec::new(), 3)?;
    serde_json::to_writer(&mut writer, items)?;
    writer.finish()
}

pub(super) fn unpack<T: DeserializeOwned>(bytes: &[u8]) -> std::io::Result<Vec<T>> {
    let reader = std::io::BufReader::new(zstd::Decoder::new(bytes)?);
    Ok(serde_json::from_reader(reader)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn indexed(kind: &str, id: &str) -> IndexedItem {
        let item = json!({"Id": id, "Name": id, "Type": kind, "ProviderIds": {"Tmdb": id}});
        IndexedItem::new(id, &serde_json::from_value(item).unwrap()).unwrap()
    }

    fn scanned(kind: &str, id: &str, indexed: bool) -> ScannedItem {
        ScannedItem {
            id: id.into(),
            kind: kind_index(kind).unwrap(),
            bytes: 10,
            missing: 0,
            formats: Formats {
                uhd: true,
                ..Formats::default()
            },
            indexed,
            title: Title::new(kind, id, None, None).filter(|_| !indexed),
        }
    }

    #[test]
    fn scans_add_sizes_and_hidden_items_to_the_index() {
        let index = || {
            let items = [
                indexed("Movie", "kept"),
                indexed("Movie", "new"),
                indexed("Series", "show"),
            ];
            let items = unpack::<IndexedItem>(&pack(&items).unwrap()).unwrap();
            Some(items.into_iter().map(|i| (i.id.clone(), i)).collect())
        };
        let (totals, titles) = combine(1, index(), None);
        assert_eq!((totals.counts["Movie"], totals.counts["Series"]), (2, 1));
        assert_eq!((totals.bytes, totals.missing_sizes), (0, 0));
        assert!(titles.iter().all(|title| title.formats.is_none()));

        let scan = || {
            Some(vec![
                scanned("Movie", "kept", true),
                scanned("Movie", "removed", true),
                scanned("Movie", "hidden", false),
            ])
        };
        let (totals, titles) = combine(1, index(), scan());
        assert_eq!((totals.counts["Movie"], totals.counts["Series"]), (3, 1));
        // "new" was added since the scan, so its size is not known yet.
        assert_eq!((totals.bytes, totals.missing_sizes), (20, 1));
        let find = |id: &str| titles.iter().find(|title| title.item_id == id);
        assert!(find("kept").unwrap().formats.unwrap().uhd);
        assert!(find("kept").unwrap().title.provider_ids.is_some());
        assert!(find("new").unwrap().formats.is_none());
        assert!(find("hidden").is_some());
        assert!(find("removed").is_none());

        // Without any index the last scan stands on its own.
        let (totals, _) = combine(1, None, scan());
        assert_eq!((totals.counts["Movie"], totals.bytes), (3, 30));
    }

    #[test]
    fn index_items_skip_folders_and_missing_episodes() {
        let item = |value| IndexedItem::new("a", &serde_json::from_value(value).unwrap());
        assert!(item(json!({"Id": "a", "Type": "Folder"})).is_none());
        assert!(item(json!({"Id": "a", "Type": "Episode", "LocationType": "Virtual"})).is_none());
        let episode = item(json!({"Id": "a", "Type": "Episode", "LocationType": "FileSystem"}));
        assert!(episode.unwrap().title.is_none());
    }

    #[test]
    fn scans_count_each_file_once_and_keep_titles_the_index_lacks() {
        let mut scan = Scan::default();
        let mut sources = HashSet::new();
        let indexed = HashSet::from(["a".to_owned()]);
        for (id, kind) in [
            ("a", "Movie"),
            ("b", "Movie"),
            ("c", "Series"),
            ("d", "Book"),
        ] {
            let item = serde_json::from_value(json!({"Id":id,"Name":"Example","Type":kind,
                "ProviderIds":{"Tmdb":"123"},"MediaSources":[{"Id":"first","Size":1024},{"Id":"second"}]})).unwrap();
            scan.observe(item, &mut sources, &indexed);
        }
        let (totals, titles) = combine(1, None, Some(scan.items));
        assert_eq!(totals.counts["Movie"], 2);
        // The title of an indexed item is not stored again.
        assert_eq!(titles.len(), 2);
        assert_eq!((totals.bytes, totals.missing_sizes), (1024, 1));
    }
}
