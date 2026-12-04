//! The ID rules translation applies: the core lists plus the conventions of
//! the WebAssembly plugins loaded at startup.
//!
//! Each app has one [`IdRules`], shared by its translation services. It
//! starts with the core lists and takes the loaded plugins' rules once, before
//! the first request. Services built on their own (as in unit tests) get the
//! core lists.
use std::sync::{Arc, OnceLock};

use jellyswarrm_wasm_host::Conventions;

use crate::{
    protocol::routes::{CORE_MEDIA_ID_PATH_TAGS, CORE_USER_ID_PATH_TAGS},
    translation::field_matcher::{
        FieldMatcher, CORE_MEDIA_ID_ARRAY_FIELDS, CORE_MEDIA_ID_MAP_KEY_FIELDS,
    },
};

pub(crate) struct ActiveConventions {
    /// Path segments followed by a media ID, core entries first.
    pub(crate) media_id_path_tags: Vec<String>,
    /// Path segments followed by a user ID, core entries first.
    pub(crate) user_id_path_tags: Vec<String>,
    pub(crate) media_id_array_fields: FieldMatcher,
    pub(crate) media_id_map_key_fields: FieldMatcher,
}

/// One app's ID rules; clones share them.
#[derive(Clone, Default)]
pub(crate) struct IdRules(Arc<OnceLock<ActiveConventions>>);

impl IdRules {
    pub(crate) fn get(&self) -> &ActiveConventions {
        self.0.get_or_init(|| ActiveConventions::merge(&[]))
    }

    /// Add the loaded plugins' rules. Must run before the first request; a
    /// later call is logged and ignored.
    pub(crate) fn install(&self, loaded: &[&Conventions]) {
        if self.0.set(ActiveConventions::merge(loaded)).is_err() {
            tracing::error!("Plugin ID rules were installed after first use and are ignored");
        }
    }
}

impl ActiveConventions {
    fn merge(loaded: &[&Conventions]) -> Self {
        let list = |core: &[&str], field: fn(&Conventions) -> &[String]| {
            union(
                core,
                loaded
                    .iter()
                    .flat_map(|rules| field(rules))
                    .map(String::as_str),
            )
        };
        let matcher = |entries: Vec<String>| {
            FieldMatcher::new(&entries.iter().map(String::as_str).collect::<Vec<_>>())
        };
        Self {
            media_id_path_tags: list(CORE_MEDIA_ID_PATH_TAGS, |c| &c.media_id_path_tags),
            user_id_path_tags: list(CORE_USER_ID_PATH_TAGS, |c| &c.user_id_path_tags),
            media_id_array_fields: matcher(list(CORE_MEDIA_ID_ARRAY_FIELDS, |c| {
                &c.media_id_array_fields
            })),
            media_id_map_key_fields: matcher(list(CORE_MEDIA_ID_MAP_KEY_FIELDS, |c| {
                &c.media_id_map_key_fields
            })),
        }
    }
}

/// `core` in order, then each new entry once; matching is case-insensitive.
fn union<'a>(core: &[&str], extra: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut merged: Vec<String> = core.iter().map(|&entry| entry.to_owned()).collect();
    for entry in extra {
        if !merged.iter().any(|known| known.eq_ignore_ascii_case(entry)) {
            merged.push(entry.to_owned());
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin_rules() -> Conventions {
        Conventions {
            media_id_path_tags: vec!["PluginItems".into(), "items".into()],
            user_id_path_tags: vec!["PluginUsers".into()],
            media_id_array_fields: vec!["PluginIds".into()],
            media_id_map_key_fields: vec!["PluginMap".into()],
        }
    }

    #[test]
    fn plugin_rules_extend_core_lists_without_duplicates() {
        let merged = ActiveConventions::merge(&[&plugin_rules()]);
        assert_eq!(
            merged.media_id_path_tags[..CORE_MEDIA_ID_PATH_TAGS.len()],
            *CORE_MEDIA_ID_PATH_TAGS
        );
        assert_eq!(
            merged.media_id_path_tags[CORE_MEDIA_ID_PATH_TAGS.len()..],
            ["PluginItems"],
            "`items` duplicates the core `Items` tag"
        );
        assert!(merged.user_id_path_tags.contains(&"PluginUsers".to_owned()));
        assert!(merged.media_id_array_fields.contains("pluginids"));
        assert!(merged.media_id_map_key_fields.contains("PluginMap"));
    }

    #[test]
    fn rules_start_as_the_core_lists_and_take_plugins_once() {
        let rules = IdRules::default();
        let shared = rules.clone();
        rules.install(&[&plugin_rules()]);
        assert!(shared.get().media_id_map_key_fields.contains("PluginMap"));

        let used = IdRules::default();
        assert_eq!(used.get().media_id_path_tags, CORE_MEDIA_ID_PATH_TAGS);
        used.install(&[&plugin_rules()]);
        assert!(
            !used.get().media_id_map_key_fields.contains("PluginMap"),
            "rules already in use don't change"
        );
    }
}
