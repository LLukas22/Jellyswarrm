//! Media URLs in responses and playlists, as the client should request them.
use anyhow::anyhow;

use super::Translator;
use crate::{
    error::ApplicationError,
    protocol::{
        media::{is_token_alias, set_backend_credential, MediaResource},
        url::{
            is_id_like, matches_case_insensitive, path_media_ids, path_media_source, rewrite_path,
            API_KEY_QUERY_TAGS, MEDIA_ID_QUERY_TAGS,
        },
    },
    servers::Server,
};

/// Where a playlist's media comes from. Its other links always go to the proxy.
#[derive(Clone, Copy)]
pub(crate) enum HlsLink<'a> {
    Proxy,
    Direct { backend_token: Option<&'a str> },
}

/// Whom a playlist is for. Not a caller the proxy does not know.
#[derive(Clone, Copy)]
pub(crate) struct Viewer<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) token: &'a str,
}

impl Translator {
    /// A URL in a backend's JSON. `token` replaces the backend's own.
    pub(super) async fn delivery_url(
        &self,
        value: &str,
        server: &Server,
        token: Option<&str>,
    ) -> Result<Option<String>, sqlx::Error> {
        let Some((mut url, style)) = parse_delivery_url(value) else {
            return Ok(None);
        };
        let base = match style {
            DeliveryUrlStyle::Absolute => base_path(&url, server),
            DeliveryUrlStyle::RootRelative | DeliveryUrlStyle::Relative => "",
        };
        self.virtual_path(&mut url, base, server).await?;
        let mut changed = false;
        let mut pairs = Vec::new();
        for (key, value) in url.query_pairs() {
            let translated = self.virtual_query(&key, &value, server, token).await?;
            changed |= translated.as_deref() != Some(&*value);
            pairs.extend(translated.map(|value| (key.into_owned(), value)));
        }
        if changed {
            url.query_pairs_mut().clear().extend_pairs(pairs);
        }
        Ok(Some(format_delivery_url(url, style)))
    }

    /// A link in the playlist a backend served at `playlist`. External links get
    /// no credentials, and direct media links keep the backend's IDs.
    pub(crate) async fn playlist_url(
        &self,
        value: &str,
        playlist: &url::Url,
        server: &Server,
        viewer: Option<Viewer<'_>>,
        link: HlsLink<'_>,
    ) -> Result<String, ApplicationError> {
        let invalid = ApplicationError::InvalidPlaylist;
        let mut url = playlist
            .join(value)
            .map_err(|error| invalid(error.into()))?;
        if url.origin() != server.url.origin() {
            return Ok(value.to_owned());
        }
        if let HlsLink::Direct { backend_token } = link {
            match MediaResource::classify(&server.url, &url) {
                MediaResource::Segment | MediaResource::ItemStream => {
                    return direct_media_url(url, server, backend_token).map_err(invalid);
                }
                MediaResource::Playlist | MediaResource::Subtitle => {}
                _ => return Err(invalid(anyhow!("unsupported HLS media path"))),
            }
        }
        let base = base_path(&url, server);
        self.virtual_path(&mut url, base, server).await?;
        let mut pairs = Vec::new();
        for (key, value) in url.query_pairs() {
            let value = if is_token_alias(&key) {
                None
            } else if key.eq_ignore_ascii_case("LiveStreamId") {
                match viewer {
                    Some(Viewer { user_id, .. }) => {
                        let (id, viewer) = (value.as_ref().into(), user_id.into());
                        let live = self.playback.register_live_binding(&id, &viewer, server.id);
                        Some(live.await.as_str().to_owned())
                    }
                    None => None,
                }
            } else {
                let token = viewer.map(|viewer| viewer.token);
                self.virtual_query(&key, &value, server, token).await?
            };
            pairs.extend(value.map(|value| (key.into_owned(), value)));
        }
        if let Some(viewer) = viewer {
            let is_key = |(key, _): &(String, _)| matches_case_insensitive(key, API_KEY_QUERY_TAGS);
            if !pairs.iter().any(is_key) {
                pairs.push(("ApiKey".into(), viewer.token.into()));
            }
        }
        url.query_pairs_mut().clear().extend_pairs(pairs);

        let path = &url.path()[base.len()..];
        let path = match &self.url_prefix {
            Some(prefix) => format!("/{prefix}/{}", path.trim_start_matches('/')),
            None => path.to_owned(),
        };
        // A network-path reference would send the proxy token to another host.
        if path.starts_with("//") {
            return Err(invalid(anyhow!("invalid HLS proxy path")));
        }
        url.set_path(&path);
        Ok(relative_url_from_parts(&url))
    }

    /// Only the IDs a request turns back. Others, and the server's `base` path
    /// in front, are the backend's own.
    async fn virtual_path(
        &self,
        url: &mut url::Url,
        base: &str,
        server: &Server,
    ) -> Result<(), sqlx::Error> {
        let mut request = url.clone();
        request.set_path(&url.path()[base.len()..]);
        let mut virtual_ids = std::collections::HashMap::new();
        let source = path_media_source(&request);
        for id in path_media_ids(&request).into_iter().chain(source) {
            let virtual_id = self.media.virtual_media_id(&id, server).await?;
            virtual_ids.insert(id, virtual_id);
        }
        if !virtual_ids.is_empty() {
            rewrite_path(&mut request, |id| virtual_ids.get(id).map(String::as_str));
            url.set_path(&format!("{base}{}", request.path()));
        }
        Ok(())
    }

    /// `None` drops the field.
    async fn virtual_query(
        &self,
        key: &str,
        value: &str,
        server: &Server,
        token: Option<&str>,
    ) -> Result<Option<String>, sqlx::Error> {
        if matches_case_insensitive(key, API_KEY_QUERY_TAGS) {
            return Ok(token.map(str::to_owned));
        }
        if !matches_case_insensitive(key, MEDIA_ID_QUERY_TAGS)
            || !value.split(',').any(|id| is_id_like(id.trim()))
        {
            return Ok(Some(value.to_owned()));
        }
        let mut ids = Vec::new();
        for id in value.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            ids.push(if is_id_like(id) {
                self.media.virtual_media_id(id, server).await?
            } else {
                id.to_owned()
            });
        }
        Ok(Some(ids.join(",")))
    }
}

/// The base path of `server` if `url` is under it, or else nothing.
fn base_path<'a>(url: &url::Url, server: &'a Server) -> &'a str {
    let base = server.url.path().trim_end_matches('/');
    let rest = url.path().strip_prefix(base);
    let below = rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if below && url.origin() == server.url.origin() {
        base
    } else {
        ""
    }
}

/// Only add credentials to ordinary Jellyfin media URLs. The issuer of a
/// signed URL owns its entire query, including the original escaping.
fn direct_media_url(
    mut url: url::Url,
    server: &Server,
    token: Option<&str>,
) -> anyhow::Result<String> {
    let path = url
        .path()
        .strip_prefix(server.url.path())
        .unwrap_or(url.path());
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.origin() == server.url.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && !path.contains('%'),
        "invalid direct media URL"
    );
    let signed = url.query_pairs().any(|(key, value)| {
        !value.is_empty()
            && matches_case_insensitive(
                &key,
                &["signature", "sig", "x-amz-signature", "x-goog-signature"],
            )
    });
    if let Some(token) = token.filter(|_| !signed) {
        set_backend_credential(&mut url, token);
    }
    Ok(url.into())
}

#[derive(Clone, Copy)]
pub(crate) enum DeliveryUrlStyle {
    Absolute,
    RootRelative,
    Relative,
}

pub(crate) fn parse_delivery_url(value: &str) -> Option<(url::Url, DeliveryUrlStyle)> {
    if let Ok(url) = url::Url::parse(value) {
        return Some((url, DeliveryUrlStyle::Absolute));
    }
    let (path, style) = if value.starts_with('/') {
        (value.to_string(), DeliveryUrlStyle::RootRelative)
    } else {
        (format!("/{value}"), DeliveryUrlStyle::Relative)
    };
    url::Url::parse(&format!("http://localhost{path}"))
        .ok()
        .map(|url| (url, style))
}

fn format_delivery_url(url: url::Url, style: DeliveryUrlStyle) -> String {
    match style {
        DeliveryUrlStyle::Absolute => url.to_string(),
        DeliveryUrlStyle::RootRelative => relative_url_from_parts(&url),
        DeliveryUrlStyle::Relative => relative_url_from_parts(&url)
            .strip_prefix('/')
            .unwrap_or(url.path())
            .to_string(),
    }
}

pub(super) fn relative_url_from_parts(url: &url::Url) -> String {
    let mut value = url.path().to_string();
    if let Some(query) = url.query() {
        value.push('?');
        value.push_str(query);
    }
    if let Some(fragment) = url.fragment() {
        value.push('#');
        value.push_str(fragment);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::caller::AuthorizedTarget;

    #[tokio::test]
    async fn json_urls_get_virtual_ids_and_only_the_callers_key() {
        let data = crate::test_support::MediaFixture::in_memory().await;
        let server = data
            .add_server("Backend", "http://backend.example", 1)
            .await;
        let original = "11111111111111111111111111111111";
        let id = data.add_item(original, &server).await;
        let source = format!(
            "/Videos/{original}/stream?MediaSourceId={original}&ApiKey=backend-secret&Tag=opaque#part"
        );
        for (token, key) in [(Some("proxy-key"), "&ApiKey=proxy-key"), (None, "")] {
            let url = data.translation.delivery_url(&source, &server, token).await;
            let expected = format!("/Videos/{id}/stream?MediaSourceId={id}{key}&Tag=opaque#part");
            assert_eq!(url.unwrap(), Some(expected));
        }
    }

    #[test]
    fn delivery_url_round_trip_preserves_style_query_and_fragment() {
        for value in [
            "https://backend.example/Videos/item?Tag=opaque#part",
            "/Videos/item?Tag=opaque#part",
            "Videos/item?Tag=opaque#part",
        ] {
            let (url, style) = parse_delivery_url(value).unwrap();
            assert_eq!(format_delivery_url(url, style), value);
        }
    }

    #[tokio::test]
    async fn hls_segment_translation_preserves_opaque_identifiers() {
        let data = crate::test_support::MediaFixture::in_memory().await;
        let original = "11111111111111111111111111111111";
        let segment = "hls/22222222222222222222222222222222/33333333333333333333333333333333.ts";
        // A base path of the same name does not hide the item.
        for (name, base) in [
            ("Root", "http://root.example"),
            ("Hls", "http://base.example/hls"),
        ] {
            let server = data.add_server(name, base, 1).await;
            let id = data.add_item(original, &server).await;
            let expected = format!("/Videos/{id}/{segment}");

            let source = format!("{base}/Videos/{original}/{segment}");
            let url = data.translation.delivery_url(&source, &server, None).await;
            assert_eq!(url.unwrap(), Some(format!("{base}{expected}")));

            let playlist = format!("{base}/Videos/{original}/live.m3u8");
            let playlist = url::Url::parse(&playlist).unwrap();
            let url = data
                .translation
                .playlist_url(segment, &playlist, &server, None, HlsLink::Proxy)
                .await;
            assert_eq!(url.unwrap().trim_end_matches('?'), expected);
        }
    }

    #[tokio::test]
    async fn media_links_return_to_the_backend_unchanged() {
        let data = crate::test_support::MediaFixture::in_memory().await;
        let translation = &data.translation;
        let original = "11111111111111111111111111111111";
        let opaque = "22222222222222222222222222222222";
        let named = format!("http://base.example/Videos/{opaque}");
        for (name, base) in [("Root", "http://root.example"), ("Named", &named)] {
            let server = data.add_server(name, base, 1).await;
            let target = AuthorizedTarget::new(server.clone(), None, None, None).unwrap();
            let id = data.add_item(original, &server).await;
            for path in [
                format!("/Videos/{original}/{original}/Subtitles/0/0/Stream.vtt"),
                format!("/Videos/{original}/hls1/{opaque}/0.ts"),
                format!("/LiveTv/LiveStreamFiles/{opaque}/stream.ts"),
            ] {
                let source = format!("{base}{path}");
                let expected = path.replace(original, &id);
                for start in ["", base] {
                    let json = format!("{start}{path}");
                    let json = translation.delivery_url(&json, &server, None).await;
                    assert_eq!(json.unwrap(), Some(format!("{start}{expected}")));
                }
                let link = translation
                    .playlist_url(&source, &server.url, &server, None, HlsLink::Proxy)
                    .await;
                assert_eq!(link.unwrap().trim_end_matches('?'), expected);

                let url = format!("http://proxy.example{expected}").parse().unwrap();
                let request = reqwest::Request::new(http::Method::GET, url);
                let sent = translation.to_backend(&target, &request).await.unwrap();
                assert_eq!(sent.url().as_str(), source);
            }
        }
    }
}
