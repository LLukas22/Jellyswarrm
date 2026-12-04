//! Load a plugin and serve one request:
//! `cargo run --release -p jellyswarrm-wasm-host --example load -- <file.wasm> <path>`.
use std::sync::Arc;

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use jellyswarrm_plugin_api::testing::TestHost;
use jellyswarrm_wasm_host::{Policy, Runtime};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let path = std::path::PathBuf::from(args.next().expect("component path"));
    let wasm = std::fs::read(&path).unwrap();
    let id = path.file_stem().unwrap().to_string_lossy().into_owned();
    let route = args.next().unwrap_or_else(|| "/".into());
    let plugin = Runtime::new()
        .unwrap()
        .load(&id, &wasm, Arc::new(TestHost::new()), Policy::default())
        .await
        .unwrap();
    println!("{:?}", plugin.manifest());
    let request = hyper::Request::get(format!("http://local{route}"))
        .body(Empty::<Bytes>::new().map_err(|never: std::convert::Infallible| never))
        .unwrap();
    let response = plugin.handle(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    println!("{status} {}", String::from_utf8_lossy(&body));
}
