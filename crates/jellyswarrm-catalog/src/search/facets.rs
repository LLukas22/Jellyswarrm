//! Genre IDs are client IDs after translation, so a genre has the same one on all
//! servers, however they spell it.
use super::{MediaItem, Title};
use jellyswarrm_media::{normalize_media_id, NamedEntry};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};

#[derive(PartialEq, Eq)]
pub(super) struct Facets {
    genres: Option<Box<[(String, String)]>>,
    languages: Option<Box<[(bool, String)]>>,
}

impl Facets {
    pub(super) fn new(item: &MediaItem, merged: bool) -> Option<Box<Self>> {
        // A merged title lists the genres of all copies, but the representative
        // copy cannot describe every version's streams.
        let versions = merged || item.media_source_count.is_some_and(|count| count > 1);
        let genres = item
            .extra
            .get("GenreItems")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .map(|genre| {
                        Some((
                            genre["Name"].as_str()?.to_owned(),
                            normalize_media_id(genre["Id"].as_str()?),
                        ))
                    })
                    .collect::<Option<Vec<_>>>()
                    .map(Vec::into_boxed_slice)
            });
        let streams = item.media_streams.as_ref().filter(|_| !versions);
        let languages = streams.map(|streams| {
            streams
                .iter()
                .filter_map(|stream| {
                    let audio = match stream.stream_type.as_deref()? {
                        "Audio" => true,
                        "Subtitle" => false,
                        _ => return None,
                    };
                    let code = stream.language.as_deref()?.trim();
                    (!code.is_empty()).then(|| (audio, code.to_owned()))
                })
                .collect()
        });
        if genres.is_none() && languages.is_none() {
            return None;
        }
        Some(Box::new(Self { genres, languages }))
    }

    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .genres
                .iter()
                .flatten()
                .map(|(name, id)| {
                    std::mem::size_of::<(String, String)>() + name.capacity() + id.capacity()
                })
                .sum::<usize>()
            + self
                .languages
                .iter()
                .flatten()
                .map(|(_, code)| std::mem::size_of::<(bool, String)>() + code.capacity())
                .sum::<usize>()
    }

    pub(super) fn matches(
        &self,
        genres: &[String],
        audio: &[String],
        subtitles: &[String],
    ) -> Option<bool> {
        if !genres.is_empty()
            && !self
                .genres
                .as_ref()?
                .iter()
                .any(|(_, id)| genres.contains(id))
        {
            return Some(false);
        }
        for (is_audio, wanted) in [(true, audio), (false, subtitles)] {
            if !wanted.is_empty()
                && !self.languages.as_ref()?.iter().any(|(a, code)| {
                    *a == is_audio && wanted.iter().any(|v| v.eq_ignore_ascii_case(code))
                })
            {
                return Some(false);
            }
        }
        Some(true)
    }
}

pub(super) fn options<'a>(items: impl Iterator<Item = &'a Title>) -> Option<Value> {
    let (mut genres, mut tags, mut audio, mut subtitles) = (
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    for title in items {
        let facets = title.facets.as_ref()?;
        let names = facets.genres.as_ref()?;
        if title
            .genres
            .iter()
            .any(|g| !names.iter().any(|(name, _)| NamedEntry::same_name(name, g)))
        {
            return None;
        }
        genres.extend(names.iter());
        tags.extend(title.tags.iter().map(String::as_str));
        for (is_audio, code) in facets.languages.as_ref()?.iter() {
            if *is_audio {
                audio.insert(code.as_str());
            } else {
                subtitles.insert(code.as_str());
            }
        }
    }
    let mut listed = HashSet::new();
    genres.retain(|(_, id)| listed.insert(id));
    let languages = |codes: BTreeSet<&str>| {
        codes
            .into_iter()
            .map(|code| json!({"Name":code,"Value":code}))
            .collect::<Vec<_>>()
    };
    Some(json!({
        "Genres":genres.into_iter().map(|(name,id)| json!({"Name":name,"Id":id})).collect::<Vec<_>>(),
        "Tags":tags,"AudioLanguages":languages(audio),"SubtitleLanguages":languages(subtitles)
    }))
}
