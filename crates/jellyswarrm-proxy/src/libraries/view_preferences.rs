//! A viewer's order and visibility for the combined list of virtual libraries.
use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Map, Value};

use super::service::normalize_library_id;
use crate::protocol::models::User;

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ViewPreferences {
    pub(crate) ordered_views: Option<Vec<String>>,
    pub(crate) my_media_excludes: Option<Vec<String>>,
}

fn preference_key(key: &str) -> Option<&'static str> {
    ["OrderedViews", "MyMediaExcludes"]
        .into_iter()
        .find(|field| field.eq_ignore_ascii_case(key))
}

impl ViewPreferences {
    pub(crate) fn take_update(
        configuration: &mut Map<String, Value>,
    ) -> Result<Self, serde_json::Error> {
        let mut preferences = Map::new();
        configuration.retain(|key, value| {
            if let Some(field) = preference_key(key) {
                preferences.insert(field.into(), value.take());
                false
            } else {
                true
            }
        });
        serde_json::from_value(Value::Object(preferences))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ordered_views.is_none() && self.my_media_excludes.is_none()
    }

    /// A configuration update replaces the upstream configuration. Keep the
    /// backend's own IDs for the fields handled locally by the proxy.
    pub(crate) fn preserve_upstream(configuration: &mut Map<String, Value>, mut upstream: Value) {
        let Value::Object(profile) = &mut upstream else {
            return;
        };
        let preferences = profile
            .iter_mut()
            .find(|(key, _)| key.eq_ignore_ascii_case("Configuration"))
            .and_then(|(_, value)| value.as_object_mut());
        if let Some(preferences) = preferences {
            for (key, value) in preferences {
                if let Some(field) = preference_key(key) {
                    configuration.insert(field.into(), value.take());
                }
            }
        }
    }

    pub(crate) fn apply_to_profile(&self, user: &mut User) {
        let key = user
            .extra
            .keys()
            .find(|key| key.eq_ignore_ascii_case("Configuration"))
            .cloned()
            .unwrap_or_else(|| "Configuration".to_owned());
        let config = user
            .extra
            .entry(key)
            .or_insert_with(|| serde_json::json!({}));
        let Some(config) = config.as_object_mut() else {
            return;
        };
        for (field, ids) in [
            ("OrderedViews", &self.ordered_views),
            ("MyMediaExcludes", &self.my_media_excludes),
        ] {
            if let Some(ids) = ids {
                config.retain(|key, _| !key.eq_ignore_ascii_case(field));
                config.insert(field.to_owned(), serde_json::json!(ids));
            }
        }
    }

    /// Work on the client-facing IDs, after merging and the default sort.
    /// Personalization never changes the underlying library inventory.
    pub(crate) fn apply(&self, items: &mut Vec<Value>, include_hidden: bool) {
        let item_id = |item: &Value| item["Id"].as_str().map(normalize_library_id);
        if let Some(ids) = self.my_media_excludes.as_ref().filter(|_| !include_hidden) {
            let hidden: HashSet<_> = ids.iter().map(|id| normalize_library_id(id)).collect();
            items.retain(|item| item_id(item).is_none_or(|id| !hidden.contains(&id)));
        }
        if let Some(ids) = &self.ordered_views {
            let mut ranks = HashMap::with_capacity(ids.len());
            for (position, id) in ids.iter().enumerate() {
                ranks.entry(normalize_library_id(id)).or_insert(position);
            }
            items.sort_by_cached_key(|item| {
                item_id(item)
                    .and_then(|id| ranks.get(&id).copied())
                    .unwrap_or(usize::MAX)
            });
        }
    }
}
