//! Virtual library records, assignment errors, grouping modes, and access-scoped resolution results.

use crate::{domain::ids::ServerId, media::storage::MappedMember};

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct AutomaticVirtualLibrary {
    pub(crate) virtual_id: String,
    pub(crate) collection_type: String,
    pub(crate) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct VirtualLibraryAccessScope {
    user_id: crate::domain::user_id::UserId,
    server_ids: Vec<ServerId>,
}

impl VirtualLibraryAccessScope {
    pub(crate) fn new(
        user_id: impl Into<crate::domain::user_id::UserId>,
        server_ids: impl IntoIterator<Item = ServerId>,
    ) -> Self {
        let mut server_ids = server_ids.into_iter().collect::<Vec<_>>();
        server_ids.sort_by_key(|server_id| server_id.as_i64());
        server_ids.dedup();
        Self {
            user_id: user_id.into(),
            server_ids,
        }
    }

    pub(crate) fn user_id(&self) -> &str {
        &self.user_id
    }

    pub(crate) fn allows(&self, server_id: ServerId) -> bool {
        self.server_ids.contains(&server_id)
    }

    pub(crate) fn server_ids(&self) -> &[ServerId] {
        &self.server_ids
    }

    /// Whether `server_id` is inside the optional `scope` and, when a backend
    /// was already chosen, is that backend. `None` means "unrestricted".
    pub(crate) fn permits(
        server_id: ServerId,
        scope: Option<&Self>,
        required_server_id: Option<ServerId>,
    ) -> bool {
        required_server_id.is_none_or(|required| required == server_id)
            && scope.is_none_or(|scope| scope.allows(server_id))
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct LibraryGroup {
    pub(crate) virtual_id: String,
    pub(crate) name: String,
    /// Shared type of the assigned libraries, `mixed`, or `None` when unknown.
    pub(crate) collection_type: Option<String>,
}

/// Guards new assignments only. Movies, shows and untyped (mixed) libraries
/// combine freely, anything else needs the same type.
pub(crate) fn collection_types_compatible(group_type: Option<&str>, library_type: &str) -> bool {
    let video = |kind| matches!(kind, "" | "mixed" | "movies" | "tvshows");
    group_type.is_none_or(|group| group == library_type || (video(group) && video(library_type)))
}

#[derive(Debug, Clone)]
pub(crate) struct LibraryGroupMemberRecord {
    pub(crate) server_id: ServerId,
    pub(crate) original_library_id: String,
    pub(crate) library_name: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AssignLibraryError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("virtual library not found")]
    GroupNotFound,
    #[error("virtual library accepts {group_type}, not {library_type}")]
    CollectionTypeMismatch {
        group_type: String,
        library_type: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredLibrary {
    pub(crate) server_id: ServerId,
    pub(crate) original_library_id: String,
    pub(crate) name: String,
    pub(crate) collection_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserServerLibraryPolicy {
    pub(crate) allow_all_libraries: bool,
    pub(crate) allowed_library_ids: std::collections::HashSet<String>,
}

impl Default for UserServerLibraryPolicy {
    fn default() -> Self {
        Self {
            allow_all_libraries: true,
            allowed_library_ids: std::collections::HashSet::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedVirtualLibrary {
    pub(crate) name: String,
    /// Accessible members report different types, so clients must not see one.
    pub(crate) mixed: bool,
    pub(crate) members: Vec<MappedMember>,
    pub(crate) catalog_scope_key: String,
}

#[derive(Debug, Clone)]
pub(crate) enum VirtualLibraryResolution {
    Unknown,
    Empty { name: String },
    Resolved(ResolvedVirtualLibrary),
}
