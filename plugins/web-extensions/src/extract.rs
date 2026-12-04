//! Find what Jellyfin plugins added to a backend's web client `index.html`.
//!
//! Plugins such as Media Bar Enhanced, JavaScript Injector or Jellyfin
//! Enhanced add `<script>`, `<link>` and `<style>` elements, loading files
//! from their own API root on the backend (`../MediaBarEnhanced/…`). Everything
//! else in the page is jellyfin-web's own: files next to `index.html`, and one
//! inline style. Only the added elements are returned.

/// Where an element was found, and goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Head,
    Body,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Injection {
    pub location: Location,
    /// The element, with backend-absolute paths made relative to `/web/`.
    pub html: String,
    /// First path segments of the backend paths it loads, e.g.
    /// `MediaBarEnhanced`.
    pub roots: Vec<String>,
}

/// Jellyfin's own API roots. Files under them are served by Jellyswarrm's
/// normal routing, never forwarded as a plugin's.
const JELLYFIN_ROOTS: &[&str] = &[
    "Artists",
    "Audio",
    "Auth",
    "Branding",
    "Channels",
    "Collections",
    "Devices",
    "DisplayPreferences",
    "Dlna",
    "Environment",
    "Genres",
    "GetUtcTime",
    "Items",
    "Libraries",
    "Library",
    "LiveStreams",
    "LiveTv",
    "Localization",
    "MediaSegments",
    "Movies",
    "MusicGenres",
    "Packages",
    "Persons",
    "Playback",
    "Playlists",
    "Plugins",
    "QuickConnect",
    "Repositories",
    "ScheduledTasks",
    "Search",
    "Sessions",
    "Shows",
    "socket",
    "Startup",
    "Studios",
    "SyncPlay",
    "System",
    "Tmdb",
    "Trailers",
    "UserImage",
    "UserItems",
    "UserViews",
    "Users",
    "Videos",
    "web",
    "websocket",
    "Years",
];

/// The elements plugins added to `page`, in page order. `base_path` is the
/// backend's base URL path (`""` or e.g. `"/jellyfin"`): an absolute
/// `/jellyfin/Name/x.js` becomes `../Name/x.js`, which works under any
/// Jellyswarrm URL prefix.
pub fn injections(page: &str, base_path: &str) -> Vec<Injection> {
    let base_path = base_path.trim_end_matches('/');
    let lower = page.to_ascii_lowercase();
    let mut found: Vec<Injection> = Vec::new();
    for (location, open, close) in [
        (Location::Head, "<head", "</head>"),
        (Location::Body, "<body", "</body>"),
    ] {
        let Some(start) = lower
            .find(open)
            .and_then(|at| lower[at..].find('>').map(|end| at + end + 1))
        else {
            continue;
        };
        let end = lower[start..]
            .rfind(close)
            .map_or(page.len(), |end| start + end);
        for element in elements(&page[start..end], &lower[start..end]) {
            if let Some((html, roots)) = added(element, base_path) {
                if !found.iter().any(|injection| injection.html == html) {
                    found.push(Injection {
                        location,
                        html,
                        roots,
                    });
                }
            }
        }
    }
    found
}

/// The `<script>`, `<style>` and `<link>` elements and `<!-- BEGIN … -->` …
/// `<!-- END … -->` blocks in `html`, in order.
fn elements<'a>(html: &'a str, lower: &str) -> Vec<&'a str> {
    let mut elements = Vec::new();
    let mut at = 0;
    while let Some(offset) = lower[at..].find('<') {
        let start = at + offset;
        let rest = &lower[start..];
        let end = if rest.starts_with("<!--") {
            let comment_end = rest.find("-->").map_or(rest.len(), |end| end + 3);
            let text = rest[4..comment_end.saturating_sub(3).max(4)].trim();
            if text.starts_with("begin ") {
                // The whole block, through its END comment.
                match rest
                    .find("<!-- end")
                    .and_then(|end| rest[end..].find("-->").map(|close| end + close + 3))
                {
                    Some(end) => {
                        elements.push(&html[start..start + end]);
                        end
                    }
                    None => comment_end,
                }
            } else {
                comment_end
            }
        } else if let Some(name) = ["script", "style"]
            .into_iter()
            .find(|name| tag_is(rest, name))
        {
            let close = format!("</{name}>");
            let end = rest
                .find(&close)
                .map_or(rest.len(), |end| end + close.len());
            elements.push(&html[start..start + end]);
            end
        } else if tag_is(rest, "link") {
            let end = rest.find('>').map_or(rest.len(), |end| end + 1);
            elements.push(&html[start..start + end]);
            end
        } else {
            1
        };
        at = start + end.max(1);
    }
    elements
}

/// `rest` starts with the tag `<name`, not a longer tag name.
fn tag_is(rest: &str, name: &str) -> bool {
    rest[1..].starts_with(name)
        && rest[1 + name.len()..]
            .chars()
            .next()
            .is_some_and(|next| next.is_ascii_whitespace() || next == '>' || next == '/')
}

/// The element as it goes into Jellyswarrm's page, with its roots, if a
/// plugin added it.
fn added(element: &str, base_path: &str) -> Option<(String, Vec<String>)> {
    let lower = element.to_ascii_lowercase();
    let block = lower.starts_with("<!--");
    if !block {
        match attribute(
            element,
            if lower.starts_with("<link") {
                "href"
            } else {
                "src"
            },
        ) {
            // jellyfin-web's own files sit next to index.html.
            Some((_, value)) if is_web_local(value, base_path) => return None,
            Some(_) => {}
            // A link without a target, or jellyfin-web's inline style.
            None if lower.starts_with("<link") => return None,
            None if lower.starts_with("<style") && lower.contains("maindrawerhandle") => {
                return None
            }
            None => {}
        }
    }
    let mut html = String::with_capacity(element.len());
    let mut roots: Vec<String> = Vec::new();
    let mut rest = element;
    while let Some((range, value)) = next_reference(rest) {
        let (path, root) = relative(value, base_path);
        html.push_str(&rest[..range.start]);
        html.push_str(&path);
        rest = &rest[range.end..];
        if let Some(root) = root {
            if !roots.iter().any(|known| known.eq_ignore_ascii_case(&root)) {
                roots.push(root);
            }
        }
    }
    html.push_str(rest);
    Some((html, roots))
}

/// The value of the first `src` or `href` attribute and its byte range.
fn next_reference(element: &str) -> Option<(std::ops::Range<usize>, &str)> {
    ["src", "href"]
        .into_iter()
        .filter_map(|name| attribute(element, name))
        .min_by_key(|(range, _)| range.start)
}

/// `name="value"` or `name='value'` in `element`: the value's range and text.
fn attribute<'a>(element: &'a str, name: &str) -> Option<(std::ops::Range<usize>, &'a str)> {
    let lower = element.to_ascii_lowercase();
    let mut from = 0;
    while let Some(offset) = lower[from..].find(name) {
        let at = from + offset;
        from = at + name.len();
        let preceded = lower[..at]
            .chars()
            .next_back()
            .is_some_and(|before| before.is_ascii_whitespace());
        let after = lower[from..].trim_start();
        if !preceded || !after.starts_with('=') {
            continue;
        }
        let value_at = element.len() - after[1..].trim_start().len();
        let quote = element[value_at..].chars().next()?;
        if quote != '"' && quote != '\'' {
            continue;
        }
        let start = value_at + 1;
        let end = start + element[start..].find(quote)?;
        return Some((start..end, &element[start..end]));
    }
    None
}

/// A file of jellyfin-web itself: relative to `/web/` without leaving it, or
/// absolute under `<base>/web/`.
fn is_web_local(value: &str, base_path: &str) -> bool {
    if value.contains("://") || value.starts_with("//") || value.starts_with("data:") {
        return false;
    }
    if let Some(absolute) = value.strip_prefix('/') {
        let path = format!("/{absolute}");
        let path = path.strip_prefix(base_path).unwrap_or(&path);
        return path.len() > 4 && path[..5].eq_ignore_ascii_case("/web/");
    }
    !value.starts_with("../")
}

/// `value` as Jellyswarrm's page needs it, and the backend root it loads
/// from: backend-absolute paths become relative to `/web/`.
fn relative(value: &str, base_path: &str) -> (String, Option<String>) {
    let path = if let Some(relative) = value.strip_prefix("../") {
        relative.to_owned()
    } else if value.starts_with('/') && !value.starts_with("//") {
        let path = value.strip_prefix(base_path).unwrap_or(value);
        path.trim_start_matches('/').to_owned()
    } else {
        return (value.to_owned(), None);
    };
    let root = path
        .split(['/', '?', '#'])
        .next()
        .filter(|root| is_plugin_root(root))
        .map(str::to_owned);
    (format!("../{path}"), root)
}

/// A segment that can be a plugin's route: plain characters, not Jellyfin's.
fn is_plugin_root(root: &str) -> bool {
    !root.is_empty()
        && root
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && root != "."
        && root != ".."
        && !JELLYFIN_ROOTS
            .iter()
            .any(|jellyfin| jellyfin.eq_ignore_ascii_case(root))
}
