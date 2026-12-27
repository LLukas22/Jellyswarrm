//! Buffered JSON bodies: read them, look up their fields, and re-encode them with
//! matching framing headers.
use reqwest::header;
use serde_json::Value;

use crate::{error::ApplicationError, protocol::url::single};

pub(crate) fn payload_from_request<T: serde::de::DeserializeOwned>(
    request: &reqwest::Request,
) -> Result<T, ApplicationError> {
    let bytes = request
        .body()
        .and_then(|body| body.as_bytes())
        .ok_or(ApplicationError::InvalidInput("missing JSON body"))?;
    serde_json::from_slice(bytes).map_err(ApplicationError::InvalidRequestJson)
}

/// Parse a non-empty `application/json` body; anything else is opaque.
pub(crate) fn json_body(request: &reqwest::Request) -> Option<Value> {
    if !is_json(request.headers()) {
        return None;
    }
    let bytes = request.body()?.as_bytes().unwrap_or_default();
    if bytes.is_empty() {
        return None;
    }
    serde_json::from_slice(bytes)
        .inspect_err(|error| tracing::error!("Failed to parse JSON body: {error}"))
        .ok()
}

fn is_json(headers: &header::HeaderMap) -> bool {
    let content_type = headers.get(header::CONTENT_TYPE);
    let content_type = content_type.and_then(|value| value.to_str().ok());
    content_type.is_some_and(|value| value.contains("application/json"))
}

pub(crate) fn set_json_body<T: serde::Serialize>(
    request: &mut reqwest::Request,
    payload: &T,
) -> Result<(), ApplicationError> {
    let json = serde_json::to_vec(payload).map_err(ApplicationError::Serialization)?;
    let typed = is_json(request.headers());
    let headers = request.headers_mut();
    if !typed {
        let content_type = header::HeaderValue::from_static("application/json");
        headers.insert(header::CONTENT_TYPE, content_type);
    }
    headers.insert(header::CONTENT_LENGTH, json.len().into());
    headers.remove(header::TRANSFER_ENCODING);
    *request.body_mut() = Some(json.into());
    Ok(())
}

/// The values of a field. Jellyfin reads field names in any case.
pub(crate) fn fields<'a>(object: &'a Value, name: &'a str) -> impl Iterator<Item = &'a Value> {
    let entries = object.as_object().into_iter().flatten();
    entries
        .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// The ID a body names in a field. Clients may send a blank one or `null`
/// instead of leaving it out.
pub(crate) fn id_field(body: &Value, name: &str) -> Result<Option<String>, ApplicationError> {
    let mut ids = Vec::new();
    for value in fields(body, name).filter(|value| !value.is_null()) {
        let id = value
            .as_str()
            .ok_or(ApplicationError::InvalidInput("an ID must be a string"))?;
        ids.extend((!id.trim().is_empty()).then(|| id.to_owned()));
    }
    single(ids, "conflicting IDs in the body")
}

#[cfg(test)]
mod tests {
    use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING};
    use serde_json::json;

    use super::*;

    #[test]
    fn set_json_body_replaces_length_and_removes_transfer_encoding() {
        let mut request = reqwest::Client::new()
            .post("http://localhost/Items")
            .header(CONTENT_LENGTH, "999")
            .header(TRANSFER_ENCODING, "chunked")
            .body("old body")
            .build()
            .unwrap();
        let payload = json!({"UnknownField": {"preserved": true}});

        set_json_body(&mut request, &payload).unwrap();

        let body = request.body().unwrap().as_bytes().unwrap();
        assert_eq!(
            request.headers()[CONTENT_LENGTH].to_str().unwrap(),
            body.len().to_string()
        );
        assert!(!request.headers().contains_key(TRANSFER_ENCODING));
        assert_eq!(request.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(
            payload_from_request::<serde_json::Value>(&request).unwrap(),
            payload
        );
    }

    #[test]
    fn missing_or_invalid_request_json_retains_input_causes() {
        let client = reqwest::Client::new();
        let missing = client.post("http://localhost/Items").build().unwrap();
        let invalid = client
            .post("http://localhost/Items")
            .body("{")
            .build()
            .unwrap();
        for request in [missing, invalid] {
            assert!(matches!(
                payload_from_request::<serde_json::Value>(&request).unwrap_err(),
                ApplicationError::InvalidInput(_) | ApplicationError::InvalidRequestJson(_)
            ));
        }
    }

    #[test]
    fn id_fields_match_any_case_skip_blanks_and_reject_conflicts() {
        for (body, expected) in [
            (json!({"ItemId": null, "itemid": "one"}), Some("one")),
            (json!({"ItemId": " ", "itemId": "one"}), Some("one")),
            (json!({"ItemId": "one", "itemId": "one"}), Some("one")),
            (json!({"Nested": {"ItemId": "one"}}), None),
            (json!([{"ItemId": "one"}]), None),
        ] {
            assert_eq!(id_field(&body, "ItemId").unwrap().as_deref(), expected);
        }
        for body in [
            json!({"ItemId": "one", "itemId": "two"}),
            json!({"ItemId": 42}),
        ] {
            let error = id_field(&body, "ItemId").unwrap_err();
            assert!(matches!(error, ApplicationError::InvalidInput(_)));
        }
    }
}
