//! Normalized caller credentials and device identity.
use std::{fmt, sync::LazyLock};

use regex::Regex;

use crate::protocol::authorization::Authorization;

/// Resolve device identity consistently for HTTP and WebSocket requests.
pub(crate) fn request_device(
    headers: &http::HeaderMap,
    url: &url::Url,
    auth: Option<&JellyfinAuthorization>,
) -> Option<Device> {
    let mut device = auth.and_then(|a| a.device(headers));
    let explicit_device = matches!(
        auth,
        Some(
            JellyfinAuthorization::Authorization(_) | JellyfinAuthorization::XEmbyAuthorization(_)
        )
    ) && device.as_ref().is_some_and(|d| !d.device_id.is_empty());
    // /Sessions?DeviceId is a target filter, not the caller's device identity.
    if !explicit_device
        && !url
            .path()
            .trim_end_matches('/')
            .to_ascii_lowercase()
            .ends_with("/sessions")
    {
        if let Some(device_id) = url
            .query_pairs()
            .find_map(|(k, v)| k.eq_ignore_ascii_case("deviceid").then(|| v.into_owned()))
        {
            device = Some(Device {
                device_id,
                client: "Unknown".into(),
                device: "Unknown".into(),
                version: "Unknown".into(),
            });
        }
    }
    device
}

#[derive(Clone)]
pub(crate) enum JellyfinAuthorization {
    Authorization(Authorization),
    XMediaBrowser(String),
    ApiKey(String),
    XEmbyToken(String),
    XEmbyAuthorization(Authorization),
}

impl fmt::Debug for JellyfinAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JellyfinAuthorization::Authorization(auth) => {
                f.debug_tuple("Authorization").field(auth).finish()
            }
            JellyfinAuthorization::XMediaBrowser(_) => {
                f.debug_tuple("XMediaBrowser").field(&"<redacted>").finish()
            }
            JellyfinAuthorization::ApiKey(_) => {
                f.debug_tuple("ApiKey").field(&"<redacted>").finish()
            }
            JellyfinAuthorization::XEmbyToken(_) => {
                f.debug_tuple("XEmbyToken").field(&"<redacted>").finish()
            }
            JellyfinAuthorization::XEmbyAuthorization(auth) => {
                f.debug_tuple("XEmbyAuthorization").field(auth).finish()
            }
        }
    }
}

impl JellyfinAuthorization {
    pub(crate) fn token_ref(&self) -> Option<&str> {
        match self {
            JellyfinAuthorization::Authorization(auth)
            | JellyfinAuthorization::XEmbyAuthorization(auth) => auth.token.as_deref(),
            JellyfinAuthorization::XMediaBrowser(token)
            | JellyfinAuthorization::ApiKey(token)
            | JellyfinAuthorization::XEmbyToken(token) => Some(token),
        }
    }

    pub(crate) fn token(&self) -> Option<String> {
        self.token_ref().map(str::to_string)
    }

    fn device(&self, headers: &http::HeaderMap) -> Option<Device> {
        match self {
            JellyfinAuthorization::Authorization(auth)
            | JellyfinAuthorization::XEmbyAuthorization(auth) => Some(auth.device()),
            JellyfinAuthorization::XMediaBrowser(_) | JellyfinAuthorization::ApiKey(_) => None,
            JellyfinAuthorization::XEmbyToken(_) => {
                let user_agent = headers.get("user-agent")?.to_str().ok()?;
                Some(Device::from_useragent(user_agent))
            }
        }
    }

    pub(crate) fn token_from_request(request: &reqwest::Request) -> Option<String> {
        Self::from_headers_url(request.headers(), request.url())?.token()
    }

    pub(crate) fn from_headers_url(headers: &http::HeaderMap, url: &url::Url) -> Option<Self> {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value: &http::HeaderValue| value.to_str().ok())
        };
        let mut metadata = None;
        for (name, wrap) in [
            (
                "authorization",
                Self::Authorization as fn(Authorization) -> Self,
            ),
            ("x-emby-authorization", Self::XEmbyAuthorization),
        ] {
            if let Some(auth) = header(name).and_then(|raw| {
                Authorization::parse_request_header(raw, name == "x-emby-authorization").ok()
            }) {
                if auth.token.is_some() {
                    return Some(wrap(auth));
                }
                metadata.get_or_insert((wrap, auth));
            }
        }

        let bare = header("x-mediabrowser-token")
            .filter(|s| !s.is_empty())
            .map(|s| Self::XMediaBrowser(s.into()))
            .or_else(|| {
                header("x-emby-token")
                    .filter(|s| !s.is_empty())
                    .map(|s| Self::XEmbyToken(s.into()))
            })
            .or_else(|| {
                url.query_pairs().find_map(|(k, v)| {
                    (matches!(k.as_ref(), "api_key" | "ApiKey") && !v.is_empty())
                        .then(|| Self::ApiKey(v.into_owned()))
                })
            });
        if let Some((wrap, mut auth)) = metadata {
            auth.token = bare.and_then(|value| value.token());
            return Some(wrap(auth));
        }
        bare
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Device {
    pub(crate) client: String,
    pub(crate) device: String,
    pub(crate) device_id: String,
    pub(crate) version: String,
}

pub(crate) fn normalize_device(value: &str) -> String {
    value.trim().to_lowercase().replace("+", " ")
}

impl Device {
    pub(crate) fn has_known_device_id(device_id: &str) -> bool {
        !device_id.is_empty()
            && device_id != "unknown-device-id"
            && device_id != "unknown device id"
            && device_id != "unknown"
            && device_id != "n/a"
    }

    pub(crate) fn from_useragent(user_agent: &str) -> Self {
        let (client, version, device) = Self::parse_user_agent(user_agent);
        Device {
            client,
            device,
            device_id: "unknown-device-id".to_string(),
            version,
        }
    }

    /// Client, version and device of `Client/Version` or `Client/Version (Details)`.
    fn parse_user_agent(user_agent: &str) -> (String, String, String) {
        static DETAILED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^([^/]+)/([^\s\(]+)\s*\(([^)]+)\)").expect("valid"));
        static PLAIN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^([^/]+)/([^\s]+)").expect("valid"));

        let user_agent = user_agent.trim();
        if let Some((_, [client, version, details])) =
            DETAILED.captures(user_agent).map(|found| found.extract())
        {
            return (
                client.into(),
                version.into(),
                Self::platform(details).into(),
            );
        }
        if let Some((_, [client, version])) =
            PLAIN.captures(user_agent).map(|found| found.extract())
        {
            return (client.into(), version.into(), "Unknown".into());
        }
        (user_agent.into(), "0.0.0".into(), "Unknown".into())
    }

    fn platform(details: &str) -> &str {
        // Android names Linux too.
        [
            ("Windows", "Windows"),
            ("Mac", "macOS"),
            ("Darwin", "macOS"),
            ("Android", "Android"),
            ("Linux", "Linux"),
            ("iPhone", "iOS"),
            ("iPad", "iOS"),
            ("iOS", "iOS"),
        ]
        .into_iter()
        .find_map(|(name, platform)| details.contains(name).then_some(platform))
        .unwrap_or(details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_device_ids_are_not_known_identifiers() {
        for id in [
            "",
            "unknown-device-id",
            "unknown",
            "n/a",
            "Unknown Device id",
            " UNKNOWN+DEVICE+ID ",
        ] {
            assert!(!Device::has_known_device_id(&normalize_device(id)), "{id}");
        }
        assert!(Device::has_known_device_id("kodi-device"));
    }

    #[test]
    fn credential_precedence_is_preserved_without_a_transport_request() {
        let url = url::Url::parse("http://proxy/Items?ApiKey=query-token").unwrap();
        let mut headers = http::HeaderMap::new();
        for (name, value) in [
            ("authorization", r#"MediaBrowser Token="header-token""#),
            (
                "x-emby-authorization",
                r#"MediaBrowser Token="emby-auth-token""#,
            ),
            ("x-mediabrowser-token", "media-token"),
            ("x-emby-token", "emby-token"),
        ] {
            headers.insert(name, value.parse().unwrap());
        }

        for (name, expected) in [
            ("authorization", "header-token"),
            ("x-emby-authorization", "emby-auth-token"),
            ("x-mediabrowser-token", "media-token"),
            ("x-emby-token", "emby-token"),
        ] {
            assert_eq!(
                JellyfinAuthorization::from_headers_url(&headers, &url)
                    .unwrap()
                    .token_ref(),
                Some(expected)
            );
            headers.remove(name);
        }
        assert_eq!(
            JellyfinAuthorization::from_headers_url(&headers, &url)
                .unwrap()
                .token_ref(),
            Some("query-token")
        );
        let unsupported = url::Url::parse("http://proxy/Items?API_KEY=ignored").unwrap();
        assert!(JellyfinAuthorization::from_headers_url(&headers, &unsupported).is_none());
    }

    #[test]
    fn credential_debug_output_redacts_tokens() {
        let token = "private-backend-token";
        for auth in [
            JellyfinAuthorization::XMediaBrowser(token.into()),
            JellyfinAuthorization::ApiKey(token.into()),
            JellyfinAuthorization::XEmbyToken(token.into()),
        ] {
            assert_eq!(auth.token_ref(), Some(token));
            assert!(!format!("{auth:?}").contains(token));
        }
    }

    #[test]
    fn session_device_filter_is_not_caller_identity() {
        let request = reqwest::Request::new(
            reqwest::Method::GET,
            "http://proxy/Sessions?DeviceId=another-device"
                .parse()
                .unwrap(),
        );
        let auth = JellyfinAuthorization::ApiKey("key".into());
        assert!(request_device(request.headers(), request.url(), Some(&auth)).is_none());
        let explicit = JellyfinAuthorization::Authorization(Authorization {
            client: "Test".into(),
            device: "Phone".into(),
            device_id: "caller-device".into(),
            version: "1".into(),
            token: Some("key".into()),
        });
        assert_eq!(
            request_device(request.headers(), request.url(), Some(&explicit))
                .unwrap()
                .device_id,
            "caller-device"
        );
    }
}
