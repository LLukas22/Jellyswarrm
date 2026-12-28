//! Local credentials, users, API keys, authorization sessions, and backend account mappings.

pub(crate) mod federation;
pub(crate) mod mapping_authentication;
mod password_change;
pub(crate) mod quick_connect;
pub(crate) mod service;
pub(crate) mod temporary_login;

pub(crate) use service::UserAuthorizationService;

pub(crate) mod credentials;
pub(crate) mod models;
