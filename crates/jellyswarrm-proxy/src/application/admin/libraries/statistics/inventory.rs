//! What a host holds. Items and titles come from the local index, sizes and
//! video formats from the host's last scan.
use super::{
    rankings::{Formats, HostedTitle, Title},
    Totals, KINDS,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;

/// Position in [`KINDS`], or `None` for items the statistics leave out.
pub(super) fn kind_index(kind: &str) -> Option<u8> {
    let position = KINDS.iter().position(|(known, _)| *known == kind)?;
    u8::try_from(position).ok()
}

pub(super) fn is_file(kind: &str) -> bool {
    matches!(kind, "Movie" | "Episode" | "Audio" | "Book")
}

/// Episodes a host knows about but does not have.
pub(super) fn is_missing_episode(kind: &str, location: Option<&serde_json::Value>) -> bool {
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
    /// `item` as the backend sent it, before its ID was translated.
    pub(crate) fn new(item: &crate::protocol::models::MediaItem) -> Option<Self> {
        let kind = item.item_type.as_str();
        if is_missing_episode(kind, item.extra.get("LocationType")) {
            return None;
        }
        Some(Self {
            id: crate::domain::ids::normalize_media_id(&item.id),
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

    /// Scans that reuse known items receive their provider IDs separately.
    pub(crate) fn set_provider_ids(&mut self, ids: Option<&serde_json::Value>) {
        if let Some(title) = &mut self.title {
            title.provider_ids = ids.cloned();
        }
    }
}

/// What a scan adds to an item.
#[derive(Serialize, Deserialize)]
pub(crate) struct ScannedItem {
    pub(super) id: String,
    pub(super) kind: u8,
    #[serde(default)]
    pub(super) bytes: u64,
    /// Media sources without a size.
    #[serde(default)]
    pub(super) missing: u64,
    #[serde(default)]
    pub(super) formats: Formats,
    /// In the local index at the time. Once it leaves the index it is gone
    /// from the host. Other items are hidden from every linked account.
    pub(super) indexed: bool,
    /// Kept only for items the index lacks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<Title>,
}

pub(crate) type Index = HashMap<String, IndexedItem>;

/// Joins a host's index, if any account has one, with its last scan.
pub(crate) fn combine(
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
pub(crate) fn pack<T: Serialize>(items: &[T]) -> std::io::Result<Vec<u8>> {
    let mut writer = zstd::Encoder::new(Vec::new(), 3)?;
    serde_json::to_writer(&mut writer, items)?;
    writer.finish()
}

pub(crate) fn unpack<T: DeserializeOwned>(bytes: &[u8]) -> std::io::Result<Vec<T>> {
    let reader = std::io::BufReader::new(zstd::Decoder::new(bytes)?);
    Ok(serde_json::from_reader(reader)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn indexed(kind: &str, id: &str) -> IndexedItem {
        let item = json!({"Id": id, "Name": id, "Type": kind, "ProviderIds": {"Tmdb": id}});
        IndexedItem::new(&serde_json::from_value(item).unwrap()).unwrap()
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
        let item = |value| IndexedItem::new(&serde_json::from_value(value).unwrap());
        assert!(item(json!({"Id": "a", "Type": "Folder"})).is_none());
        assert!(item(json!({"Id": "a", "Type": "Episode", "LocationType": "Virtual"})).is_none());
        let episode = item(json!({"Id": "a", "Type": "Episode", "LocationType": "FileSystem"}));
        assert!(episode.unwrap().title.is_none());
    }
}
