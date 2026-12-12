//! Proxy-owned presence, playback metadata and bounded connection delivery.
//!
#![doc = include_str!("README.md")]
pub(crate) mod connections;
pub(crate) mod models;
mod service;

pub(crate) use service::{ClientSession, ClientSessionService, PageId};

/// Authenticated caller data, independent of its HTTP extractor.
#[derive(Clone)]
pub(crate) struct SessionCaller {
    pub(crate) user: crate::auth::service::LocalUser,
    pub(crate) login_token: Option<String>,
    pub(crate) session_id: String,
}
