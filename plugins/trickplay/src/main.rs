//! Trickplay (scrubbing previews) for Jellyfin 10.9+.
//!
//! Items carry a `Trickplay` object keyed by media source ID, and clients fetch
//! tiles from `/Videos/{id}/Trickplay/{width}/…`. This plugin has Jellyswarrm
//! rewrite those keys to virtual IDs and forward tile requests to the owning
//! backend as opaque resources.
//!
//! Not loaded, the keys stay backend IDs and tile requests take the generic
//! `/Videos/{id}/{*path}` video resource route, so previews stop working.
use jellyswarrm_plugin_sdk::{
    export_plugin, Behavior, Conventions, Manifest, Method, Plugin, ProxiedRoute,
};

struct Trickplay;

impl Plugin for Trickplay {
    fn describe() -> Manifest {
        Manifest::new("trickplay", "Trickplay")
            .conventions(Conventions {
                media_id_map_key_fields: vec!["Trickplay".into()],
                ..Conventions::default()
            })
            .proxied_route(ProxiedRoute {
                method: Method::Get,
                nest: Some("/Videos".into()),
                path: "/{stream_id}/Trickplay/{*path}".into(),
                behavior: Behavior::Forward,
                public: false,
            })
    }
}

export_plugin!(Trickplay);

/// Adapters have no handler; `main` only makes this a component binary.
fn main() {}
