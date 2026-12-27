//! The page a client asked for and the JSON it receives.
use jellyswarrm_media::{ItemsResponseVariants, ItemsResponseWithCount, MediaItem};
use serde_json::{Map, Value};

/// The range of rows a client asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pagination {
    pub start_index: usize,
    pub limit: Option<usize>,
}

impl Pagination {
    pub fn unbounded() -> Self {
        Self {
            start_index: 0,
            limit: None,
        }
    }

    /// The part of `items` this page shows.
    pub fn apply<T>(self, items: Vec<T>) -> Vec<T> {
        if self.start_index >= items.len() {
            return Vec::new();
        }

        let items = items.into_iter().skip(self.start_index);
        if let Some(limit) = self.limit {
            items.take(limit).collect()
        } else {
            items.collect()
        }
    }
}

/// Whether a response is a bare array or an object that also counts the rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseShape {
    Bare,
    Counted,
}

impl ResponseShape {
    pub fn of(response: &ItemsResponseVariants) -> Self {
        Self::counted_if(matches!(response, ItemsResponseVariants::WithCount(_)))
    }

    pub fn counted_if(counted: bool) -> Self {
        if counted {
            Self::Counted
        } else {
            Self::Bare
        }
    }

    pub fn wrap(
        self,
        items: Vec<MediaItem>,
        total_count: usize,
        pagination: Pagination,
    ) -> ItemsResponseVariants {
        match self {
            Self::Bare => ItemsResponseVariants::Bare(items),
            Self::Counted => ItemsResponseVariants::WithCount(ItemsResponseWithCount {
                items,
                total_record_count: to_i32(total_count),
                start_index: to_i32(pagination.start_index),
            }),
        }
    }
}

fn to_i32(value: usize) -> i32 {
    value.min(i32::MAX as usize) as i32
}

/// One page of a stored listing as JSON text: the items, then the envelope
/// they are wrapped in when the response has one.
pub struct RawPage {
    pub(crate) envelope: Option<Map<String, Value>>,
    pub(crate) items: Vec<Vec<u8>>,
}

impl RawPage {
    /// Each item's `Id`, read without decoding the rest of the item.
    pub fn item_ids(&self) -> Vec<Option<String>> {
        #[derive(serde::Deserialize)]
        struct Identified<'a> {
            #[serde(rename = "Id", borrow)]
            id: Option<std::borrow::Cow<'a, str>>,
        }
        self.items
            .iter()
            .map(|item| {
                serde_json::from_slice::<Identified>(item)
                    .ok()
                    .and_then(|item| item.id.map(std::borrow::Cow::into_owned))
            })
            .collect()
    }

    /// The items that lack the watched state they should have. What only groups
    /// media, such as a genre, never has one.
    pub fn missing_user_data(&self) -> Vec<usize> {
        #[derive(serde::Deserialize)]
        struct Watched<'a> {
            #[serde(rename = "Type")]
            kind: Option<&'a str>,
            #[serde(rename = "UserData")]
            user_data: Option<serde::de::IgnoredAny>,
        }
        const WITHOUT: &[&str] = &["Genre", "MusicGenre", "Person", "Studio", "Year"];
        let lacks = |item: &Vec<u8>| {
            serde_json::from_slice::<Watched>(item).is_ok_and(|item| {
                item.user_data.is_none() && item.kind.is_none_or(|kind| !WITHOUT.contains(&kind))
            })
        };
        let items = self.items.iter().enumerate();
        items
            .filter(|(_, item)| lacks(item))
            .map(|(index, _)| index)
            .collect()
    }

    /// Set one top-level field of item `index`, as `item[key] = value` would.
    pub fn set_item_field(&mut self, index: usize, key: &str, value: &Value) {
        let Some(item) = self.items.get_mut(index) else {
            return;
        };
        let field =
            serde_json::to_vec(&serde_json::json!({ key: value })).expect("JSON values serialize");
        *item = merge_fields(std::mem::take(item), &field);
    }

    /// The page as response JSON, identical to serializing
    /// [`StoredListing::page`](crate::StoredListing::page).
    pub fn into_bytes(self) -> Vec<u8> {
        let items_len = self.items.iter().map(|item| item.len() + 1).sum::<usize>();
        let mut out = Vec::with_capacity(items_len + 128);
        let Some(envelope) = &self.envelope else {
            write_array(&mut out, &self.items);
            return out;
        };
        // serde_json writes object keys in sorted order; `Items` goes in its place.
        let mut fields = envelope
            .iter()
            .map(|(key, value)| (key.as_str(), Some(value)))
            .collect::<std::collections::BTreeMap<_, _>>();
        fields.insert("Items", None);
        out.push(b'{');
        for (index, (key, value)) in fields.into_iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, key).expect("keys serialize");
            out.push(b':');
            match value {
                Some(value) => serde_json::to_writer(&mut out, value).expect("values serialize"),
                None => write_array(&mut out, &self.items),
            }
        }
        out.push(b'}');
        out
    }
}

/// Write a JSON array of already encoded elements.
fn write_array(out: &mut Vec<u8>, elements: &[Vec<u8>]) {
    out.push(b'[');
    for (index, element) in elements.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(element);
    }
    out.push(b']');
}

/// `item` with the top-level fields of `overlay` added or replaced, as
/// `Map::extend` does. Only the top level is parsed; field values are copied
/// as they are. A non-object item is returned unchanged.
pub(crate) fn merge_fields(item: Vec<u8>, overlay: &[u8]) -> Vec<u8> {
    use serde_json::value::RawValue;
    type Fields<'a> = std::collections::BTreeMap<&'a str, &'a RawValue>;
    let merged = match (
        serde_json::from_slice::<Fields>(&item),
        serde_json::from_slice::<Fields>(overlay),
    ) {
        (Ok(mut fields), Ok(extra)) => {
            fields.extend(extra);
            Some(serde_json::to_vec(&fields).expect("raw fields serialize"))
        }
        // Keys with escapes cannot be borrowed; merge those the slow way.
        _ => match (
            serde_json::from_slice::<Value>(&item),
            serde_json::from_slice::<Value>(overlay),
        ) {
            (Ok(Value::Object(mut fields)), Ok(Value::Object(extra))) => {
                fields.extend(extra);
                Some(serde_json::to_vec(&fields).expect("JSON values serialize"))
            }
            _ => None,
        },
    };
    merged.unwrap_or(item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overlays_merge_keys_with_escapes_too() {
        let merged = merge_fields(
            br#"{"a\nb":1,"keep":true,"over":"old"}"#.to_vec(),
            br#"{"over":"new","\u00e9":2}"#,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&merged).unwrap(),
            json!({"a\nb": 1, "keep": true, "over": "new", "é": 2})
        );
        assert_eq!(merge_fields(b"[1]".to_vec(), br#"{"x":1}"#), b"[1]");
    }

    #[test]
    fn items_without_the_watched_state_they_should_have_are_found() {
        let items = [
            json!({"Id": "movie", "Type": "Movie", "UserData": {"Played": true}}),
            json!({"Id": "collection", "Type": "BoxSet"}),
            json!({"Id": "genre", "Type": "Genre"}),
        ];
        let page = RawPage {
            envelope: None,
            items: items.iter().map(|item| item.to_string().into()).collect(),
        };
        assert_eq!(page.missing_user_data(), [1]);
    }

    #[test]
    fn pagination_returns_rest_when_limit_is_absent() {
        let items = Pagination {
            start_index: 1,
            limit: None,
        }
        .apply(vec![
            media_item("one"),
            media_item("two"),
            media_item("three"),
        ]);

        assert_eq!(item_ids(&items), vec!["two", "three"]);
    }

    #[test]
    fn pagination_returns_empty_when_start_is_out_of_range() {
        let items = Pagination {
            start_index: 2,
            limit: Some(10),
        }
        .apply(vec![media_item("one"), media_item("two")]);

        assert!(items.is_empty());
    }

    #[test]
    fn pagination_allows_zero_limit() {
        let items = Pagination {
            start_index: 0,
            limit: Some(0),
        }
        .apply(vec![media_item("one")]);

        assert!(items.is_empty());
    }

    #[test]
    fn only_counted_responses_have_the_counted_shape() {
        let bare = ItemsResponseVariants::Bare(Vec::new());
        let counted = ItemsResponseVariants::WithCount(ItemsResponseWithCount {
            items: Vec::new(),
            total_record_count: 0,
            start_index: 0,
        });
        assert_eq!(ResponseShape::of(&bare), ResponseShape::Bare);
        assert_eq!(ResponseShape::of(&counted), ResponseShape::Counted);
    }

    fn item_ids(items: &[MediaItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    fn media_item(id: &str) -> MediaItem {
        serde_json::from_value(json!({"Id": id, "Type": "Movie"})).unwrap()
    }
}
