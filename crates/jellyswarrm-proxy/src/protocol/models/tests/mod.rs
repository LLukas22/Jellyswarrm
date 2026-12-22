//! Verify proxy DTO serialization and deserialization against representative payloads.
use crate::protocol::models::{AuthenticateRequest, PlaybackRequest, PlaybackResponse};
use serde_json::{json, Value};
use std::fs;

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
