//! Jellyfin protocol request and response DTOs used by typed proxy behavior.
pub(crate) mod enums;

use std::collections::HashMap;

use jellyswarrm_macros::multi_case_struct;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::{
    domain::security::Password,
    protocol::models::{enums::CollectionType, jellyfin::enums::BaseItemKind},
};

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub(crate) enum StreamIndex {
    Int(i32),
    Str(String),
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub(crate) struct PlaybackRequest {
    pub(crate) always_burn_in_subtitle_when_transcoding: Option<bool>,
    pub(crate) audio_stream_index: Option<StreamIndex>,
    pub(crate) auto_open_live_stream: Option<bool>,
    pub(crate) is_playback: Option<bool>,
    pub(crate) max_streaming_bitrate: Option<i64>,
    pub(crate) media_source_id: Option<String>,
    pub(crate) start_time_ticks: Option<i64>,
    pub(crate) subtitle_stream_index: Option<StreamIndex>,
    pub(crate) user_id: Option<String>,
    pub(crate) device_profile: Option<serde_json::Value>,

    #[serde(flatten)]
    pub(crate) extra: std::collections::HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct PlaybackResponse {
    pub(crate) media_sources: Vec<MediaSource>,
    pub(crate) play_session_id: Option<String>,

    #[serde(flatten)]
    pub(crate) extra: std::collections::HashMap<String, serde_json::Value>,
}

#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct AuthenticateRequest {
    pub(crate) username: String,
    #[serde(rename = "Pw", alias = "pw")]
    pub(crate) password: Password,
}

#[multi_case_struct(pascal, camel)]
#[derive(Debug, Deserialize)]
pub(crate) struct ChangePasswordRequest {
    pub(crate) current_pw: Option<Password>,
    pub(crate) new_pw: Option<Password>,
    #[serde(default)]
    pub(crate) reset_password: bool,
}

#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct AuthenticateResponse {
    pub(crate) user: User,
    pub(crate) session_info: SessionInfo,
    pub(crate) access_token: String,
    pub(crate) server_id: String,
}

#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct PublicServerInfo {
    pub(crate) local_address: String,
    pub(crate) server_name: String,
    pub(crate) version: String,
    pub(crate) product_name: String,
    pub(crate) operating_system: String,
    pub(crate) id: String,
    pub(crate) startup_wizard_completed: bool,
}

/// The anonymous `/Users/Public` view of a user: enough for a login tile, without
/// a policy (SDK clients treat a present policy's fields as required).
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct PublicUser {
    pub(crate) name: String,
    pub(crate) server_id: String,
    pub(crate) id: String,
    pub(crate) has_password: bool,
    pub(crate) has_configured_password: bool,
    pub(crate) has_configured_easy_password: bool,
    pub(crate) enable_auto_login: bool,
}

#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct CastReceiverApplication {
    pub(crate) id: String,
    pub(crate) name: String,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct ServerInfo {
    pub(crate) operating_system_display_name: Option<String>,
    pub(crate) has_pending_restart: Option<bool>,
    pub(crate) is_shutting_down: Option<bool>,
    pub(crate) supports_library_monitor: Option<bool>,
    pub(crate) web_socket_port_number: Option<i32>,
    pub(crate) completed_installations: Option<serde_json::Value>,
    pub(crate) can_self_restart: Option<bool>,
    pub(crate) can_launch_web_browser: Option<bool>,
    pub(crate) program_data_path: Option<String>,
    pub(crate) web_path: Option<String>,
    pub(crate) items_by_name_path: Option<String>,
    pub(crate) cache_path: Option<String>,
    pub(crate) log_path: Option<String>,
    pub(crate) internal_metadata_path: Option<String>,
    pub(crate) transcoding_temp_path: Option<String>,
    pub(crate) cast_receiver_applications: Option<Vec<CastReceiverApplication>>,
    pub(crate) has_update_available: Option<bool>,
    pub(crate) encoder_location: Option<String>,
    pub(crate) system_architecture: Option<String>,
    pub(crate) local_address: String,
    pub(crate) server_name: String,
    pub(crate) version: Option<String>,
    pub(crate) operating_system: Option<String>,
    pub(crate) id: String,
    pub(crate) startup_wizard_completed: Option<bool>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct User {
    pub(crate) name: String,
    pub(crate) server_id: String,
    pub(crate) id: String,
    pub(crate) policy: UserPolicy,
    #[serde(flatten)]
    pub(crate) extra: std::collections::HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct UserConfiguration {
    pub(crate) play_default_audio_track: bool,
    pub(crate) subtitle_language_preference: String,
    pub(crate) display_missing_episodes: bool,
    pub(crate) grouped_folders: Vec<String>,
    pub(crate) subtitle_mode: String,
    pub(crate) display_collections_view: bool,
    pub(crate) enable_local_password: bool,
    pub(crate) ordered_views: Vec<String>,
    pub(crate) latest_items_excludes: Vec<String>,
    pub(crate) my_media_excludes: Vec<String>,
    pub(crate) hide_played_in_latest: bool,
    pub(crate) remember_audio_selections: bool,
    pub(crate) remember_subtitle_selections: bool,
    pub(crate) enable_next_episode_auto_play: bool,
    pub(crate) cast_receiver_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SyncPlayUserAccessType {
    CreateAndJoinGroups,
    JoinGroups,
    None,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct UserPolicy {
    pub(crate) is_administrator: bool,
    pub(crate) sync_play_access: SyncPlayUserAccessType,
    #[serde(flatten)]
    pub(crate) extra: std::collections::HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct SessionInfo {
    pub(crate) user_id: String,
    pub(crate) user_name: String,
    pub(crate) server_id: String,
    #[serde(flatten)]
    pub(crate) extra: std::collections::HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct PlayState {
    pub(crate) can_seek: Option<bool>,
    pub(crate) is_paused: Option<bool>,
    pub(crate) is_muted: Option<bool>,
    pub(crate) repeat_mode: Option<String>,
    pub(crate) playback_order: Option<String>,
}

/// Jellyfin accepts lists as a JSON array, a comma-separated string
/// (jellyfin-kodi sends "Audio,Video") or null. Entries are trimmed and
/// empty ones dropped, whichever form the list arrives in.
fn list_or_comma_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ListOrString {
        List(Vec<String>),
        Text(String),
    }
    let entries = match Option::<ListOrString>::deserialize(d)? {
        None => Vec::new(),
        Some(ListOrString::List(list)) => list,
        Some(ListOrString::Text(text)) => text.split(',').map(str::to_owned).collect(),
    };
    Ok(entries
        .into_iter()
        .filter_map(|s| {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_owned())
        })
        .collect())
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Default, Serialize, Deserialize, Clone)]
#[serde(default)]
pub(crate) struct Capabilities {
    #[serde(deserialize_with = "list_or_comma_string")]
    pub(crate) playable_media_types: Vec<String>,
    #[serde(deserialize_with = "list_or_comma_string")]
    pub(crate) supported_commands: Vec<String>,
    pub(crate) supports_media_control: bool,
    pub(crate) supports_persistent_identifier: bool,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BrandingConfig {
    pub(crate) login_disclaimer: String,
    pub(crate) custom_css: String,
    pub(crate) splashscreen_enabled: bool,
}

impl Default for BrandingConfig {
    fn default() -> Self {
        Self {
            login_disclaimer:
                "You are using Jellyswarrm Proxy, a <b>reverse</b> proxy for Jellyfin.".to_string(),
            custom_css: String::new(),
            splashscreen_enabled: false,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct ItemsResponseWithCount {
    #[serde(rename = "Items")]
    pub(crate) items: Vec<MediaItem>,
    #[serde(rename = "TotalRecordCount")]
    pub(crate) total_record_count: i32,
    #[serde(rename = "StartIndex")]
    pub(crate) start_index: i32,
}

/// Accept either the wrapped response with count or a bare array of `MediaItem`.
#[derive(Debug, Serialize, Clone)]
#[serde(untagged)]
pub(crate) enum ItemsResponseVariants {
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
    pub(crate) fn items(&self) -> &[MediaItem] {
        match self {
            ItemsResponseVariants::WithCount(response) => &response.items,
            ItemsResponseVariants::Bare(items) => items,
        }
    }

    pub(crate) fn items_mut(&mut self) -> &mut Vec<MediaItem> {
        match self {
            ItemsResponseVariants::WithCount(response) => &mut response.items,
            ItemsResponseVariants::Bare(items) => items,
        }
    }

    /// Return number of items contained in either variant.
    pub(crate) fn len(&self) -> usize {
        match self {
            ItemsResponseVariants::WithCount(w) => w.items.len(),
            ItemsResponseVariants::Bare(v) => v.len(),
        }
    }

    /// Consume self and return the inner items as a plain `Vec`.
    pub(crate) fn into_items(self) -> Vec<MediaItem> {
        match self {
            ItemsResponseVariants::WithCount(w) => w.items,
            ItemsResponseVariants::Bare(v) => v,
        }
    }
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct MediaItem {
    pub(crate) name: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) album_artist: Option<String>,
    pub(crate) artists: Option<Vec<String>>,
    pub(crate) server_id: Option<String>,
    pub(crate) id: String,
    pub(crate) item_id: Option<String>,
    pub(crate) series_id: Option<String>,
    pub(crate) series_name: Option<String>,
    pub(crate) season_id: Option<String>,
    pub(crate) etag: Option<String>,
    pub(crate) date_created: Option<String>,
    pub(crate) can_delete: Option<bool>,
    pub(crate) can_download: Option<bool>,
    pub(crate) sort_name: Option<String>,
    pub(crate) external_urls: Option<Vec<ExternalUrl>>,
    pub(crate) path: Option<String>,
    pub(crate) enable_media_source_display: Option<bool>,
    pub(crate) channel_id: Option<String>,
    pub(crate) provider_ids: Option<serde_json::Value>,
    pub(crate) is_folder: Option<bool>,
    pub(crate) parent_id: Option<String>,
    pub(crate) parent_logo_item_id: Option<String>,
    pub(crate) parent_backdrop_item_id: Option<String>,
    pub(crate) parent_backdrop_image_tags: Option<Vec<String>>,
    pub(crate) parent_logo_image_tag: Option<String>,
    pub(crate) parent_thumb_item_id: Option<String>,
    pub(crate) parent_thumb_image_tag: Option<String>,
    #[serde(rename = "Type")]
    pub(crate) item_type: BaseItemKind,
    pub(crate) collection_type: Option<CollectionType>,
    pub(crate) user_data: Option<UserData>,
    pub(crate) child_count: Option<i32>,
    pub(crate) media_source_count: Option<i32>,
    pub(crate) display_preferences_id: Option<String>,
    pub(crate) tags: Option<Vec<String>>,
    pub(crate) series_primary_image_tag: Option<String>,
    #[serde(default, deserialize_with = "image_tags")]
    pub(crate) image_tags: Option<ImageTags>,
    pub(crate) backdrop_image_tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "image_blur_hashes")]
    pub(crate) image_blur_hashes: Option<ImageBlurHashes>,
    pub(crate) original_title: Option<String>,
    pub(crate) media_sources: Option<Vec<MediaSource>>,
    pub(crate) media_streams: Option<Vec<MediaStream>>,
    pub(crate) chapters: Option<Vec<Chapter>>,
    pub(crate) people: Option<Vec<Person>>,
    pub(crate) trickplay: Option<std::collections::HashMap<String, serde_json::Value>>,
    pub(crate) production_year: Option<i32>,
    pub(crate) run_time_ticks: Option<i64>,
    pub(crate) community_rating: Option<f32>,
    pub(crate) critic_rating: Option<f32>,
    pub(crate) official_rating: Option<String>,
    pub(crate) premiere_date: Option<String>,

    #[serde(flatten)]
    pub(crate) extra: std::collections::HashMap<String, serde_json::Value>,
}

impl MediaItem {
    pub(crate) fn supports_sort(sort_by: enums::ItemSortBy) -> bool {
        use enums::ItemSortBy::*;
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
                | PlayCount
                | DatePlayed
                | ParentIndexNumber
                | IndexNumber
                | StartDate
        )
    }

    fn extra_field(&self, name: &str) -> Option<&serde_json::Value> {
        self.extra
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    pub(crate) fn item_number(&self, name: &str) -> i64 {
        self.extra_field(name)
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(i64::MAX)
    }

    pub(crate) fn cmp_by(&self, other: &Self, sort_by: enums::ItemSortBy) -> std::cmp::Ordering {
        self.sort_value(sort_by).compare(&other.sort_value(sort_by))
    }

    pub(crate) fn sort_value(&self, field: enums::ItemSortBy) -> MediaSortValue<'_> {
        use enums::ItemSortBy::*;
        use MediaSortValue::*;

        let user_data = self.user_data.as_ref();
        match field {
            ParentIndexNumber => Integer(Some(self.item_number("ParentIndexNumber"))),
            IndexNumber => Integer(Some(self.item_number("IndexNumber"))),
            StartDate => Date(
                self.extra_field("StartDate")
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
            PremiereDate => Date(self.premiere_date.as_deref().map(Into::into)),
            DateCreated => Date(self.date_created.as_deref().map(Into::into)),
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
pub(crate) enum MediaSortValue<'a> {
    Integer(Option<i64>),
    Rating(f32),
    Text(String),
    OptionalText(Option<std::borrow::Cow<'a, str>>),
    Date(Option<std::borrow::Cow<'a, str>>),
    Unordered,
}

impl MediaSortValue<'_> {
    pub(crate) fn into_owned(self) -> MediaSortValue<'static> {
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

    pub(crate) fn compare(&self, other: &Self) -> std::cmp::Ordering {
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

pub(crate) fn compare_dates(left: Option<&str>, right: Option<&str>) -> std::cmp::Ordering {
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
pub(crate) struct MediaSource {
    pub(crate) protocol: Option<String>,
    pub(crate) id: String,
    pub(crate) path: Option<String>,
    #[serde(rename = "Type")]
    pub(crate) source_type: Option<String>,
    pub(crate) container: Option<String>,
    pub(crate) size: Option<i64>,
    pub(crate) name: Option<String>,
    pub(crate) is_remote: Option<bool>,
    pub(crate) etag: Option<String>,
    pub(crate) video_type: Option<String>,
    pub(crate) media_streams: Option<Vec<MediaStream>>,
    pub(crate) media_attachments: Option<Vec<serde_json::Value>>,
    pub(crate) formats: Option<Vec<String>>,
    pub(crate) bitrate: Option<i64>,
    pub(crate) required_http_headers: Option<serde_json::Value>,
    pub(crate) transcoding_sub_protocol: Option<String>,
    pub(crate) transcoding_url: Option<String>,
    pub(crate) stream_url: Option<String>,
    pub(crate) transcoding_container: Option<String>,
    pub(crate) default_audio_stream_index: Option<i32>,
    pub(crate) default_subtitle_stream_index: Option<i32>,

    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct MediaStream {
    pub(crate) codec: Option<String>,
    pub(crate) display_title: Option<String>,
    pub(crate) bit_rate: Option<i64>,
    pub(crate) bit_depth: Option<i32>,
    pub(crate) is_default: Option<bool>,
    pub(crate) is_forced: Option<bool>,
    pub(crate) height: Option<i32>,
    pub(crate) width: Option<i32>,
    pub(crate) average_frame_rate: Option<f64>,
    #[serde(rename = "Type")]
    pub(crate) stream_type: Option<String>,
    pub(crate) aspect_ratio: Option<String>,
    pub(crate) index: i32,
    pub(crate) is_text_subtitle_stream: Option<bool>,
    pub(crate) supports_external_stream: Option<bool>,
    pub(crate) pixel_format: Option<String>,
    pub(crate) video_range: Option<String>,
    pub(crate) video_range_type: Option<String>,
    pub(crate) level: Option<i32>,
    pub(crate) language: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) localized_default: Option<String>,
    pub(crate) localized_external: Option<String>,
    pub(crate) channel_layout: Option<String>,
    pub(crate) channels: Option<i32>,
    pub(crate) sample_rate: Option<i32>,
    pub(crate) delivery_url: Option<String>,
    pub(crate) delivery_method: Option<String>,

    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Chapter {
    pub(crate) start_position_ticks: Option<i64>,
    pub(crate) name: Option<String>,
    pub(crate) image_path: Option<String>,
    pub(crate) image_date_modified: Option<String>,
    pub(crate) image_tag: Option<String>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Person {
    pub(crate) name: Option<String>,
    pub(crate) id: Option<String>,
    pub(crate) role: Option<String>,
    #[serde(rename = "Type")]
    pub(crate) person_type: Option<String>,
    pub(crate) primary_image_tag: Option<String>,
    #[serde(default, deserialize_with = "image_blur_hashes")]
    pub(crate) image_blur_hashes: Option<ImageBlurHashes>,
}

#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Studio {
    pub(crate) name: String,
    pub(crate) id: String,
}
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct GenreItem {
    pub(crate) name: String,
    pub(crate) id: String,
}
/// Metadata plugins supply these, and Jellyfin omits whatever they leave null.
#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct ExternalUrl {
    pub(crate) name: Option<String>,
    pub(crate) url: Option<String>,
}

#[skip_serializing_none]
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct UserData {
    pub(crate) rating: Option<f64>,
    pub(crate) likes: Option<bool>,
    pub(crate) playback_position_ticks: i64,
    pub(crate) play_count: i32,
    pub(crate) is_favorite: bool,
    pub(crate) played: bool,
    pub(crate) key: Option<String>,
    pub(crate) item_id: Option<String>,
    pub(crate) played_percentage: Option<f64>,
    pub(crate) last_played_date: Option<String>,
    pub(crate) unplayed_item_count: Option<i32>,
}

pub(crate) type ImageTags = std::collections::HashMap<String, String>;

pub(crate) type ImageBlurHashes =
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
