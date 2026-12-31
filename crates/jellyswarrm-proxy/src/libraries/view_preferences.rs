//! A viewer's order and visibility for the combined list of virtual libraries.
use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Map, Value};

use super::service::normalize_library_id;
use crate::protocol::models::User;

#[derive(Default, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ViewPreferences {
    #[sqlx(json(nullable))]
    pub(crate) ordered_views: Option<Vec<String>>,
    #[sqlx(json(nullable))]
    pub(crate) my_media_excludes: Option<Vec<String>>,
}

/// Move only the two fields owned by the proxy, accepting any Jellyfin casing.
fn move_fields(from: &mut Map<String, Value>, to: &mut Map<String, Value>) {
    from.retain(|key, value| {
        let Some(field) = ["OrderedViews", "MyMediaExcludes"]
            .into_iter()
            .find(|field| field.eq_ignore_ascii_case(key))
        else {
            return true;
        };
        to.insert(field.into(), value.take());
        false
    });
}

fn configuration_fields(profile: &mut HashMap<String, Value>) -> Option<&mut Map<String, Value>> {
    let key = profile
        .keys()
        .find(|key| key.eq_ignore_ascii_case("Configuration"))
        .cloned()
        .unwrap_or_else(|| "Configuration".into());
    profile
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
}

impl ViewPreferences {
    pub(crate) fn take_update(
        configuration: &mut Map<String, Value>,
    ) -> Result<Self, serde_json::Error> {
        let mut preferences = Map::new();
        move_fields(configuration, &mut preferences);
        serde_json::from_value(Value::Object(preferences))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ordered_views.is_none() && self.my_media_excludes.is_none()
    }

    /// A configuration update replaces the upstream configuration. Keep the
    /// backend's own IDs for the fields handled locally by the proxy, and
    /// return them.
    pub(crate) fn preserve_upstream(
        configuration: &mut Map<String, Value>,
        mut profile: HashMap<String, Value>,
    ) -> Result<Self, serde_json::Error> {
        if let Some(config) = configuration_fields(&mut profile) {
            move_fields(config, configuration);
        }
        Self::deserialize(&*configuration)
    }

    /// Clients send the whole configuration back when any setting changes. Drop
    /// what the viewer has not chosen: fields that were never saved and still
    /// have the value the client was given. That is `upstream`, or `hidden`, the
    /// views left out of Home, if it is known.
    pub(crate) fn drop_defaults(
        &mut self,
        saved: Option<&Self>,
        upstream: &Self,
        hidden: Option<&[String]>,
    ) {
        let saved_order = saved.and_then(|saved| saved.ordered_views.as_ref());
        let shown_order = saved_order.or(upstream.ordered_views.as_ref());
        let same_order = self.ordered_views.as_ref() == shown_order;
        if let Some(excludes) = &self.my_media_excludes {
            let set = |ids: &[String]| -> HashSet<_> {
                ids.iter().map(|id| normalize_library_id(id)).collect()
            };
            let unchanged = hidden.is_some_and(|hidden| set(hidden) == set(excludes));
            // A sign-in, and a profile while a server is down, still have the
            // backend's list. With a new order, or if the profile knew better,
            // the same list is a choice.
            let echoed = same_order
                && (saved_order.is_none() || hidden.is_none())
                && self.my_media_excludes == upstream.my_media_excludes;
            let unsaved = saved.is_none_or(|saved| saved.my_media_excludes.is_none());
            if unsaved && (echoed || unchanged) {
                self.my_media_excludes = None;
            }
        }
        if saved_order.is_none() && same_order {
            self.ordered_views = None;
        }
    }

    pub(crate) fn apply_to_profile(&self, user: &mut User) {
        let Some(config) = configuration_fields(&mut user.extra) else {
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
