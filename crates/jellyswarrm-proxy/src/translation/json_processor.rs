//! One synchronous walk over the fields of a JSON document. Translation walks
//! twice: first to collect the IDs a document names, then to replace them with
//! what a single batched lookup found.
use serde_json::Value;

use crate::protocol::routes::matches_case_insensitive;

#[derive(Debug, Clone, Copy)]
enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

/// Where a value sits. Fields link to the one enclosing them, so a walk over a
/// large listing builds no paths.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Field<'a> {
    step: Step<'a>,
    parent: Option<&'a Field<'a>>,
    /// Whether the nearest object that states its type is a playlist.
    pub(crate) in_playlist: bool,
}

impl<'a> Field<'a> {
    /// `None` for the items of an array.
    pub(crate) fn key(&self) -> Option<&'a str> {
        match self.step {
            Step::Key(key) => Some(key),
            Step::Index(_) => None,
        }
    }

    pub(crate) fn is_named(&self, names: &[&str]) -> bool {
        self.key()
            .is_some_and(|key| matches_case_insensitive(key, names))
    }

    pub(crate) fn is_top_level(&self) -> bool {
        self.parent.is_none()
    }

    /// Names of the enclosing fields, nearest first.
    pub(crate) fn enclosing(&self) -> impl Iterator<Item = &'a str> {
        std::iter::successors(self.parent, |field| field.parent).filter_map(Field::key)
    }

    /// Whether this is an item of an array named in `names`.
    pub(crate) fn is_item_of(&self, names: &[&str]) -> bool {
        self.key().is_none() && self.is_directly_in(names)
    }

    /// Whether the nearest enclosing field is named in `names`.
    pub(crate) fn is_directly_in(&self, names: &[&str]) -> bool {
        self.enclosing()
            .next()
            .is_some_and(|parent| matches_case_insensitive(parent, names))
    }
}

/// The path for error messages, such as `Items[0].Id`.
impl std::fmt::Display for Field<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(parent) = self.parent {
            write!(f, "{parent}")?;
        }
        match (self.step, self.parent) {
            (Step::Index(index), _) => write!(f, "[{index}]"),
            (Step::Key(key), None) => f.write_str(key),
            (Step::Key(key), Some(_)) => write!(f, ".{key}"),
        }
    }
}

/// Visit every object field, after the values inside it, and every scalar array
/// item. A returned key renames the field. All failures are collected.
pub(crate) fn walk(
    document: &mut Value,
    mut visit: impl FnMut(&Field<'_>, &mut Value) -> anyhow::Result<Option<String>>,
) -> Result<(), ProcessingErrors> {
    let mut causes = Vec::new();
    walk_value(document, None, false, &mut visit, &mut causes);
    ProcessingErrors::check(causes)
}

fn walk_value(
    value: &mut Value,
    parent: Option<&Field<'_>>,
    in_playlist: bool,
    visit: &mut impl FnMut(&Field<'_>, &mut Value) -> anyhow::Result<Option<String>>,
    causes: &mut Vec<anyhow::Error>,
) {
    match value {
        Value::Object(fields) => {
            let in_playlist = states_playlist(fields).unwrap_or(in_playlist);
            // Renaming is rare (maps keyed by media ID), so the map is changed
            // in place rather than rebuilt for every object.
            let mut renames = Vec::new();
            for (key, value) in fields.iter_mut() {
                let field = Field {
                    step: Step::Key(key),
                    parent,
                    in_playlist,
                };
                walk_value(value, Some(&field), in_playlist, visit, causes);
                match visit(&field, value) {
                    Ok(Some(renamed)) => renames.push((key.clone(), renamed)),
                    Ok(None) => {}
                    Err(error) => causes.push(error),
                }
            }
            for (key, renamed) in renames {
                if let Some(value) = fields.remove(&key) {
                    fields.insert(renamed, value);
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                let field = Field {
                    step: Step::Index(index),
                    parent,
                    in_playlist,
                };
                if item.is_object() || item.is_array() {
                    walk_value(item, Some(&field), in_playlist, visit, causes);
                } else if let Err(error) = visit(&field, item) {
                    causes.push(error);
                }
            }
        }
        _ => {}
    }
}

/// `None` if the object does not state what it is.
fn states_playlist(fields: &serde_json::Map<String, Value>) -> Option<bool> {
    let mut stated = None;
    for (key, value) in fields {
        if key.eq_ignore_ascii_case("Type") {
            return Some(
                value
                    .as_str()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("Playlist")),
            );
        }
        if key.eq_ignore_ascii_case("CollectionType") {
            stated = Some(false);
        }
    }
    stated
}

/// Retain every field failure. The standard error chain exposes the first
/// cause; callers needing all failures can inspect `causes` without parsing text.
#[derive(Debug)]
pub(crate) struct ProcessingErrors {
    pub(crate) causes: Vec<anyhow::Error>,
}

impl std::fmt::Display for ProcessingErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Encountered {} error(s) during processing:",
            self.causes.len()
        )?;
        for cause in &self.causes {
            write!(f, "\n- {cause}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProcessingErrors {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.causes.first().map(|cause| cause.as_ref() as _)
    }
}

/// Inspect all aggregated field failures, including nested aggregates and
/// context wrappers. `Error::source` alone only visits the first sibling.
impl ProcessingErrors {
    pub(super) fn check(causes: Vec<anyhow::Error>) -> Result<(), Self> {
        if causes.is_empty() {
            Ok(())
        } else {
            Err(Self { causes })
        }
    }

    pub(crate) fn contains_cause<E: std::error::Error + 'static>(
        error: &(dyn std::error::Error + 'static),
    ) -> bool {
        Self::any_cause::<E>(error, &|_| true)
    }

    /// Whether any cause of type `E` satisfies `matches`.
    pub(crate) fn any_cause<E: std::error::Error + 'static>(
        error: &(dyn std::error::Error + 'static),
        matches: &dyn Fn(&E) -> bool,
    ) -> bool {
        if error.downcast_ref::<E>().is_some_and(matches) {
            return true;
        }
        if let Some(errors) = error.downcast_ref::<ProcessingErrors>() {
            return errors
                .causes
                .iter()
                .any(|cause| Self::any_cause(cause.as_ref(), matches));
        }
        error
            .source()
            .is_some_and(|source| Self::any_cause(source, matches))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn visited(mut document: Value) -> Vec<String> {
        let mut seen = Vec::new();
        walk(&mut document, |field, _| {
            seen.push(field.to_string());
            Ok(None)
        })
        .unwrap();
        seen
    }

    #[test]
    fn fields_follow_their_contents_and_nested_arrays_are_walked() {
        assert_eq!(
            visited(json!({"Items": [{"Id": "a", "Children": [["nested"]]}, ["scalar"]]})),
            [
                "Items[0].Children[0][0]",
                "Items[0].Children",
                "Items[0].Id",
                "Items[1][0]",
                "Items",
            ]
        );
        assert_eq!(
            visited(json!([[{"Id": "a"}], ["b", ["c"]]])),
            ["[0][0].Id", "[1][0]", "[1][1][0]"]
        );
        assert!(visited(json!("root scalar")).is_empty());
    }

    #[test]
    fn fields_know_their_position_and_the_playlist_they_describe() {
        let mut document = json!({
            "Type": "Playlist", "CanDelete": true, "Ids": ["a"],
            "Item": {"Type": "Movie", "CanDelete": true},
            "Plain": {"CanDelete": true},
        });
        let mut playlists = Vec::new();
        walk(&mut document, |field, _| {
            if field.is_named(&["candelete"]) {
                playlists.push((field.to_string(), field.in_playlist));
            }
            if field.is_item_of(&["ids"]) {
                assert!(!field.is_top_level() && field.key().is_none());
                assert_eq!(field.enclosing().collect::<Vec<_>>(), ["Ids"]);
            }
            Ok(None)
        })
        .unwrap();
        playlists.sort();
        assert_eq!(
            playlists,
            [
                ("CanDelete".to_owned(), true),
                ("Item.CanDelete".to_owned(), false),
                ("Plain.CanDelete".to_owned(), true),
            ]
        );
    }

    #[test]
    fn renames_keep_values_and_every_failure_is_reported() {
        let mut document = json!({"Trickplay": {"a": {"Width": 320}}});
        walk(&mut document, |field, _| {
            Ok(field.is_directly_in(&["Trickplay"]).then(|| "b".to_owned()))
        })
        .unwrap();
        assert_eq!(document, json!({"Trickplay": {"b": {"Width": 320}}}));

        let errors = walk(&mut json!([1, 2]), |_, _| {
            Err(std::io::Error::other("original cause").into())
        })
        .unwrap_err();
        assert_eq!(errors.causes.len(), 2);
        assert!(errors
            .causes
            .iter()
            .all(|cause| cause.is::<std::io::Error>()));
    }
}
