//! Talk to backends: send a finished request and read JSON, or pass media and
//! playlists on to the player.
pub(crate) mod delivery;
pub(crate) mod hls;
use http::{HeaderMap, HeaderName, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::ApplicationError;

pub(crate) fn remove_hop_by_hop_headers(headers: &mut HeaderMap) {
    // Connection can nominate additional hop-by-hop fields, across multiple lines.
    let nominated: Vec<HeaderName> = headers
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    headers.remove(hyper::header::CONNECTION);
    headers.remove(HeaderName::from_static("keep-alive"));
    headers.remove(hyper::header::PROXY_AUTHENTICATE);
    headers.remove(hyper::header::PROXY_AUTHORIZATION);
    headers.remove(hyper::header::TE);
    headers.remove(hyper::header::TRAILER);
    headers.remove(HeaderName::from_static("trailers"));
    headers.remove(hyper::header::TRANSFER_ENCODING);
    headers.remove(hyper::header::UPGRADE);
}

/// The lowercase MIME type without its parameters.
pub(crate) fn mime_type(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(http::header::CONTENT_TYPE)?.to_str().ok()?;
    let mime = value.split(';').next()?.trim();
    Some(mime.to_ascii_lowercase())
}

/// The document as the backend sent it, so that decoding still sees duplicate
/// fields.
pub(crate) async fn execute(
    client: &reqwest::Client,
    request: reqwest::Request,
) -> Result<String, ApplicationError> {
    let response = client.execute(request).await;
    let response = response.map_err(ApplicationError::transport)?;
    if !response.status().is_success() {
        return Err(ApplicationError::UpstreamStatus(response.status()));
    }
    response.text().await.map_err(ApplicationError::transport)
}

pub(crate) async fn execute_status(
    client: &reqwest::Client,
    request: reqwest::Request,
) -> Result<StatusCode, ApplicationError> {
    let response = client.execute(request).await;
    Ok(response.map_err(ApplicationError::transport)?.status())
}

/// Decode the original document here, never through a JSON Value intermediary.
pub(crate) async fn execute_json_request<T: DeserializeOwned>(
    client: &reqwest::Client,
    request: reqwest::Request,
) -> Result<T, ApplicationError> {
    serde_json::from_str(&execute(client, request).await?)
        .map_err(ApplicationError::InvalidUpstreamJson)
}

/// Decode JSON that the proxy has already translated.
pub(crate) fn response_json_to_payload<T: DeserializeOwned>(
    payload: Value,
) -> Result<T, ApplicationError> {
    // Tracking the path slows decoding, so only a failed payload is decoded again for it.
    T::deserialize(&payload).map_err(|cause| {
        let path = serde_path_to_error::deserialize::<_, T>(&payload)
            .err()
            .map(|error| error.path().to_string())
            .unwrap_or_default();
        ApplicationError::InvalidProcessedJson { path, cause }
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use http::header::{HeaderValue, CONNECTION};
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

    use super::*;

    /// A backend that answers one request, if it still has its own header.
    async fn upstream(answer: ResponseTemplate) -> (MockServer, reqwest::Request) {
        let upstream = MockServer::start().await;
        Mock::given(matchers::header("x-extension", "retained"))
            .respond_with(answer)
            .expect(1)
            .mount(&upstream)
            .await;
        let request = reqwest::Client::new().get(upstream.uri());
        let request = request.header("x-extension", "retained").build().unwrap();
        (upstream, request)
    }

    #[tokio::test]
    async fn documents_are_returned_as_sent() {
        for document in ["not JSON", r#"{"Id":"one","Id":"two"}"#] {
            let answer = ResponseTemplate::new(200).set_body_string(document);
            let (_upstream, request) = upstream(answer).await;
            let received = execute(&reqwest::Client::new(), request).await.unwrap();
            assert_eq!(received, document);
        }
    }

    #[tokio::test]
    async fn transport_errors_do_not_name_the_authenticated_url() {
        // Unsupported scheme fails locally and deterministically, without traffic.
        let url = "ftp://localhost/Items?api_key=private-token";
        let request = reqwest::Request::new(http::Method::GET, url.parse().unwrap());
        let error = execute(&reqwest::Client::new(), request).await.unwrap_err();
        assert!(matches!(error, ApplicationError::UpstreamTransport(_)));
        let cause = error.source().unwrap().downcast_ref::<reqwest::Error>();
        assert!(cause.unwrap().url().is_none());
        assert!(!format!("{error:?}").contains("private-token"));
    }

    #[tokio::test]
    async fn the_backends_status_decides_whether_a_sibling_may_answer() {
        for (status, eligible) in [
            (401, true),
            (403, true),
            (404, true),
            (400, false),
            (503, true),
        ] {
            let (_upstream, request) = upstream(ResponseTemplate::new(status)).await;
            let error = execute(&reqwest::Client::new(), request).await.unwrap_err();
            assert!(matches!(error, ApplicationError::UpstreamStatus(actual) if actual == status));
            assert_eq!(error.allows_detail_fallback(), eligible);
        }
    }

    #[tokio::test]
    async fn decoding_keeps_its_cause_and_refuses_duplicate_fields() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            #[serde(rename = "Id")]
            _id: String,
        }
        for (document, reason) in [
            ("not JSON", "expected ident"),
            (r#"{"unexpected":true}"#, "missing field"),
            (r#"{"Id":"one","Id":"two"}"#, "duplicate field"),
        ] {
            let answer = ResponseTemplate::new(200).set_body_string(document);
            let (_upstream, request) = upstream(answer).await;
            let result = execute_json_request::<Item>(&reqwest::Client::new(), request).await;
            let error = result.unwrap_err();
            assert!(matches!(error, ApplicationError::InvalidUpstreamJson(_)));
            let cause = error.source().unwrap().downcast_ref::<serde_json::Error>();
            assert!(cause.unwrap().to_string().contains(reason), "{cause:?}");
            assert!(!format!("{error:?}").contains(document));
        }
    }

    #[test]
    fn processed_payload_failure_names_the_field_but_not_its_value() {
        use jellyswarrm_media::ItemsResponseWithCount;
        for (item, expected) in [
            (
                serde_json::json!({"Id": "a", "Type": "Movie", "MediaSources": [{"Name": "x"}]}),
                "invalid processed JSON at Items[0].MediaSources[0]: missing field `Id`",
            ),
            (
                serde_json::json!({"Id": "a", "Type": "Movie", "ProductionYear": "a \"private\" value"}),
                "invalid processed JSON at Items[0].ProductionYear: \
                 invalid type: string \"…\", expected i32",
            ),
        ] {
            let page = serde_json::json!({"Items": [item], "TotalRecordCount": 1, "StartIndex": 0});
            let error = response_json_to_payload::<ItemsResponseWithCount>(page).unwrap_err();
            assert_eq!(crate::error::diagnostic(&error), expected);
        }
    }

    #[test]
    fn removes_all_connection_nominated_fields_and_preserves_end_to_end_headers() {
        let mut headers = HeaderMap::new();
        headers.append(
            CONNECTION,
            HeaderValue::from_static("keep-alive, X-Transport"),
        );
        headers.append(
            CONNECTION,
            HeaderValue::from_static("x-other, , invalid name"),
        );
        for name in [
            "keep-alive",
            "x-transport",
            "x-other",
            "transfer-encoding",
            "upgrade",
        ] {
            headers.insert(name, HeaderValue::from_static("hop"));
        }
        headers.insert("x-extension", HeaderValue::from_static("retained"));
        headers.insert("content-encoding", HeaderValue::from_static("gzip"));
        remove_hop_by_hop_headers(&mut headers);
        assert_eq!(headers.len(), 2);
        assert_eq!(headers["x-extension"], "retained");
        assert_eq!(headers["content-encoding"], "gzip");
    }
}
