//! Name the library views in which copies of the same media share an identity.

/// A view of the catalog. Copies are matched within one: two libraries of one
/// server, such as films in two resolutions, are not each other's duplicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaScopeKind {
    Configured,
    Automatic,
    /// The contents of a merged show, season, artist or album.
    Aggregate,
    Catalog,
    Latest,
    Search,
    Resume,
    NextUp,
    /// Home-screen rows without a library, such as favorites.
    Row,
}

/// The [`MediaScopeKind::Catalog`] of everything on all servers.
pub(crate) const WHOLE_CATALOG: &str = "all";

impl MediaScopeKind {
    /// The persisted name of this view of `resource`, a library or merged item.
    /// It names no viewer, so everybody gets the same IDs.
    pub(crate) fn key(self, resource: &str) -> String {
        let kind = match self {
            Self::Configured => "configured",
            Self::Automatic => "automatic",
            Self::Aggregate => "aggregate",
            Self::Catalog => "catalog",
            Self::Latest => "latest",
            Self::Search => "search",
            Self::Resume => "resume",
            Self::NextUp => "nextup",
            Self::Row => "row",
        };
        format!("{kind}:{resource}")
    }

    /// Orders the persisted names by how well an item's ID from there names it
    /// anywhere else: first that of its library, which clients browse.
    pub(crate) fn standing(key: &str) -> u8 {
        match key.split(':').next() {
            Some("configured" | "automatic") => 0,
            Some("catalog") => 1,
            _ => 2,
        }
    }
}
