//! A plugin's manifest, as Jellyswarrm uses it: owned, validated, and free of
//! generated binding types.
use jellyswarrm_plugin_api::{Behavior, Method};

use crate::bindings::jellyswarrm::plugin::types as wit;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub conventions: Conventions,
    pub proxied_routes: Vec<Route>,
    /// Path prefixes the plugin's HTTP handler serves.
    pub handles: Vec<String>,
    /// HTML for the web client's `index.html`.
    pub web_injections: Vec<WebInjection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebLocation {
    Head,
    Body,
}

/// HTML added before `</head>` or `</body>` of the web client's `index.html`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebInjection {
    pub location: WebLocation,
    pub html: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conventions {
    pub media_id_path_tags: Vec<String>,
    pub user_id_path_tags: Vec<String>,
    pub media_id_array_fields: Vec<String>,
    pub media_id_map_key_fields: Vec<String>,
}

/// A route Jellyswarrm serves with an existing [`Behavior`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub method: Method,
    pub nest: Option<String>,
    pub path: String,
    pub behavior: Behavior,
    /// Forwarded without a Jellyswarrm token.
    pub public: bool,
}

impl From<wit::Manifest> for Manifest {
    fn from(manifest: wit::Manifest) -> Self {
        let conventions = manifest.conventions;
        Self {
            id: manifest.id,
            name: manifest.name,
            conventions: Conventions {
                media_id_path_tags: conventions.media_id_path_tags,
                user_id_path_tags: conventions.user_id_path_tags,
                media_id_array_fields: conventions.media_id_array_fields,
                media_id_map_key_fields: conventions.media_id_map_key_fields,
            },
            proxied_routes: manifest
                .proxied_routes
                .into_iter()
                .map(|route| Route {
                    method: match route.method {
                        wit::Method::Get => Method::Get,
                        wit::Method::Post => Method::Post,
                        wit::Method::Put => Method::Put,
                        wit::Method::Delete => Method::Delete,
                    },
                    nest: route.nest,
                    path: route.path,
                    behavior: match route.behavior {
                        wit::Behavior::Forward => Behavior::Forward,
                        wit::Behavior::ItemList => Behavior::ItemList,
                    },
                    public: route.public,
                })
                .collect(),
            handles: manifest.handles,
            web_injections: manifest
                .web_injections
                .into_iter()
                .map(|injection| WebInjection {
                    location: match injection.location {
                        wit::WebLocation::Head => WebLocation::Head,
                        wit::WebLocation::Body => WebLocation::Body,
                    },
                    html: injection.html,
                })
                .collect(),
        }
    }
}

impl Manifest {
    /// Shape checks that need nothing but the manifest. Clashes with the
    /// proxy's own routes or other plugins are checked by the proxy.
    pub fn validate(&self) -> Result<(), String> {
        if self.id.is_empty()
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "id {:?} must be lowercase letters, digits and -",
                self.id
            ));
        }
        for prefix in &self.handles {
            if !is_plain_prefix(prefix) {
                return Err(format!(
                    "handled prefix {prefix:?} must look like \"/Name\" or \"/Name/Sub\""
                ));
            }
        }
        for route in &self.proxied_routes {
            let nest_ok = route
                .nest
                .as_deref()
                .is_none_or(|nest| nest.len() > 1 && nest.starts_with('/') && !nest.ends_with('/'));
            let path_ok =
                route.path.starts_with('/') && !(route.nest.is_some() && route.path == "/");
            if !nest_ok || !path_ok {
                return Err(format!("proxied route {route:?} has an invalid path"));
            }
            if route.public && route.behavior != Behavior::Forward {
                return Err(format!(
                    "proxied route {route:?} can only be public with the forward behavior"
                ));
            }
        }
        Ok(())
    }
}

/// `/A` or `/A/B`: no wildcards, parameters, empty segments or trailing slash.
fn is_plain_prefix(prefix: &str) -> bool {
    prefix.len() > 1
        && prefix.starts_with('/')
        && !prefix.ends_with('/')
        && prefix[1..].split('/').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(id: &str, handles: &[&str]) -> Manifest {
        Manifest {
            id: id.into(),
            name: "Test".into(),
            conventions: Conventions::default(),
            proxied_routes: vec![],
            handles: handles.iter().map(|&prefix| prefix.into()).collect(),
            web_injections: vec![],
        }
    }

    #[test]
    fn ids_and_prefixes_are_validated() {
        assert!(manifest("moonfin", &["/Moonfin"]).validate().is_ok());
        assert!(manifest("a-1", &["/A/B"]).validate().is_ok());
        for id in ["", "Moonfin", "moon fin", "moon_fin"] {
            assert!(manifest(id, &[]).validate().is_err(), "{id:?}");
        }
        for prefix in ["", "/", "Moonfin", "/Moonfin/", "/{id}", "/a//b", "/*"] {
            assert!(manifest("x", &[prefix]).validate().is_err(), "{prefix:?}");
        }
    }
}
