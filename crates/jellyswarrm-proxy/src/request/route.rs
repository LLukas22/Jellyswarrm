//! What a request's method and path mean to the proxy.
//!
//! `router.rs` lists the endpoints the proxy implements. Every other path is
//! forwarded, and [`Route::of`] is the only place with rules for single paths:
//! which of them are playback reports, may be answered from the index, may be
//! called without a token, or change the viewer's cached listings.
use std::sync::LazyLock;

use http::Method;
use jellyswarrm_catalog::Projection;
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::playback::PlaybackSessionAction;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    /// Decoded, without the URL prefix.
    segments: Vec<String>,
    pub(crate) kind: RouteKind,
    /// What the index may know without asking a backend.
    pub(crate) index: Option<IndexRead>,
    /// The backend's page can be reused for the same viewer.
    pub(crate) reusable: bool,
    pub(crate) writes: WriteEffect,
    /// The answer without any items, if it lists what is in all libraries of a
    /// server.
    pub(crate) without_items: Option<Value>,
}

/// How forwarding treats a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RouteKind {
    /// `POST /Sessions/Playing[/Progress|/Stopped]`
    PlaybackReport(PlaybackSessionAction),
    /// The rest of `/Sessions` belongs to the proxy and never reaches a backend.
    /// The route table misses percent-encoded and mixed-case spellings of it.
    LocalSession,
    /// `DELETE /Videos/ActiveEncodings`
    StopTranscode,
    /// Marks `item` as played or a favorite, rates it, or takes that back. It
    /// follows the `tag` segment.
    ItemState {
        tag: &'static str,
        item: String,
    },
    /// Reads who a playlist is shared with.
    PlaylistPermissions,
    /// Reads the folders above an item, up to its library.
    Ancestors,
    Other,
}

/// A read the index may answer although it has no listing route of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexRead {
    Projection(Projection),
    Listing(NamedListing),
    /// `/Movies/Recommendations`
    Recommendations,
    /// `/Genres/{name}` and the other directories: one entry by exact name.
    Named {
        directory: &'static str,
        name: String,
    },
    /// `/UserItems/{id}/UserData`
    UserData {
        item: String,
    },
}

/// A listing of `/Items` that has a path of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamedListing {
    Trailers,
    Upcoming,
}

/// What a write can change in the caller's cached listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteEffect {
    /// Client preferences, logs and playback negotiation. Clients send some of
    /// these on every start or view change, so treating them as inventory
    /// writes would discard every cached listing of the caller.
    None,
    /// What was watched, and up to where. Listings keep their inventory and
    /// refresh this state per page.
    Playback,
    /// Like `Playback`, and also favorites and ratings, which people and
    /// artists have too.
    UserData,
    /// Settings of an account. They decide what it may see, and what its
    /// libraries look like, but change nothing in them.
    Accounts,
    /// Everything else discards the caller's cached listings.
    Inventory,
}

impl Route {
    /// `path` is the undecoded request path without the URL prefix, in any casing.
    pub(crate) fn of(method: &Method, path: &str) -> Self {
        let path = path.strip_prefix('/').unwrap_or(path);
        // Decode after splitting: an encoded slash belongs to its segment.
        let segments: Vec<String> = path
            .strip_suffix('/')
            .unwrap_or(path)
            .split('/')
            .map(|raw| percent_decode_str(raw).decode_utf8_lossy().into_owned())
            .collect();
        let lower: Vec<_> = segments.iter().map(|s| s.to_ascii_lowercase()).collect();
        let names: Vec<_> = lower.iter().map(String::as_str).collect();
        let names = names.as_slice();
        Self {
            kind: RouteKind::of(method, names, &segments),
            index: IndexRead::of(names, &segments),
            reusable: matches!(
                names,
                ["movies", "recommendations"]
                    | ["search", "hints"]
                    | ["userviews", "groupingoptions"]
                    | ["playlists", _, "items"]
                    | ["items", _, "collections" | "ancestors"]
            ),
            writes: WriteEffect::of(names),
            without_items: match names {
                ["trailers"] | ["shows", "upcoming"] | ["users", _, "suggestions"] => {
                    Some(json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}))
                }
                ["search", "hints"] => Some(json!({"SearchHints": [], "TotalRecordCount": 0})),
                ["movies", "recommendations"] => Some(json!([])),
                _ => None,
            },
            segments,
        }
    }

    /// Whether Jellyfin itself serves the path anonymously.
    ///
    /// Requests that carry a token the proxy issued are always forwarded, so odd
    /// client and plugin routes keep working. Everyone else reaches a backend
    /// only through these paths, so probes (`/config.php`, `/.env`, ...) cannot
    /// get the proxy's IP banned there (#224).
    pub(crate) fn is_public(&self) -> bool {
        self.matches_any(&PUBLIC_ROUTES)
    }

    fn matches_any(&self, patterns: &[RoutePattern]) -> bool {
        // Nothing may smuggle structure past the patterns.
        let plain = |segment: &String| {
            !matches!(segment.as_str(), "" | "." | "..")
                && !segment.contains(['/', '\\', char::REPLACEMENT_CHARACTER])
        };
        self.segments.iter().all(plain) && patterns.iter().any(|p| p.matches(&self.segments))
    }
}

impl RouteKind {
    fn of(method: &Method, names: &[&str], segments: &[String]) -> Self {
        let get = method == Method::GET;
        let post = method == Method::POST;
        let delete = method == Method::DELETE;
        let state = |tag, item: usize| Self::ItemState {
            tag,
            item: segments[item].clone(),
        };
        match names {
            ["sessions", "playing"] if post => Self::PlaybackReport(PlaybackSessionAction::Start),
            ["sessions", "playing", "progress"] if post => {
                Self::PlaybackReport(PlaybackSessionAction::Refresh)
            }
            ["sessions", "playing", "stopped"] if post => {
                Self::PlaybackReport(PlaybackSessionAction::Remove)
            }
            // An encoded or doubled slash must not hide the first name.
            _ if names
                .iter()
                .flat_map(|name| name.split('/'))
                .find(|name| !name.is_empty())
                == Some("sessions") =>
            {
                Self::LocalSession
            }
            ["videos", "activeencodings"] if delete => Self::StopTranscode,
            ["users", _, "playeditems", _] if post || delete => state("PlayedItems", 3),
            ["userplayeditems", _] if post || delete => state("UserPlayedItems", 1),
            ["users", _, "favoriteitems", _] if post || delete => state("FavoriteItems", 3),
            ["userfavoriteitems", _] if post || delete => state("UserFavoriteItems", 1),
            ["users", _, "items", _, "rating"] if post || delete => state("Items", 3),
            ["useritems", _, "rating"] if post || delete => state("UserItems", 1),
            ["playlists", _] | ["playlists", _, "users"] | ["playlists", _, "users", _] if get => {
                Self::PlaylistPermissions
            }
            ["items", _, "ancestors"] if get => Self::Ancestors,
            _ => Self::Other,
        }
    }
}

impl IndexRead {
    /// Item details and ancestors stay with the owner: Jellyfin returns its full
    /// DTO for `/Items/{id}` regardless of `Fields`, and translates physical
    /// folders to library roots that a recursive listing never contains.
    fn of(names: &[&str], segments: &[String]) -> Option<Self> {
        let named = |directory| Self::Named {
            directory,
            name: segments[1].clone(),
        };
        Some(match names {
            ["trailers"] => Self::Listing(NamedListing::Trailers),
            ["search", "hints"] => Self::Projection(Projection::Hints),
            ["shows", "upcoming"] => Self::Listing(NamedListing::Upcoming),
            ["movies", "recommendations"] => Self::Recommendations,
            ["items", "counts"] => Self::Projection(Projection::Counts),
            ["genres", _] => named("Genres"),
            ["musicgenres", _] => named("MusicGenres"),
            ["artists", _] => named("Artists"),
            ["persons", _] => named("Persons"),
            ["studios", _] => named("Studios"),
            ["years", _] => named("Years"),
            ["useritems", _, "userdata"] => Self::UserData {
                item: segments[1].clone(),
            },
            _ => return None,
        })
    }
}

impl WriteEffect {
    fn of(names: &[&str]) -> Self {
        match names {
            ["sessions", "playing"]
            | ["sessions", "playing", _]
            // Playback start, progress and stop reports by item.
            | ["playingitems", _]
            | ["playingitems", _, _]
            | ["users", _, "playingitems", _]
            | ["users", _, "playingitems", _, _]
            | ["userplayeditems", _]
            | ["users", _, "playeditems", _] => Self::Playback,
            ["userfavoriteitems", _]
            | ["users", _, "favoriteitems", _]
            | ["users", _, "items", _, "rating" | "userdata"]
            | ["useritems", _, "rating" | "userdata"] => Self::UserData,
            ["displaypreferences" | "clientlog" | "sessions" | "syncplay" | "quickconnect", ..]
            | ["items", _, "playbackinfo"]
            | ["videos", "activeencodings", ..] => Self::None,
            ["users"]
            | ["users", _]
            | ["users", _, "policy" | "configuration"] => Self::Accounts,
            _ => Self::Inventory,
        }
    }
}

/// Environment variable with additional unauthenticated route patterns.
pub(crate) const EXTRA_PUBLIC_ROUTES_ENV: &str = "JELLYSWARRM_EXTRA_PUBLIC_ROUTES";

/// Pattern syntax, matched case-insensitively against path segments:
/// - a literal segment matches itself;
/// - `*` matches exactly one segment;
/// - a final `**` matches any remainder, including nothing.
///
/// Routes with a dedicated handler (`/System/Info/Public`, `/Users/Public`,
/// `/Users/AuthenticateByName`, `/QuickConnect/*`, `/Branding/Configuration`)
/// never reach the catch-all and need no entry here.
pub(crate) const DEFAULT_PUBLIC_ROUTES: &[&str] = &[
    "/System/Ping",
    "/System/Info/Public",
    "/Branding/**",
    "/QuickConnect/**",
    "/web/**",
    "/Items/*/Images/*/**",
    "/Users/*/Images/*/**",
    "/Persons/*/Images/*/**",
    "/Artists/*/Images/*/**",
    "/Genres/*/Images/*/**",
    "/MusicGenres/*/Images/*/**",
    "/Studios/*/Images/*/**",
];

static PUBLIC_ROUTES: LazyLock<Vec<RoutePattern>> = LazyLock::new(|| {
    let extra = std::env::var(EXTRA_PUBLIC_ROUTES_ENV).unwrap_or_default();
    let extra = parse_patterns(&extra);
    if !extra.is_empty() {
        info!(
            "Allowing extra unauthenticated routes from {EXTRA_PUBLIC_ROUTES_ENV}: {:?}",
            extra.iter().map(|p| &p.source).collect::<Vec<_>>()
        );
    }
    DEFAULT_PUBLIC_ROUTES
        .iter()
        .filter_map(|p| RoutePattern::parse(p))
        .chain(extra)
        .collect()
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoutePattern {
    source: String,
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Literal(String),
    Any,
    Rest,
}

impl RoutePattern {
    pub(crate) fn parse(pattern: &str) -> Option<Self> {
        let pattern = pattern.trim();
        if !pattern.starts_with('/') {
            return None;
        }
        let parts: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
        let mut segments = Vec::with_capacity(parts.len());
        for (index, part) in parts.iter().enumerate() {
            let segment = match *part {
                "**" if index + 1 == parts.len() => Segment::Rest,
                "**" => return None,
                "*" => Segment::Any,
                literal => Segment::Literal(literal.to_ascii_lowercase()),
            };
            segments.push(segment);
        }
        Some(Self {
            source: pattern.to_owned(),
            segments,
        })
    }

    fn matches(&self, path: &[String]) -> bool {
        let mut path = path.iter();
        for segment in &self.segments {
            match segment {
                Segment::Rest => return true,
                Segment::Any => {
                    if path.next().is_none() {
                        return false;
                    }
                }
                Segment::Literal(literal) => match path.next() {
                    Some(part) if part.eq_ignore_ascii_case(literal) => {}
                    _ => return false,
                },
            }
        }
        path.next().is_none()
    }
}

/// Parse a comma-separated pattern list; invalid entries are logged and skipped.
pub(crate) fn parse_patterns(list: &str) -> Vec<RoutePattern> {
    list.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let parsed = RoutePattern::parse(p);
            if parsed.is_none() {
                warn!("Ignoring invalid entry in {EXTRA_PUBLIC_ROUTES_ENV}: {p:?}");
            }
            parsed
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Vec<RoutePattern> {
        DEFAULT_PUBLIC_ROUTES
            .iter()
            .map(|p| RoutePattern::parse(p).expect("default pattern parses"))
            .collect()
    }

    fn is_public_path(path: &str, patterns: &[RoutePattern]) -> bool {
        Route::of(&Method::GET, path).matches_any(patterns)
    }

    #[test]
    fn default_patterns_all_parse() {
        assert_eq!(defaults().len(), DEFAULT_PUBLIC_ROUTES.len());
    }

    #[test]
    fn anonymous_jellyfin_endpoints_are_public() {
        let patterns = defaults();
        for path in [
            "/System/Ping",
            "/system/ping",
            "/System/Info/Public",
            "/Branding/Css",
            "/Branding/Css.css",
            "/Branding/Splashscreen",
            "/QuickConnect/Enabled",
            "/web/index.html",
            "/web/",
            "/Items/0123456789abcdef0123456789abcdef/Images/Primary",
            "/Items/0123456789abcdef0123456789abcdef/Images/Backdrop/0",
            "/Users/0123456789abcdef0123456789abcdef/Images/Primary",
            "/Persons/Tom%20Hanks/Images/Primary",
            "/Studios/Studio%20Ghibli/Images/Thumb",
        ] {
            assert!(is_public_path(path, &patterns), "{path} should be public");
        }
    }

    #[test]
    fn probes_and_private_endpoints_are_not_public() {
        let patterns = defaults();
        for path in [
            "/",
            "/config.php",
            "/secrets.json",
            "/.env",
            "/.git/config",
            "/wp-login.php",
            "/System/Info",
            "/System/Logs",
            "/System/Configuration",
            "/Startup/Configuration",
            "/Items",
            "/Items/abc",
            "/Items/abc/Images",
            "/Users/abc/Items",
            "/Library/VirtualFolders",
            "/Plugins",
            "/Videos/abc/Trickplay/320/0.jpg",
        ] {
            assert!(
                !is_public_path(path, &patterns),
                "{path} must not be public"
            );
        }
    }

    #[test]
    fn traversal_and_encoded_separators_are_rejected() {
        let patterns = defaults();
        for path in [
            "/Branding/../config.php",
            "/Branding/%2e%2e/config.php",
            "/web/..%2F..%2Fconfig.php",
            "/web/%2F/config.php",
            "/web/%5C..%5Cconfig.php",
            "/Items//Images/Primary",
            "/web/./index.html",
            "/web/%ff",
        ] {
            assert!(!is_public_path(path, &patterns), "{path} must be rejected");
        }
    }

    #[test]
    fn pattern_parsing() {
        assert!(RoutePattern::parse("no-leading-slash").is_none());
        assert!(RoutePattern::parse("/a/**/b").is_none());
        assert!(RoutePattern::parse(" /Plugin/Thing/** ").is_some());
        assert_eq!(
            parse_patterns(" /Foo/* , bad, ,/Bar/**"),
            vec![
                RoutePattern::parse("/Foo/*").unwrap(),
                RoutePattern::parse("/Bar/**").unwrap()
            ]
        );
    }

    #[test]
    fn single_wildcard_matches_exactly_one_segment() {
        let patterns = parse_patterns("/Plugin/*/Logo");
        assert!(is_public_path("/plugin/abc/logo", &patterns));
        assert!(!is_public_path("/Plugin/Logo", &patterns));
        assert!(!is_public_path("/Plugin/a/b/Logo", &patterns));
        assert!(!is_public_path("/Plugin/abc/Logo/extra", &patterns));
    }

    #[test]
    fn extra_patterns_extend_the_defaults() {
        let mut patterns = defaults();
        assert!(!is_public_path("/Intros/Public/abc", &patterns));
        patterns.extend(parse_patterns("/Intros/Public/**"));
        assert!(is_public_path("/Intros/Public/abc", &patterns));
    }

    #[test]
    fn index_reads_match_whole_paths_in_any_casing() {
        let named = |directory, name: &str| {
            Some(IndexRead::Named {
                directory,
                name: name.into(),
            })
        };
        let projection = |projection| Some(IndexRead::Projection(projection));
        for (path, expected) in [
            ("/Items/Counts", projection(Projection::Counts)),
            ("/iTeMs/cOuNtS/", projection(Projection::Counts)),
            ("/search/hints", projection(Projection::Hints)),
            (
                "/Shows/UPCOMING",
                Some(IndexRead::Listing(NamedListing::Upcoming)),
            ),
            (
                "/Trailers/",
                Some(IndexRead::Listing(NamedListing::Trailers)),
            ),
            ("/Movies/Recommendations", Some(IndexRead::Recommendations)),
            ("/GENRES/Film%20Noir", named("Genres", "Film Noir")),
            ("/Genres/Rock%2FPop", named("Genres", "Rock/Pop")),
            ("/musicgenres/Rock", named("MusicGenres", "Rock")),
            ("/Artists/A", named("Artists", "A")),
            ("/Persons/A", named("Persons", "A")),
            ("/Studios/A", named("Studios", "A")),
            ("/Years/1999", named("Years", "1999")),
            (
                "/UserItems/id/userdata",
                Some(IndexRead::UserData { item: "id".into() }),
            ),
            // The owner answers these, whatever the index holds.
            ("/Items/id", None),
            ("/Items/id/Ancestors", None),
            ("/Items/Counts/Extra", None),
            ("/Users/id/Items/Counts", None),
            ("/Items/id/Trailers", None),
            ("/Genres/Drama/Images/Primary", None),
            ("/UserItems/id/Rating", None),
            ("/UserItems/id/UserData/Extra", None),
            ("/Genres", None),
            ("/Search", None),
            ("/", None),
        ] {
            assert_eq!(Route::of(&Method::GET, path).index, expected, "{path}");
        }
    }

    #[test]
    fn single_paths_are_forwarded_with_their_own_rules() {
        use PlaybackSessionAction::*;
        let report = RouteKind::PlaybackReport;
        let state = |tag, item: &str| RouteKind::ItemState {
            tag,
            item: item.into(),
        };
        for (method, path, expected) in [
            (Method::POST, "/Sessions/Playing", report(Start)),
            (Method::POST, "/sessions/PLAYING/progress", report(Refresh)),
            (Method::POST, "/Sessions/Playing/Stopped/", report(Remove)),
            (Method::GET, "/Sessions/Playing", RouteKind::LocalSession),
            (Method::POST, "/Se%73sions/Logout", RouteKind::LocalSession),
            (Method::POST, "/%2FSessions/Logout", RouteKind::LocalSession),
            (Method::POST, "//Sessions/Playing", RouteKind::LocalSession),
            (
                Method::DELETE,
                "/Videos/ActiveEncodings",
                RouteKind::StopTranscode,
            ),
            (Method::GET, "/Videos/ActiveEncodings", RouteKind::Other),
            (
                Method::POST,
                "/Users/u/PlayedItems/Id",
                state("PlayedItems", "Id"),
            ),
            (
                Method::DELETE,
                "/userplayeditems/Id",
                state("UserPlayedItems", "Id"),
            ),
            (
                Method::DELETE,
                "/Users/u/FavoriteItems/Id",
                state("FavoriteItems", "Id"),
            ),
            (
                Method::POST,
                "/UserFavoriteItems/Id",
                state("UserFavoriteItems", "Id"),
            ),
            (
                Method::POST,
                "/Users/u/Items/Id/Rating",
                state("Items", "Id"),
            ),
            (
                Method::DELETE,
                "/UserItems/Id/Rating",
                state("UserItems", "Id"),
            ),
            (Method::POST, "/UserItems/Id/UserData", RouteKind::Other),
            (Method::GET, "/UserPlayedItems/Id", RouteKind::Other),
            (Method::GET, "/Playlists/id", RouteKind::PlaylistPermissions),
            (
                Method::GET,
                "/Playlists/id/Users/user/",
                RouteKind::PlaylistPermissions,
            ),
            (
                Method::GET,
                "/%50laylists/id/%55sers",
                RouteKind::PlaylistPermissions,
            ),
            (Method::POST, "/Playlists/id", RouteKind::Other),
            (Method::GET, "/Playlists/id/Items", RouteKind::Other),
            (Method::GET, "/Playlists/id/InstantMix", RouteKind::Other),
            (Method::GET, "/Collections/id", RouteKind::Other),
        ] {
            assert_eq!(Route::of(&method, path).kind, expected, "{method} {path}");
        }
    }

    #[test]
    fn writes_keep_the_cached_listings_they_cannot_change() {
        for (effect, paths) in [
            (
                WriteEffect::Playback,
                &[
                    "/Sessions/Playing",
                    "/Sessions/Playing/Progress",
                    "/Users/u/PlayedItems/item",
                    "/UserPlayedItems/item",
                    "/PlayingItems/item",
                    "/PlayingItems/item/Progress",
                    "/Users/u/PlayingItems/item",
                    "/Users/u/PlayingItems/item/Progress",
                ][..],
            ),
            (
                WriteEffect::UserData,
                &[
                    "/Users/u/FavoriteItems/item",
                    "/UserFavoriteItems/item",
                    "/Users/u/Items/item/Rating",
                    "/UserItems/item/Rating",
                    "/UserItems/item/UserData",
                ],
            ),
            (
                WriteEffect::None,
                &[
                    "/DisplayPreferences/usersettings",
                    "/ClientLog/Document",
                    "/Sessions/Capabilities/Full",
                    "/Items/item/PlaybackInfo",
                    "/Videos/ActiveEncodings",
                    "/SyncPlay/Join",
                ],
            ),
            (
                WriteEffect::Inventory,
                &[
                    "/Items/item",
                    "/Items/item/Refresh",
                    "/Collections",
                    "/Playlists/list/Items",
                    "/Library/Refresh",
                ],
            ),
            (
                WriteEffect::Accounts,
                &[
                    "/Users/u",
                    "/Users/Configuration",
                    "/Users/u/Policy",
                    "/Users/u/Configuration",
                ],
            ),
        ] {
            for path in paths {
                assert_eq!(Route::of(&Method::POST, path).writes, effect, "{path}");
            }
        }
    }
}
