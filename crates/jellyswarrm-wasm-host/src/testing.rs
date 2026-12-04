//! Test a plugin as a built component (feature `testing`): the real host and
//! sandbox, on the plugin API's in-memory `TestHost`.
//!
//! ```ignore
//! let harness = Harness::load("hello", TestHost::new().with_user("t", alice), Policy::default()).await;
//! assert_eq!(harness.get("/Hello/me", Some("t")).await, (200, "alice".into()));
//! ```
use std::{convert::Infallible, path::PathBuf, sync::Arc};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use jellyswarrm_plugin_api::testing::TestHost;

use crate::{Plugin, Policy, Runtime};

/// Where `just plugins` puts `<name>.wasm` for the plugins in this repository.
pub fn component(name: &str) -> PathBuf {
    let path = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/target/wasm32-wasip2/release"
    ))
    .join(format!("{name}.wasm"));
    assert!(
        path.exists(),
        "{} is missing: run `just plugins`",
        path.display()
    );
    path
}

/// A loaded plugin and the host it talks to.
pub struct Harness {
    pub host: Arc<TestHost>,
    pub plugin: Plugin,
}

/// A plugin's answer, fully read.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub body: Bytes,
}

impl Reply {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl Harness {
    /// Load the repository plugin `name` (see [`component`]).
    pub async fn load(name: &str, host: TestHost, policy: Policy) -> Self {
        let wasm = std::fs::read(component(name)).unwrap();
        let host = Arc::new(host);
        let plugin = Runtime::new()
            .unwrap()
            .load(name, &wasm, host.clone(), policy)
            .await
            .unwrap_or_else(|error| panic!("loading {name}: {error:#}"));
        Self { host, plugin }
    }

    /// Send `request`; relative URIs get a placeholder authority.
    pub async fn send(&self, request: hyper::Request<Bytes>) -> wasmtime::Result<Reply> {
        let (mut parts, body) = request.into_parts();
        if parts.uri.authority().is_none() {
            parts.uri = format!("http://jellyswarrm.local{}", parts.uri).parse()?;
        }
        let body = Full::new(body).map_err(|never: Infallible| never);
        let response = self
            .plugin
            .handle(hyper::Request::from_parts(parts, body))
            .await?;
        let (parts, body) = response.into_parts();
        let body = body
            .collect()
            .await
            .map_err(|code| wasmtime::format_err!("reading the body failed: {code:?}"))?
            .to_bytes();
        Ok(Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        })
    }

    /// A request signed in with `token` (`Authorization: MediaBrowser
    /// Token="…"`), or anonymous.
    pub fn request(method: &str, uri: &str, token: Option<&str>) -> hyper::http::request::Builder {
        let builder = hyper::Request::builder().method(method).uri(uri);
        match token {
            Some(token) => {
                builder.header("Authorization", format!("MediaBrowser Token=\"{token}\""))
            }
            None => builder,
        }
    }

    /// `GET uri` as `(status, body)`; panics if the plugin fails.
    pub async fn get(&self, uri: &str, token: Option<&str>) -> (u16, String) {
        let reply = self
            .send(Self::request("GET", uri, token).body(Bytes::new()).unwrap())
            .await
            .unwrap();
        (reply.status, reply.text())
    }
}
