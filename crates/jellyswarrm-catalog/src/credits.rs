//! Who made a movie and who is in it, by name only. Jellyfin sends a picture, a
//! role and an ID with each name, which is several times the rest of the movie.
use jellyswarrm_media::{BaseItemKind, MediaItem};
use serde_json::{json, Value};

/// The field that holds the names. Clients never get it.
pub const CREDITS: &str = "Credits";
/// What Jellyfin has to be asked for, to [shorten](shorten_credits) it.
pub const CREDITS_SOURCES: &str = "People,Studios";

/// The first ones are the best known.
const MAX_ACTORS: usize = 10;
const MAX_OTHERS: usize = 3;

/// Replace the people and studios of an item by [`CREDITS`] if it is a movie.
pub fn shorten_credits(item: &mut MediaItem) {
    let people = item.people.take().unwrap_or_default();
    let studios = item.extra.remove("Studios");
    if let Some(hashes) = &mut item.image_blur_hashes {
        // Jellyfin adds those of the people.
        let portraits = people.iter().filter_map(|p| p.primary_image_tag.as_ref());
        let own = item
            .image_tags
            .as_ref()
            .and_then(|tags| tags.get("Primary"));
        if let Some(hashes) = hashes.get_mut("Primary") {
            for tag in portraits.filter(|tag| Some(*tag) != own) {
                hashes.remove(tag);
            }
        }
    }
    if item.item_type != BaseItemKind::Movie {
        return;
    }
    let named = |kinds: &[&str], limit: usize| -> Vec<&str> {
        let people = people.iter().filter(|person| {
            let kind = person.person_type.as_deref();
            kind.is_some_and(|kind| kinds.contains(&kind))
        });
        let names = people.filter_map(|person| person.name.as_deref());
        names.take(limit).collect()
    };
    let directors = named(&["Director"], MAX_OTHERS);
    let actors = named(&["Actor", "GuestStar"], MAX_ACTORS);
    let studios = studios.as_ref().and_then(Value::as_array);
    let studios = studios.into_iter().flatten();
    let studios = studios.filter_map(|studio| studio["Name"].as_str());
    let studios: Vec<_> = studios.take(MAX_OTHERS).collect();
    if !(directors.is_empty() && actors.is_empty() && studios.is_empty()) {
        let credits = json!({"Directors": directors, "Actors": actors, "Studios": studios});
        item.extra.insert(CREDITS.into(), credits);
    }
}

/// [`CREDITS`] as an index keeps them. A zero byte ends each name.
#[derive(PartialEq, Eq)]
pub(crate) struct Credits {
    pub(crate) directors: Box<str>,
    pub(crate) actors: Box<str>,
    pub(crate) studios: Box<str>,
}

impl Credits {
    pub(crate) fn new(item: &MediaItem) -> Option<Box<Self>> {
        let credits = item.extra.get(CREDITS)?;
        let names = |kind: &str| {
            let names = credits[kind].as_array().into_iter().flatten();
            let names = names.filter_map(Value::as_str);
            names.flat_map(|name| [name, "\0"]).collect()
        };
        Some(Box::new(Self {
            directors: names("Directors"),
            actors: names("Actors"),
            studios: names("Studios"),
        }))
    }

    pub(crate) fn bytes(&self) -> usize {
        size_of::<Self>() + self.directors.len() + self.actors.len() + self.studios.len()
    }
}

pub(crate) fn names(names: &str) -> impl Iterator<Item = &str> {
    names.split_terminator('\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_are_left_of_the_people_in_a_movie() {
        let person = |n: usize, kind: &str| {
            json!({"Name": format!("{kind} {n}"), "Id": format!("{n}"), "Type": kind,
                "Role": "Somebody", "PrimaryImageTag": format!("face {n}")})
        };
        let mut people: Vec<_> = (0..30).map(|n| person(n, "Actor")).collect();
        people.extend([person(30, "Writer"), person(31, "Director")]);
        let item = json!({"Id": "a", "Type": "Movie", "People": people,
            "Studios": [{"Name": "Studio", "Id": "s"}], "ImageTags": {"Primary": "poster"},
            "ImageBlurHashes": {"Primary": {"poster": "x", "face 1": "y"}}});
        let shorten = |item: &Value| {
            let mut item = serde_json::from_value(item.clone()).unwrap();
            shorten_credits(&mut item);
            serde_json::to_value(item).unwrap()
        };
        let movie = shorten(&item);
        assert!(movie.get("People").is_none() && movie.get("Studios").is_none());
        assert_eq!(
            movie["ImageBlurHashes"],
            json!({"Primary": {"poster": "x"}})
        );
        assert_eq!(movie[CREDITS]["Directors"], json!(["Director 31"]));
        assert_eq!(movie[CREDITS]["Studios"], json!(["Studio"]));
        assert_eq!(
            movie[CREDITS]["Actors"].as_array().unwrap().len(),
            MAX_ACTORS
        );

        let mut episode = item;
        episode["Type"] = "Episode".into();
        let episode = shorten(&episode);
        assert!(episode.get("People").is_none() && episode.get(CREDITS).is_none());
    }
}
