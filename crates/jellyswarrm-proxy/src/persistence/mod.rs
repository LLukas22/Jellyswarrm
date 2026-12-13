//! SQLite initialization and compatibility upgrades for persisted legacy data.
pub(crate) mod database;
pub(crate) mod epochs;
mod legacy_server_identity;
mod value_codecs;
pub(crate) static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();
