//! Jellyfin protocol request and response DTOs used by typed proxy behavior.
use jellyswarrm_macros::multi_case_struct;
use jellyswarrm_media::MediaSource;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::domain::security::Password;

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
#[derive(Default, Debug, Serialize, Deserialize, Clone)]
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

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{json, Value};

    use super::*;

    fn fixture<T: serde::de::DeserializeOwned>(name: &str) -> T {
        let path = format!(
            "{}/src/protocol/models/tests/files/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let json = fs::read_to_string(path).unwrap_or_else(|error| panic!("{name}: {error}"));
        serde_json::from_str(&json).unwrap_or_else(|error| panic!("{name}: {error}"))
    }

    fn live_source_with_extensions() -> Value {
        json!({
            "Id": "backend-source",
            "Type": "Default",
            "LiveStreamId": "backend-live-stream",
            "OpenToken": "opaque-open-token",
            "RequiresOpening": true,
            "RequiresClosing": false,
            "FutureSourceOptions": {
                "Modes": ["direct", "transcode"],
                "Nullable": null,
                "CaseSensitiveKey": "preserve"
            },
            "MediaStreams": [{
                "Index": 0,
                "Type": "Audio",
                "Codec": "aac",
                "FutureStreamMetadata": {
                    "Flags": [true, false],
                    "VendorData": {"ExactKey": "opaque"}
                }
            }]
        })
    }

    #[test]
    fn playback_roundtrip_preserves_request_response_and_nested_live_extensions() {
        let request_json = json!({
            "MediaSourceId": "proxy-source",
            "AutoOpenLiveStream": true,
            "AudioStreamIndex": 0,
            "DeviceProfile": {
                "Name": "Future client",
                "FutureProfileOptions": {"Values": [null, false, "opaque"]}
            },
            "FuturePlaybackOptions": {"Modes": ["live"], "Nullable": null},
            "FuturePlaybackFlag": false
        });
        let mut request: PlaybackRequest = serde_json::from_value(request_json.clone()).unwrap();
        request.media_source_id = Some("backend-source".into());
        let mut expected_request = request_json;
        expected_request["MediaSourceId"] = json!("backend-source");
        assert_eq!(serde_json::to_value(&request).unwrap(), expected_request);

        let response_json = json!({
            "PlaySessionId": "play-session",
            "MediaSources": [live_source_with_extensions()],
            "FutureNegotiationMetadata": {"Capabilities": ["live"], "Nullable": null}
        });
        let mut response: PlaybackResponse = serde_json::from_value(response_json.clone()).unwrap();
        response.media_sources[0].id = "proxy-source".into();
        let mut expected_response = response_json;
        expected_response["MediaSources"][0]["Id"] = json!("proxy-source");
        assert_eq!(serde_json::to_value(&response).unwrap(), expected_response);
    }

    #[test]
    fn authentication_accepts_jellyfin_and_kodi_password_keys_but_writes_canonical_key() {
        for key in ["Pw", "pw"] {
            let request: AuthenticateRequest =
                serde_json::from_value(json!({"Username":"alice", key:"s3cr3t"}))
                    .unwrap_or_else(|error| panic!("{key}: {error}"));
            assert_eq!(request.username, "alice", "{key}");
            assert_eq!(request.password.as_str(), "s3cr3t", "{key}");
            assert_eq!(
                serde_json::to_value(request).unwrap(),
                json!({"Username":"alice", "Pw":"s3cr3t"}),
                "{key}"
            );
        }
    }

    #[test]
    fn live_playback_request_fixture_retains_auto_open_and_user() {
        let request: PlaybackRequest = fixture("livetv_playback_request");
        assert_eq!(request.auto_open_live_stream, Some(true));
        assert_eq!(
            request.user_id.as_deref(),
            Some("807dd942804c4fe7bb6042e7fad22324")
        );
    }

    #[test]
    fn live_playback_response_fixture_retains_session_and_sources() {
        let response: PlaybackResponse = fixture("livetv_playback_response");
        assert_eq!(
            response.play_session_id.as_deref(),
            Some("680d095d98b64cbe879924c4419eb014")
        );
        assert!(!response.media_sources.is_empty());
    }
}
