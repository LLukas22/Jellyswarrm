//! Client-to-proxy-to-upstream HTTP contracts. Run with `cargo test ... http_tests`.
//!
#![doc = include_str!("README.md")]
// Source-owned transport contracts run once. Opt into scenario_test! only when
// merging changes the fixture's identities or the behavior being asserted.
macro_rules! contract_test {
    ($name:ident, $contract:ident $(, $arg:expr)* $(,)?) => {
        #[tokio::test]
        async fn $name() {
            $contract($($arg),*).await;
        }
    };
}

// Keep genuine configuration-dependent workflows independently runnable.
macro_rules! scenario_test {
    ($name:ident, $contract:ident $(, $arg:expr)* $(,)?) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn normal_servers() {
                $contract(Scenario::NormalServers $(, $arg)*).await;
            }

            #[tokio::test]
            async fn merged_libraries() {
                $contract(Scenario::MergedLibraries $(, $arg)*).await;
            }
        }
    };
}

mod access;
mod bandwidth;
mod bodies;
mod catalog;
mod client_auth;
mod composition;
mod coverage;
mod discovery;
mod editing;
mod headers;
mod hls;
mod kodi;
mod latency;
mod live_tv;
mod management;
mod mutations;
mod named_entries;
mod password_change;
mod pipeline;
mod preferences;
mod resources;
mod sessions;
mod sign_in;
pub(crate) mod support;
mod unauthenticated;
mod workflows;

use crate::{config::MediaStreamingMode, protocol::authorization::Authorization};
use axum::http::StatusCode;
use serde_json::{json, Value};
use std::sync::Arc;
use support::{auth, Fixture, Scenario};

mod playlists;

mod federated;
