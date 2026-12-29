//! `/Movies/Recommendations` as Jellyfin works them out.
use std::cmp::Reverse;

use super::{Index, NamedEntry, SearchRequest, Title};
use crate::credits::{names, Credits};

const GENRE_WEIGHT: usize = 10;
const TAG_WEIGHT: usize = 5;
const STUDIO_WEIGHT: usize = 5;
const DIRECTOR_WEIGHT: usize = 50;
const ACTOR_WEIGHT: usize = 15;
/// How many of the last played movies count as recent.
const RECENT: usize = 7;
/// Of how many of these the people count.
const RECENT_CASTS: usize = 6;

/// Why movies are recommended.
pub enum Reason {
    /// They are like this one, which the viewer played recently.
    Played(usize),
    /// They are like this favorite.
    Liked(usize),
    /// This person directed a movie the viewer played recently.
    Director(String),
    /// This person was in one.
    Actor(String),
}

pub struct Recommendation {
    pub reason: Reason,
    /// The best one first.
    pub movies: Vec<usize>,
}

impl Recommendation {
    fn new(reason: Reason, movies: Vec<usize>) -> Option<Self> {
        (!movies.is_empty()).then_some(Self { reason, movies })
    }
}

impl Index<'_> {
    /// Up to `categories` lists of up to `limit` of the movies that `request` finds.
    /// `None` if a watched state is missing.
    pub fn recommendations(
        &self,
        request: &SearchRequest,
        categories: usize,
        limit: usize,
    ) -> Option<Vec<Recommendation>> {
        let (rows, _) = self.window(request, None, request.page)?;
        let states = rows.into_iter().map(|row| Some((row, self.state(row)?)));
        let mut movies = states.collect::<Option<Vec<_>>>()?;
        movies.sort_by_cached_key(|(row, _)| Reverse(self.played_at(*row)));
        let played = movies.iter().filter(|(_, state)| state.played);
        let recent: Vec<_> = played.map(|(row, _)| *row).take(RECENT).collect();
        let liked = movies.iter().filter(|(_, state)| state.favorite);
        let liked = liked.map(|(row, _)| *row);
        let liked = liked.filter(|row| !recent.contains(row));

        let similar = |source: usize| -> Vec<usize> {
            let known = self.rows.title(source);
            let others = movies.iter();
            let others = others.filter(|(row, state)| !state.played && *row != source);
            let mut scored: Vec<_> = others
                .filter_map(|(row, _)| {
                    let title = self.rows.title(*row);
                    let score = in_common(known, title);
                    let years = known.year.zip(title.year);
                    let apart = years.map_or(u32::MAX, |(year, other)| year.abs_diff(other));
                    (score > 0).then_some((Reverse(score), apart, *row))
                })
                .collect();
            scored.sort_unstable();
            let rows = scored.into_iter().map(|(.., row)| row);
            rows.take(limit).collect()
        };
        // Movies with somebody who made or is in a recent one.
        let with = |names_of: fn(&Credits) -> &str, reason: fn(String) -> Reason| {
            let credited = move |row: usize| {
                let credits = self.rows.title(row).credits.as_deref();
                credits.into_iter().flat_map(move |c| names(names_of(c)))
            };
            let mut people = Vec::new();
            for name in recent
                .iter()
                .take(RECENT_CASTS)
                .flat_map(|row| credited(*row))
            {
                if !people.contains(&name) {
                    people.push(name);
                }
            }
            let movies = &movies;
            people.into_iter().filter_map(move |name| {
                let others = movies.iter().filter(|(_, state)| !state.played);
                let others = others.map(|(row, _)| *row);
                let mut others: Vec<_> = others
                    .filter(|row| credited(*row).any(|other| other.eq_ignore_ascii_case(name)))
                    .collect();
                others.sort_by_key(|row| Reverse(self.rows.title(*row).year));
                others.truncate(limit);
                Recommendation::new(reason(name.to_owned()), others)
            })
        };
        let mut directors = with(|credits| &credits.directors, Reason::Director);
        let mut actors = with(|credits| &credits.actors, Reason::Actor);
        let mut played = recent
            .iter()
            .filter_map(|row| Recommendation::new(Reason::Played(*row), similar(*row)));
        let mut liked =
            liked.filter_map(|row| Recommendation::new(Reason::Liked(row), similar(row)));
        let mut found = Vec::new();
        while found.len() < categories {
            let before = found.len();
            found.extend(played.by_ref().take(2));
            found.extend(liked.by_ref().take(2));
            found.extend(directors.next());
            found.extend(actors.next());
            if found.len() == before {
                break;
            }
        }
        found.truncate(categories);
        found.sort_by_key(|found| match found.reason {
            Reason::Played(_) => 0,
            Reason::Liked(_) => 1,
            Reason::Director(_) => 2,
            Reason::Actor(_) => 3,
        });
        Some(found)
    }
}

/// How much two movies have in common.
fn in_common(one: &Title, other: &Title) -> usize {
    let genres = one.genres.iter();
    let genres = genres.filter(|genre| {
        let mut others = other.genres.iter();
        others.any(|other| NamedEntry::same_name(genre, other))
    });
    let tags = one.tags.iter();
    let tags = tags.filter(|tag| {
        let mut others = other.tags.iter();
        others.any(|other| tag.eq_ignore_ascii_case(other))
    });
    let mut score = genres.count() * GENRE_WEIGHT + tags.count() * TAG_WEIGHT;
    if let (Some(one), Some(other)) = (&one.credits, &other.credits) {
        let shared = |one: &str, other: &str| {
            let one = names(one);
            let shared = one.filter(|name| names(other).any(|o| o.eq_ignore_ascii_case(name)));
            shared.count()
        };
        score += shared(&one.directors, &other.directors) * DIRECTOR_WEIGHT
            + shared(&one.actors, &other.actors) * ACTOR_WEIGHT
            + shared(&one.studios, &other.studios) * STUDIO_WEIGHT;
    }
    score
}
