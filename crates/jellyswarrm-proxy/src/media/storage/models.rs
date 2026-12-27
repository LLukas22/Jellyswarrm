//! Persisted media mappings, version records, and validated reconciliation evidence.
use super::*;
#[derive(Debug, Clone)]
pub(crate) struct MediaMapping {
    pub(crate) id: i64,
    pub(crate) virtual_media_id: VirtualItemId,
    pub(crate) original_media_id: BackendItemId,
    pub(crate) server_id: ServerId,
}

#[derive(Debug, Clone)]
pub(crate) struct MediaVersionGroup {
    pub(crate) id: i64,
    /// The ID it was asked for by.
    pub(crate) virtual_media_id: VirtualItemId,
    /// The ID it is listed under. Others are from before a merge.
    pub(crate) canonical_id: VirtualItemId,
    /// The view of the catalog that it belongs to, see [`MediaScopeKind::key`].
    ///
    /// [`MediaScopeKind::key`]: crate::media::scope::MediaScopeKind::key
    pub(crate) scope: String,
}

/// One backend's copy of an item.
#[derive(Debug, Clone)]
pub(crate) struct MappedMember {
    pub(crate) mapping: MediaMapping,
    pub(crate) server: Server,
}

impl MappedMember {
    pub(crate) fn compare_route(&self, other: &Self) -> std::cmp::Ordering {
        crate::servers::compare_routes(
            &self.server,
            self.mapping.original_media_id.as_str(),
            &other.server,
            other.mapping.original_media_id.as_str(),
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MediaVersionSourceObservation {
    pub(crate) member_mapping_id: i64,
    pub(crate) source_virtual_id: VirtualItemId,
}

/// Which versions of a copy a document lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VersionCoverage {
    /// All of them: versions observed earlier are gone.
    Complete,
    /// Playback negotiation can be limited to one source, live stream or the
    /// client's capabilities.
    Partial,
}

#[derive(Debug, Clone)]
pub(crate) struct MediaCatalogSnapshot {
    pub(crate) source_key: String,
    pub(crate) server_id: ServerId,
    pub(crate) complete: bool,
    /// Set if this is from the library index. Otherwise the backend just told
    /// this one viewer.
    pub(crate) indexed: Option<Indexed>,
    pub(crate) observations: Vec<MediaObservation>,
}

/// Where the library index has a listing from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Indexed {
    /// When it was true. Whatever was seen since then stays.
    pub(crate) as_of: ReconciliationGeneration,
    pub(crate) access: Access,
}

/// What a viewer may see of a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Access {
    /// Digest of what decides it. Everybody with an equal one gets the same.
    pub(crate) audience: u64,
    /// When it last changed, as far as that is known. What the viewer saw
    /// before may be hidden now.
    pub(crate) since: Option<ReconciliationGeneration>,
}

/// Issued by the persistent reconciliation clock; cannot be fabricated from an
/// item/group ID or a caller-provided integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ReconciliationGeneration(pub(super) i64);

impl ReconciliationGeneration {
    pub(crate) fn as_i64(self) -> i64 {
        self.0
    }
}

/// Fetch evidence is distinct from query coverage. Bounded/partial sources can
/// contribute observations, but neither is a complete inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InventorySourceStatus {
    Complete,
    Bounded,
    Incomplete,
}

pub(crate) struct InventorySourceEvidence {
    pub(crate) source_key: String,
    pub(crate) server_id: ServerId,
    pub(crate) status: InventorySourceStatus,
}

#[derive(Debug, thiserror::Error)]
#[error("inconsistent catalog inventory evidence")]
pub(crate) struct InvalidInventoryEvidence;

/// Only validated construction can grant replacement/pruning authority. The
/// payload cannot be mutated after checking source identity and query coverage.
pub(crate) struct CompleteInventory {
    pub(super) snapshots: Vec<MediaCatalogSnapshot>,
    pub(super) coverage: BTreeSet<MediaKind>,
    pub(super) prune_missing_sources: bool,
}

pub(crate) enum InventoryUpdate {
    Observations(Vec<MediaCatalogSnapshot>),
    CompleteInventory(CompleteInventory),
}

/// An [`InventoryUpdate`] that is stored, without its items.
#[derive(Clone)]
pub(crate) struct PublishedInventory {
    /// Without observations.
    pub(super) snapshots: Vec<MediaCatalogSnapshot>,
    /// The kinds that it lists all of or, if incomplete, any of.
    pub(super) kinds: BTreeSet<MediaKind>,
    pub(super) prune_missing_sources: bool,
}

impl PublishedInventory {
    /// The same as it is for a viewer with this access to each source.
    pub(crate) fn seen_with(mut self, access: impl IntoIterator<Item = Access>) -> Self {
        for (snapshot, access) in self.snapshots.iter_mut().zip(access) {
            if let Some(indexed) = &mut snapshot.indexed {
                indexed.access = access;
            }
        }
        self
    }
}

impl InventoryUpdate {
    pub(crate) fn published(&self) -> PublishedInventory {
        let (snapshots, coverage, prune_missing_sources) = match self {
            Self::Observations(snapshots) => (snapshots, None, false),
            Self::CompleteInventory(inventory) => (
                &inventory.snapshots,
                Some(&inventory.coverage),
                inventory.prune_missing_sources,
            ),
        };
        let observed = snapshots.iter().flat_map(|source| &source.observations);
        let observed = || observed.map(|item| item.kind).collect();
        let without_items = |source: &MediaCatalogSnapshot| MediaCatalogSnapshot {
            source_key: source.source_key.clone(),
            observations: Vec::new(),
            ..*source
        };
        PublishedInventory {
            kinds: coverage.cloned().unwrap_or_else(observed),
            snapshots: snapshots.iter().map(without_items).collect(),
            prune_missing_sources,
        }
    }

    pub(crate) fn validated_inventory(
        mut snapshots: Vec<MediaCatalogSnapshot>,
        coverage: BTreeSet<MediaKind>,
        evidence: &[InventorySourceEvidence],
        unavailable_sources: usize,
    ) -> Result<Self, InvalidInventoryEvidence> {
        if coverage.is_empty() || evidence.is_empty() {
            return Err(InvalidInventoryEvidence);
        }
        let mut sources = HashMap::new();
        for source in evidence {
            if source.source_key.is_empty()
                || sources.insert(source.source_key.as_str(), source).is_some()
            {
                return Err(InvalidInventoryEvidence);
            }
        }
        let mut seen = HashSet::new();
        for snapshot in &mut snapshots {
            let source = sources
                .get(snapshot.source_key.as_str())
                .ok_or(InvalidInventoryEvidence)?;
            if source.server_id != snapshot.server_id || !seen.insert(snapshot.source_key.clone()) {
                return Err(InvalidInventoryEvidence);
            }
            // Never trust a separately supplied snapshot.complete flag.
            snapshot.complete = source.status == InventorySourceStatus::Complete;
        }
        // A claimed complete source must actually have an inventory, including
        // an explicit empty snapshot when all items were deleted.
        if evidence.iter().any(|source| {
            source.status == InventorySourceStatus::Complete && !seen.contains(&source.source_key)
        }) {
            return Err(InvalidInventoryEvidence);
        }
        let prune_missing_sources = unavailable_sources == 0
            && evidence
                .iter()
                .all(|source| source.status == InventorySourceStatus::Complete);
        Ok(Self::CompleteInventory(CompleteInventory {
            snapshots,
            coverage,
            prune_missing_sources,
        }))
    }
}

impl<'r> sqlx::FromRow<'r, SqliteRow> for MediaMapping {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("media_id")?,
            virtual_media_id: VirtualItemId::from(row.try_get::<String, _>("virtual_media_id")?),
            original_media_id: row.try_get("original_media_id")?,
            server_id: ServerId::new(row.try_get("server_id")?),
        })
    }
}

impl<'r> sqlx::FromRow<'r, SqliteRow> for MappedMember {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            mapping: MediaMapping::from_row(row)?,
            server: Server::from_session_join_row(row)?,
        })
    }
}

impl<'r> sqlx::FromRow<'r, SqliteRow> for MediaVersionGroup {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            virtual_media_id: VirtualItemId::from(row.try_get::<String, _>("virtual_media_id")?),
            canonical_id: VirtualItemId::from(row.try_get::<String, _>("canonical_id")?),
            scope: row.try_get("scope")?,
        })
    }
}

/// `SELECT` the columns of a [`MappedMember`], given the rest of the query. It
/// has to name `media_mappings m` and `servers s`.
macro_rules! select_members {
    ($from:literal) => {
        concat!(
            "SELECT m.id AS media_id, m.virtual_media_id, m.original_media_id,
                s.id AS server_id, s.name AS server_name, s.url AS server_url_full, s.priority,
                s.media_streaming_mode, s.created_at AS server_created_at,
                s.updated_at AS server_updated_at ",
            $from
        )
    };
}
pub(super) use select_members;

/// Whether several copies on one server are fine in the group `$id`: they are
/// encodings of the same numbered episode of a matched show.
macro_rules! numbered {
    ($id:literal) => {
        concat!(
            "(SELECT COUNT(*) = 1 AND MIN(provider) = 'series-group:episode'
              FROM movie_version_group_aliases WHERE group_id = ",
            $id,
            ")"
        )
    };
}
pub(super) use numbered;

/// Whether `viewer`, an SQL parameter, sees the member `$member` of a scope. If
/// it is null: whether anybody does.
macro_rules! visible {
    ($viewer:literal, $member:literal) => {
        concat!(
            "CASE WHEN ",
            $viewer,
            " IS NULL THEN EXISTS (
                 SELECT 1 FROM movie_catalog_active active
                 WHERE active.scope_id = ",
            $member,
            ".scope_id
                   AND active.media_mapping_id = ",
            $member,
            ".media_mapping_id)
             ELSE EXISTS (
                 SELECT 1 FROM movie_catalog_seen seen
                 WHERE seen.viewer = ",
            $viewer,
            " AND seen.scope_id = ",
            $member,
            ".scope_id
                   AND seen.media_mapping_id = ",
            $member,
            ".media_mapping_id) END"
        )
    };
}
pub(super) use visible;
