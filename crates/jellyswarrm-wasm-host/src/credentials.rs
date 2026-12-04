//! Jellyswarrm's own credentials never reach a plugin: the host resolves the
//! caller first and passes only the result.
use hyper::{http::request::Parts, Uri};

const CREDENTIAL_HEADERS: [&str; 5] = [
    "authorization",
    "x-emby-authorization",
    "x-emby-token",
    "x-mediabrowser-token",
    "cookie",
];

/// Remove credential headers and `api_key`/`ApiKey` query parameters.
pub(crate) fn strip(parts: &mut Parts) {
    for name in CREDENTIAL_HEADERS {
        parts.headers.remove(name);
    }
    let Some(query) = parts.uri.query() else {
        return;
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            let key = percent_encoding::percent_decode_str(key).decode_utf8_lossy();
            !(key.eq_ignore_ascii_case("api_key") || key.eq_ignore_ascii_case("apikey"))
        })
        .collect();
    if kept.len() == query.split('&').count() {
        return;
    }
    let path_and_query = if kept.is_empty() {
        parts.uri.path().to_owned()
    } else {
        format!("{}?{}", parts.uri.path(), kept.join("&"))
    };
    let mut uri = parts.uri.clone().into_parts();
    uri.path_and_query = path_and_query.parse().ok();
    if let Ok(uri) = Uri::from_parts(uri) {
        parts.uri = uri;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stripped(uri: &str) -> (Uri, Vec<String>) {
        let (mut parts, ()) = hyper::Request::get(uri)
            .header("Authorization", "MediaBrowser Token=\"t\"")
            .header("X-Emby-Token", "t")
            .header("Cookie", "session=1")
            .header("Accept", "application/json")
            .body(())
            .unwrap()
            .into_parts();
        strip(&mut parts);
        let headers = parts.headers.keys().map(|name| name.to_string()).collect();
        (parts.uri, headers)
    }

    #[test]
    fn credential_headers_and_query_keys_are_removed() {
        let (uri, headers) = stripped("http://host/Hello?api_key=a&query=x&ApiKey=b&API%5FKEY=c");
        assert_eq!(uri.to_string(), "http://host/Hello?query=x");
        assert_eq!(headers, ["accept"]);
        let (uri, _) = stripped("/Hello?api_key=a");
        assert_eq!(uri.to_string(), "/Hello");
        let (uri, _) = stripped("/Hello?keep=%20a");
        assert_eq!(uri.to_string(), "/Hello?keep=%20a");
    }
}
