//! Show single titles in another virtual library than the one their server
//! keeps them in. Rules name one server's copy, so they never guess a match.
use super::*;
use crate::domain::ids::{normalize_media_id, BackendItemId};
use std::collections::{BTreeMap, BTreeSet};

/// Which titles of a backend library a listing shows, by virtual ID. Seasons
/// and episodes follow their series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TitleFilter {
    Except(Arc<BTreeSet<String>>),
    Only(Arc<BTreeSet<String>>),
}

impl TitleFilter {
    pub(crate) fn shows(&self, id: &str, series: Option<&str>) -> bool {
        let placed = |titles: &BTreeSet<String>| {
            titles.contains(&normalize_media_id(id))
                || series.is_some_and(|series| titles.contains(&normalize_media_id(series)))
        };
        match self {
            Self::Except(titles) => !placed(titles),
            Self::Only(titles) => placed(titles),
        }
    }
}

/// A backend library that supplies a virtual library, entirely or in part.
#[derive(Debug, Clone)]
pub(crate) struct LibrarySource {
    pub(crate) member: MappedMember,
    pub(crate) titles: Option<TitleFilter>,
}

impl LibrarySource {
    /// Another library's folder, read only for the titles placed here.
    pub(crate) fn borrowed(&self) -> bool {
        matches!(self.titles, Some(TitleFilter::Only(_)))
    }
}

/// One server's copy of a title and the library it is shown in instead of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitlePlacement {
    pub(crate) server_id: ServerId,
    pub(crate) original_item_id: String,
    pub(crate) original_library_id: String,
    pub(crate) group_virtual_id: String,
}

impl VirtualLibraryService {
    pub(crate) async fn place_titles(
        &self,
        placements: &[TitlePlacement],
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for placement in placements {
            sqlx::query(
                "INSERT INTO title_placements
                    (server_id, original_item_id, original_library_id, group_virtual_id)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT(server_id, original_item_id) DO UPDATE SET
                    original_library_id = excluded.original_library_id,
                    group_virtual_id = excluded.group_virtual_id",
            )
            .bind(placement.server_id.as_i64())
            .bind(normalize_media_id(&placement.original_item_id))
            .bind(normalize_library_id(&placement.original_library_id))
            .bind(normalize_library_id(&placement.group_virtual_id))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.assignments_changed();
        Ok(())
    }

    /// Return copies to the library their server keeps them in.
    pub(crate) async fn reset_titles(
        &self,
        copies: &[(ServerId, String)],
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for (server, item) in copies {
            sqlx::query(
                "DELETE FROM title_placements WHERE server_id = ? AND original_item_id = ?",
            )
            .bind(server.as_i64())
            .bind(normalize_media_id(item))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.assignments_changed();
        Ok(())
    }

    /// The titles missing from a backend library because the viewer finds them
    /// in another one. `shown_in` is the virtual library being read, if any.
    pub(crate) async fn placed_elsewhere(
        &self,
        server: &crate::servers::Server,
        library: &str,
        shown_in: Option<&str>,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Option<TitleFilter>, sqlx::Error> {
        let index = self.index().await?;
        let mut visible = HashMap::new();
        let mut titles = Vec::new();
        for placement in index.placed_from(server.id, library) {
            let group = placement.group_virtual_id.as_str();
            if Some(group) == shown_in {
                continue;
            }
            // Without access to the other library, the title would be gone.
            let visible = match visible.get(group) {
                Some(visible) => *visible,
                None => {
                    let members = self
                        .members(
                            &index,
                            crate::media::scope::MediaScopeKind::Configured,
                            group,
                            scope,
                        )
                        .await?;
                    visible.insert(group, !members.0.is_empty());
                    !members.0.is_empty()
                }
            };
            if visible {
                titles.push(placement);
            }
        }
        if titles.is_empty() {
            return Ok(None);
        }
        let ids = self.virtual_titles(server, titles).await?;
        Ok(Some(TitleFilter::Except(ids)))
    }

    /// Libraries whose titles were placed in `group`, if the viewer can open them.
    pub(super) async fn borrowed(
        &self,
        index: &LibraryIndex,
        group: &str,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Vec<LibrarySource>, sqlx::Error> {
        let mut libraries = BTreeMap::<_, Vec<_>>::new();
        for placement in index.placed_in(group) {
            let member = index.assignment(placement.server_id, &placement.original_library_id);
            if member.is_none_or(|library| library.virtual_id != group) {
                let library = (
                    placement.server_id.as_i64(),
                    placement.original_library_id.as_str(),
                );
                libraries.entry(library).or_default().push(placement);
            }
        }
        let mut sources = Vec::with_capacity(libraries.len());
        for ((server, library), titles) in libraries {
            let server = ServerId::new(server);
            if !VirtualLibraryAccessScope::permits(server, scope, None)
                || !self.viewer_can_open(server, library, scope).await?
            {
                continue;
            }
            let Some(server) = self.server_storage.get_server_by_id(server).await? else {
                continue;
            };
            let mapping = self
                .media_storage
                .get_or_create_media_mapping(&library.into(), &server)
                .await?;
            let titles = self.virtual_titles(&server, titles).await?;
            sources.push(LibrarySource {
                member: MappedMember { mapping, server },
                titles: Some(TitleFilter::Only(titles)),
            });
        }
        Ok(sources)
    }

    /// Before the first complete inventory, nothing rules a library out.
    async fn viewer_can_open(
        &self,
        server: ServerId,
        library: &str,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<bool, sqlx::Error> {
        let Some(scope) = scope else { return Ok(true) };
        sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM library_viewer_inventories
                               WHERE user_id = ?1 AND server_id = ?2 AND generation > 0)
                 OR EXISTS(SELECT 1 FROM library_viewer_members
                           WHERE user_id = ?1 AND server_id = ?2 AND original_library_id = ?3)",
        )
        .bind(scope.user_id())
        .bind(server.as_i64())
        .bind(library)
        .fetch_one(&self.pool)
        .await
    }

    async fn virtual_titles(
        &self,
        server: &crate::servers::Server,
        titles: Vec<&TitlePlacement>,
    ) -> Result<Arc<BTreeSet<String>>, sqlx::Error> {
        let mut ids = BTreeSet::new();
        for title in titles {
            let original = BackendItemId::from(title.original_item_id.as_str());
            let mapping = self
                .media_storage
                .get_or_create_media_mapping(&original, server)
                .await?;
            ids.insert(normalize_media_id(mapping.virtual_media_id.as_str()));
        }
        Ok(Arc::new(ids))
    }
}
