//! The Jellyfin KodiSyncQueue plugin, used by Jellyfin for Kodi to sync only
//! what changed.
//!
//! The real plugin runs on the backends, and the catch-all already routes
//! `/Jellyfin.Plugin.KodiSyncQueue/{userId}/GetItems`. This plugin adds the ID
//! rules: the user ID in the path, and the bare item IDs in the
//! `ItemsAdded`/`ItemsUpdated`/`ItemsRemoved` arrays of the response.
//!
//! Not loaded, the request is forwarded untranslated, so incremental sync stops
//! working.
use jellyswarrm_plugin_sdk::{export_plugin, Conventions, Manifest, Plugin};

struct KodiSyncQueue;

impl Plugin for KodiSyncQueue {
    fn describe() -> Manifest {
        Manifest::new("kodi-sync-queue", "KodiSyncQueue").conventions(Conventions {
            user_id_path_tags: vec!["Jellyfin.Plugin.KodiSyncQueue".into()],
            // The plugin returns bare item IDs, not BaseItemDto objects.
            media_id_array_fields: vec![
                "ItemsAdded".into(),
                "ItemsUpdated".into(),
                "ItemsRemoved".into(),
            ],
            ..Conventions::default()
        })
    }
}

export_plugin!(KodiSyncQueue);

/// Adapters have no handler; `main` only makes this a component binary.
fn main() {}
