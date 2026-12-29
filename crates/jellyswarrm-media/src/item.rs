//! Media items and listing envelopes in Jellyfin's wire format.
use std::collections::HashMap;

use jellyswarrm_macros::multi_case_struct;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::{BaseItemKind, CollectionType, ItemSortBy};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ItemsResponseWithCount {
    #[serde(rename = "Items")]
    pub items: Vec<MediaItem>,
    #[serde(rename = "TotalRecordCount")]
    pub total_record_count: i32,
    #[serde(rename = "StartIndex")]
    pub start_index: i32,
}

/// Accept either the wrapped response with count or a bare array of `MediaItem`.
#[derive(Debug, Serialize, Clone)]
#[serde(untagged)]
pub enum ItemsResponseVariants {
    WithCount(ItemsResponseWithCount),
    Bare(Vec<MediaItem>),
}

/// Chooses the variant from the document's shape. A derived untagged enum
/// would first copy the whole page into an intermediate tree to try each
/// variant in turn, which dominated decoding large listings.
impl<'de> Deserialize<'de> for ItemsResponseVariants {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Variants;
        impl<'de> serde::de::Visitor<'de> for Variants {
            type Value = ItemsResponseVariants;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an items response or an array of items")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                ItemsResponseWithCount::deserialize(serde::de::value::MapAccessDeserializer::new(
                    map,
                ))
                .map(ItemsResponseVariants::WithCount)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                Vec::<MediaItem>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(ItemsResponseVariants::Bare)
            }
        }
        deserializer.deserialize_any(Variants)
    }
}

impl ItemsResponseVariants {
    pub fn items(&self) -> &[MediaItem] {
        match self {
            ItemsResponseVariants::WithCount(response) => &response.items,
            ItemsResponseVariants::Bare(items) => items,
        }
    }

    pub fn items_mut(&mut self) -> &mut Vec<MediaItem> {
        match self {
            ItemsResponseVariants::WithCount(response) => &mut response.items,
            ItemsResponseVariants::Bare(items) => items,
        }
    }

    /// Return number of items contained in either variant.
    #[expect(
        clippy::len_without_is_empty,
        reason = "Callers only compare and report page sizes"
    )]
    pub fn len(&self) -> usize {
        match self {
            ItemsResponseVariants::WithCount(w) => w.items.len(),
            ItemsResponseVariants::Bare(v) => v.len(),
        }
    }

    /// Consume self and return the inner items as a plain `Vec`.
    pub fn into_items(self) -> Vec<MediaItem> {
        match self {
            ItemsResponseVariants::WithCount(w) => w.items,
            ItemsResponseVariants::Bare(v) => v,
        }
    }
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MediaItem {
    pub name: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub artists: Option<Vec<String>>,
    pub server_id: Option<String>,
    pub id: String,
    pub item_id: Option<String>,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season_id: Option<String>,
    pub etag: Option<String>,
    pub date_created: Option<String>,
    pub can_delete: Option<bool>,
    pub can_download: Option<bool>,
    pub sort_name: Option<String>,
    pub external_urls: Option<Vec<ExternalUrl>>,
    pub path: Option<String>,
    pub enable_media_source_display: Option<bool>,
    pub channel_id: Option<String>,
    pub provider_ids: Option<serde_json::Value>,
    pub is_folder: Option<bool>,
    pub parent_id: Option<String>,
    pub parent_logo_item_id: Option<String>,
    pub parent_backdrop_item_id: Option<String>,
    pub parent_backdrop_image_tags: Option<Vec<String>>,
    pub parent_logo_image_tag: Option<String>,
    pub parent_thumb_item_id: Option<String>,
    pub parent_thumb_image_tag: Option<String>,
    #[serde(rename = "Type")]
    pub item_type: BaseItemKind,
    pub collection_type: Option<CollectionType>,
    pub user_data: Option<UserData>,
    pub child_count: Option<i32>,
    pub media_source_count: Option<i32>,
    pub display_preferences_id: Option<String>,
    pub tags: Option<Vec<String>>,
    pub series_primary_image_tag: Option<String>,
    #[serde(default, deserialize_with = "image_tags")]
    pub image_tags: Option<ImageTags>,
    pub backdrop_image_tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "image_blur_hashes")]
    pub image_blur_hashes: Option<ImageBlurHashes>,
    pub original_title: Option<String>,
    pub media_sources: Option<Vec<MediaSource>>,
    pub media_streams: Option<Vec<MediaStream>>,
    pub chapters: Option<Vec<Chapter>>,
    pub people: Option<Vec<Person>>,
    pub trickplay: Option<std::collections::HashMap<String, serde_json::Value>>,
    pub production_year: Option<i32>,
    pub run_time_ticks: Option<i64>,
    pub community_rating: Option<f64>,
    pub critic_rating: Option<f64>,
    pub official_rating: Option<String>,
    pub premiere_date: Option<String>,

    #[serde(flatten)]
    pub extra: std::collections::HashMap<String, serde_json::Value>,
}

impl MediaItem {
    /// The Live TV entry among a viewer's libraries.
    pub fn is_live_tv_user_view(&self) -> bool {
        self.collection_type == Some(CollectionType::LiveTv)
            && self.item_type == BaseItemKind::UserView
    }

    pub fn supports_sort(sort_by: ItemSortBy) -> bool {
        use ItemSortBy::*;
        matches!(
            sort_by,
            SortName
                | Name
                | IsFolder
                | AlbumArtist
                | Album
                | Artist
                | ProductionYear
                | Runtime
                | CommunityRating
                | CriticRating
                | OfficialRating
                | PremiereDate
                | DateCreated
                | DateLastContentAdded
                | SeriesSortName
                | PlayCount
                | DatePlayed
                | ParentIndexNumber
                | IndexNumber
                | StartDate
        )
    }

    /// A numeric field without one of its own here, such as `IndexNumber`.
    pub fn number(&self, name: &str) -> Option<i64> {
        self.extra.get(name)?.as_i64()
    }

    /// When something was last added to a folder.
    pub fn last_media_added(&self) -> Option<&str> {
        self.extra.get("DateLastMediaAdded")?.as_str()
    }

    pub fn cmp_by(&self, other: &Self, sort_by: ItemSortBy) -> std::cmp::Ordering {
        self.sort_value(sort_by).compare(&other.sort_value(sort_by))
    }

    pub fn sort_value(&self, field: ItemSortBy) -> MediaSortValue<'_> {
        use ItemSortBy::*;
        use MediaSortValue::*;

        let user_data = self.user_data.as_ref();
        match field {
            ParentIndexNumber => {
                Integer(Some(self.number("ParentIndexNumber").unwrap_or(i64::MAX)))
            }
            IndexNumber => Integer(Some(self.number("IndexNumber").unwrap_or(i64::MAX))),
            StartDate => Date(
                self.extra
                    .get("StartDate")
                    .and_then(serde_json::Value::as_str)
                    .map(Into::into),
            ),
            SortName => Text(
                self.sort_name
                    .as_deref()
                    .or(self.name.as_deref())
                    .unwrap_or("")
                    .to_lowercase(),
            ),
            // Jellyfin lists folders first in ascending order.
            IsFolder => Integer(Some(i64::from(self.is_folder != Some(true)))),
            Name => Text(self.name.as_deref().unwrap_or("").to_lowercase()),
            AlbumArtist => Text(self.album_artist.as_deref().unwrap_or("").to_lowercase()),
            Album => Text(self.album.as_deref().unwrap_or("").to_lowercase()),
            Artist => Text(
                self.artists
                    .as_ref()
                    .and_then(|artists| artists.first())
                    .map(String::as_str)
                    .unwrap_or("")
                    .to_lowercase(),
            ),
            ProductionYear => Integer(self.production_year.map(i64::from)),
            Runtime => Integer(self.run_time_ticks),
            CommunityRating => Rating(self.community_rating.unwrap_or(0.0)),
            CriticRating => Rating(self.critic_rating.unwrap_or(0.0)),
            OfficialRating => OptionalText(self.official_rating.as_deref().map(Into::into)),
            // Jellyfin dates a title that only has a year to the start of it.
            PremiereDate => Date(match (&self.premiere_date, self.production_year) {
                (Some(date), _) => Some(date.into()),
                (None, Some(year)) => Some(format!("{year:04}-01-01T00:00:00Z").into()),
                (None, None) => None,
            }),
            DateCreated => Date(self.date_created.as_deref().map(Into::into)),
            DateLastContentAdded => Date(self.last_media_added().map(Into::into)),
            SeriesSortName => Text(self.series_name.clone().unwrap_or_default()),
            PlayCount => Integer(Some(user_data.map_or(0, |data| i64::from(data.play_count)))),
            DatePlayed => Date(
                user_data
                    .and_then(|data| data.last_played_date.as_deref())
                    .map(Into::into),
            ),
            _ => Unordered,
        }
    }
}

#[derive(Debug)]
pub enum MediaSortValue<'a> {
    Integer(Option<i64>),
    Rating(f64),
    Text(String),
    OptionalText(Option<std::borrow::Cow<'a, str>>),
    Date(Option<std::borrow::Cow<'a, str>>),
    Unordered,
}

impl MediaSortValue<'_> {
    pub fn into_owned(self) -> MediaSortValue<'static> {
        use MediaSortValue::*;
        match self {
            Integer(value) => Integer(value),
            Rating(value) => Rating(value),
            Text(value) => Text(value),
            OptionalText(value) => OptionalText(value.map(|value| value.into_owned().into())),
            Date(value) => Date(value.map(|value| value.into_owned().into())),
            Unordered => Unordered,
        }
    }

    pub fn compare(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        use MediaSortValue::*;
        match (self, other) {
            (Integer(left), Integer(right)) => left.cmp(right),
            (Rating(left), Rating(right)) => left.partial_cmp(right).unwrap_or(Ordering::Equal),
            (Text(left), Text(right)) => left.cmp(right),
            (OptionalText(left), OptionalText(right)) => left.cmp(right),
            (Date(left), Date(right)) => compare_dates(left.as_deref(), right.as_deref()),
            _ => Ordering::Equal,
        }
    }
}

pub fn compare_dates(left: Option<&str>, right: Option<&str>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => match (
            chrono::DateTime::parse_from_rfc3339(left),
            chrono::DateTime::parse_from_rfc3339(right),
        ) {
            (Ok(left_date), Ok(right_date)) => left_date.cmp(&right_date),
            _ => left.cmp(right),
        },
        _ => left.cmp(&right),
    }
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MediaSource {
    pub protocol: Option<String>,
    pub id: String,
    pub path: Option<String>,
    #[serde(rename = "Type")]
    pub source_type: Option<String>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub name: Option<String>,
    pub is_remote: Option<bool>,
    pub etag: Option<String>,
    pub video_type: Option<String>,
    pub media_streams: Option<Vec<MediaStream>>,
    pub media_attachments: Option<Vec<serde_json::Value>>,
    pub formats: Option<Vec<String>>,
    pub bitrate: Option<i64>,
    pub required_http_headers: Option<serde_json::Value>,
    pub transcoding_sub_protocol: Option<String>,
    pub transcoding_url: Option<String>,
    pub stream_url: Option<String>,
    pub transcoding_container: Option<String>,
    pub default_audio_stream_index: Option<i32>,
    pub default_subtitle_stream_index: Option<i32>,

    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MediaStream {
    pub codec: Option<String>,
    pub display_title: Option<String>,
    pub bit_rate: Option<i64>,
    pub bit_depth: Option<i32>,
    pub is_default: Option<bool>,
    pub is_forced: Option<bool>,
    pub height: Option<i32>,
    pub width: Option<i32>,
    pub average_frame_rate: Option<f64>,
    #[serde(rename = "Type")]
    pub stream_type: Option<String>,
    pub aspect_ratio: Option<String>,
    pub index: i32,
    pub is_text_subtitle_stream: Option<bool>,
    pub supports_external_stream: Option<bool>,
    pub pixel_format: Option<String>,
    pub video_range: Option<String>,
    pub video_range_type: Option<String>,
    pub level: Option<i32>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub localized_default: Option<String>,
    pub localized_external: Option<String>,
    pub channel_layout: Option<String>,
    pub channels: Option<i32>,
    pub sample_rate: Option<i32>,
    pub delivery_url: Option<String>,
    pub delivery_method: Option<String>,

    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Chapter {
    pub start_position_ticks: Option<i64>,
    pub name: Option<String>,
    pub image_path: Option<String>,
    pub image_date_modified: Option<String>,
    pub image_tag: Option<String>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Person {
    pub name: Option<String>,
    pub id: Option<String>,
    pub role: Option<String>,
    #[serde(rename = "Type")]
    pub person_type: Option<String>,
    pub primary_image_tag: Option<String>,
    #[serde(default, deserialize_with = "image_blur_hashes")]
    pub image_blur_hashes: Option<ImageBlurHashes>,
}

/// Metadata plugins supply these, and Jellyfin omits whatever they leave null.
#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ExternalUrl {
    pub name: Option<String>,
    pub url: Option<String>,
}

// Every wire field belongs to exactly one group. Only the latter two are
// retained per viewer, and only playback moves between merged copies.
macro_rules! user_data {
    (shared { $($key:ident: $kt:ty,)* }
     personal { $($own:ident: $ot:ty,)* }
     playback { $($play:ident: $pt:ty,)* }) => {
        #[skip_serializing_none]
        #[multi_case_struct(pascal, camel)]
        #[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
        pub struct UserData {
            $(pub $key: $kt,)*
            $(pub $own: $ot,)*
            $(pub $play: $pt,)*
        }

        #[multi_case_struct(pascal, camel)]
        #[derive(Debug, Default, Deserialize, Clone, PartialEq)]
        pub struct PersonalData {
            $(pub $own: $ot,)*
            $(pub $play: $pt,)*
        }

        impl UserData {
            pub fn take_personal(&mut self) -> Option<PersonalData> {
                let data = PersonalData {
                    $($own: std::mem::take(&mut self.$own),)*
                    $($play: std::mem::take(&mut self.$play),)*
                };
                (data != PersonalData::default()).then_some(data)
            }

            pub fn put_personal(&mut self, data: &PersonalData) {
                $(self.$own.clone_from(&data.$own);)*
                $(self.$play.clone_from(&data.$play);)*
            }
        }

        impl From<&PersonalData> for UserData {
            fn from(data: &PersonalData) -> Self {
                let mut user_data = Self::default();
                user_data.put_personal(data);
                user_data
            }
        }

        impl From<UserData> for PersonalData {
            fn from(data: UserData) -> Self {
                Self { $($own: data.$own,)* $($play: data.$play,)* }
            }
        }

        playback!(UserData, $($play),*);
        playback!(PersonalData, $($play),*);
    };
}

macro_rules! playback {
    ($model:ty, $($field:ident),*) => {
        impl Playback for $model {
            fn copy_playback(&mut self, other: &Self) {
                $(self.$field.clone_from(&other.$field);)*
            }

            fn add_preferences(&mut self, other: &Self) {
                self.is_favorite |= other.is_favorite;
                self.likes = self.likes.or(other.likes);
                self.rating = self.rating.or(other.rating);
            }

            fn is_resumable(&self) -> bool {
                let partly = |played: f64| played > 0.0 && played < 100.0;
                self.playback_position_ticks > 0 || self.played_percentage.is_some_and(partly)
            }

            fn rank(&self) -> PlaybackRank {
                let date = self.last_played_date.as_deref()
                    .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok());
                (date, self.played || self.play_count > 0 || self.playback_position_ticks > 0)
            }
        }
    };
}

user_data! {
    shared {
        key: Option<String>,
        item_id: Option<String>,
    }
    personal {
        rating: Option<f64>,
        likes: Option<bool>,
        is_favorite: bool,
        unplayed_item_count: Option<i32>,
    }
    playback {
        playback_position_ticks: i64,
        play_count: i32,
        played: bool,
        played_percentage: Option<f64>,
        last_played_date: Option<String>,
    }
}

type PlaybackRank = (Option<chrono::DateTime<chrono::FixedOffset>>, bool);

pub trait Playback {
    fn rank(&self) -> PlaybackRank;
    fn copy_playback(&mut self, other: &Self);
    /// Add the favorite mark and rating of another copy.
    fn add_preferences(&mut self, other: &Self);
    /// Whether it was started but not finished. Of a show, that is what was
    /// played of its episodes.
    fn is_resumable(&self) -> bool;
}

pub type ImageTags = std::collections::HashMap<String, String>;

pub type ImageBlurHashes =
    std::collections::HashMap<String, std::collections::HashMap<String, String>>;

/// Jellyfin's schema allows null tags and hashes. They name no image, so they
/// are dropped instead of failing the whole item.
fn image_tags<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<ImageTags>, D::Error> {
    let tags = Option::<HashMap<String, Option<String>>>::deserialize(d)?;
    Ok(tags.map(without_nulls))
}

fn image_blur_hashes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<ImageBlurHashes>, D::Error> {
    let hashes =
        Option::<HashMap<String, Option<HashMap<String, Option<String>>>>>::deserialize(d)?;
    Ok(hashes.map(|kinds| {
        without_nulls(kinds)
            .into_iter()
            .map(|(kind, hashes)| (kind, without_nulls(hashes)))
            .collect()
    }))
}

fn without_nulls<T>(map: HashMap<String, Option<T>>) -> HashMap<String, T> {
    map.into_iter()
        .filter_map(|(key, value)| Some((key, value?)))
        .collect()
}

/// A title is a favorite if any copy is. Take playback fields together from the
/// most recently played copy. In particular, a newer completion (zero position)
/// must beat an older, partially watched version.
/// Older servers can omit LastPlayedDate; only then use evidence of playback
/// as a fallback, keeping the preferred copy on ties. The returned index
/// identifies the winner when the preferred copy is candidate zero.
pub fn merge_playback_user_data<'a, T: Playback + Clone + 'a>(
    base: &mut Option<T>,
    candidates: impl IntoIterator<Item = Option<&'a T>>,
) -> usize {
    let mut selected = 0;
    for (index, candidate) in candidates.into_iter().enumerate() {
        let Some(candidate) = candidate else { continue };
        let Some(current) = base else {
            selected = index;
            *base = Some(candidate.clone());
            continue;
        };
        current.add_preferences(candidate);
        if candidate.rank() > current.rank() {
            selected = index;
            current.copy_playback(candidate);
        }
    }
    selected
}

#[cfg(test)]
mod hydration_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splitting_and_restoring_user_data_preserves_the_wire_shape() {
        let mut wire = json!({"Key":"key","ItemId":"id","Played":false,"PlayCount":0,"PlaybackPositionTicks":0,"IsFavorite":false});
        let mut data: UserData = serde_json::from_value(wire.clone()).unwrap();
        assert!(data.take_personal().is_none());
        assert_eq!(serde_json::to_value(&data).unwrap(), wire);
        wire["Played"] = true.into();
        wire["Likes"] = false.into();
        wire["Rating"] = 4.5.into();
        wire["PlayedPercentage"] = 100.0.into();
        wire["LastPlayedDate"] = "2026-01-02T00:00:00Z".into();
        wire["UnplayedItemCount"] = 0.into();
        let mut personal: UserData = serde_json::from_value(wire.clone()).unwrap();
        let overlay = personal.take_personal().unwrap();
        assert_eq!(personal, data);
        data.put_personal(&overlay);
        assert_eq!(serde_json::to_value(data).unwrap(), wire);
        assert!(size_of::<PersonalData>() < size_of::<UserData>());
    }
}
