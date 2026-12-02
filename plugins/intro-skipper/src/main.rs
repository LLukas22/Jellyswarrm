//! Media segments (intro, outro, recap, …) for Jellyfin 10.10+.
//!
//! Intro Skipper and other segment providers publish their results through
//! Jellyfin's native `/MediaSegments/{itemId}` API, which clients use to show
//! skip buttons. This plugin has Jellyswarrm route that request to the backend
//! owning the item and translate the IDs in the response.
//!
//! Not loaded, `/MediaSegments/{id}` takes the catch-all with the virtual ID
//! untranslated, so the backend finds no segments and no skip button appears.
use jellyswarrm_plugin_sdk::{
    export_plugin, Behavior, Conventions, Manifest, Method, Plugin, ProxiedRoute,
};

struct IntroSkipper;

impl Plugin for IntroSkipper {
    fn describe() -> Manifest {
        Manifest::new("intro-skipper", "Intro Skipper (media segments)")
            .conventions(Conventions {
                media_id_path_tags: vec!["MediaSegments".into()],
                ..Conventions::default()
            })
            .proxied_route(ProxiedRoute {
                method: Method::Get,
                nest: None,
                path: "/MediaSegments/{item_id}".into(),
                behavior: Behavior::ItemList,
                public: false,
            })
    }
}

export_plugin!(IntroSkipper);

/// Adapters have no handler; `main` only makes this a component binary.
fn main() {}
