//! Decode upstream JSON documents into typed workflow results.
use crate::application::error::{ApplicationError, PayloadError};
use crate::upstream::json;

pub(crate) fn response_json_to_payload<T: serde::de::DeserializeOwned>(
    payload: serde_json::Value,
) -> Result<T, ApplicationError> {
    // Tracking the path slows decoding, so only a failed payload is decoded again for it.
    T::deserialize(&payload).map_err(|cause| {
        let path = serde_path_to_error::deserialize::<_, T>(&payload)
            .err()
            .map(|error| error.path().to_string())
            .unwrap_or_default();
        ApplicationError::InvalidProcessedJson(PayloadError { path, cause })
    })
}

/// Decode the original document here, never through a JSON Value intermediary.
pub(crate) async fn execute_json_request<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    request: reqwest::Request,
) -> Result<T, ApplicationError> {
    serde_json::from_str(&json::execute(client, request).await?)
        .map_err(ApplicationError::InvalidUpstreamJson)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::json::JsonTransportError;
    use std::error::Error;
    use wiremock::{
        matchers::{header, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn concrete_execution_preserves_json_cause_and_rejects_duplicate_dto_fields() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            #[serde(rename = "Id")]
            _id: String,
        }
        for document in ["not JSON", r#"{"Id":"one","Id":"two"}"#] {
            let upstream = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(document))
                .mount(&upstream)
                .await;
            let client = reqwest::Client::new();
            let request = client.get(upstream.uri()).build().unwrap();
            let error = execute_json_request::<Item>(&client, request)
                .await
                .unwrap_err();
            assert!(matches!(error, ApplicationError::InvalidUpstreamJson(_)));
            let cause = error
                .source()
                .unwrap()
                .downcast_ref::<serde_json::Error>()
                .unwrap();
            if document.starts_with('{') {
                assert!(cause.to_string().contains("duplicate field"));
            }
            assert!(!format!("{error:?}").contains(document));
        }
    }

    #[test]
    fn processed_payload_validation_preserves_json_cause() {
        let error = response_json_to_payload::<Vec<String>>(serde_json::json!({})).unwrap_err();
        assert!(matches!(error, ApplicationError::InvalidProcessedJson(_)));
        assert!(error.source().unwrap().is::<serde_json::Error>());
    }

    #[test]
    fn processed_payload_failure_names_the_field_but_not_its_value() {
        use crate::protocol::models::ItemsResponseWithCount;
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
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn transport_status_conversion_retains_application_fallback_policy() {
        for (status, eligible) in [
            (401, true),
            (403, true),
            (404, true),
            (400, false),
            (503, true),
        ] {
            let error = ApplicationError::from(JsonTransportError::Status(
                http::StatusCode::from_u16(status).unwrap(),
            ));
            assert!(
                matches!(error, ApplicationError::UpstreamStatus(actual) if actual.as_u16() == status)
            );
            assert_eq!(error.allows_detail_fallback(), eligible);
        }
    }

    /// Serve `document` only for the expected path and retained extension header.
    async fn opaque_item_upstream(document: &'static str) -> (MockServer, reqwest::Request) {
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/opaque-item"))
            .and(header("x-extension", "retained"))
            .respond_with(ResponseTemplate::new(200).set_body_string(document))
            .expect(1)
            .mount(&upstream)
            .await;
        let mut request = reqwest::Request::new(
            reqwest::Method::GET,
            format!("{}/opaque-item", upstream.uri()).parse().unwrap(),
        );
        request
            .headers_mut()
            .insert("x-extension", "retained".parse().unwrap());
        (upstream, request)
    }

    #[tokio::test]
    async fn workflow_retains_request_and_payload_error_cause() {
        let (_upstream, request) = opaque_item_upstream("{\"unexpected\": true}").await;
        let error = execute_json_request::<Vec<String>>(&reqwest::Client::new(), request)
            .await
            .unwrap_err();
        assert!(matches!(error, ApplicationError::InvalidUpstreamJson(_)));
        assert!(error.source().unwrap().is::<serde_json::Error>());
    }

    #[tokio::test]
    async fn typed_execution_still_rejects_duplicate_dto_fields() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            #[serde(rename = "Id")]
            _id: String,
        }
        let (_upstream, request) = opaque_item_upstream("{\"Id\":\"one\",\"Id\":\"two\"}").await;
        let error = execute_json_request::<Item>(&reqwest::Client::new(), request)
            .await
            .unwrap_err();
        assert!(matches!(error, ApplicationError::InvalidUpstreamJson(_)));
        assert!(error
            .source()
            .unwrap()
            .downcast_ref::<serde_json::Error>()
            .unwrap()
            .to_string()
            .contains("duplicate field"));
    }
}
