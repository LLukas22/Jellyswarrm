//! Virtual library records, assignment errors, grouping modes, and access-scoped resolution results.

use crate::{domain::ids::ServerId, media::storage::MappedMember};

pub(crate) const MIXED_COLLECTION_TYPE: &str = "mixed";

pub(crate) fn is_video_or_mixed_collection_type(collection_type: &str) -> bool {
    matches!(
        collection_type.trim().to_ascii_lowercase().as_str(),
        "" | "movies" | "tvshows" | MIXED_COLLECTION_TYPE
    )
}

pub(crate) fn collection_types_compatible(group_type: Option<&str>, library_type: &str) -> bool {
    let library_type = library_type.trim().to_ascii_lowercase();
    let Some(group_type) = group_type
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
    else {
        return true;
    };
    (!library_type.is_empty() && group_type == library_type)
        || (is_video_or_mixed_collection_type(&group_type)
            && is_video_or_mixed_collection_type(&library_type))
}

pub(crate) fn effective_group_collection_type<'a>(
    types: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    let mut distinct = Vec::new();
    let mut saw_any = false;
    let mut saw_mixed_or_untyped = false;

    for ty in types {
        saw_any = true;
        let Some(trimmed) = ty.map(str::trim).filter(|s| !s.is_empty()) else {
            saw_mixed_or_untyped = true;
            continue;
        };
        let normalized = trimmed.to_ascii_lowercase();
        if normalized == MIXED_COLLECTION_TYPE {
            saw_mixed_or_untyped = true;
            continue;
        }
        if !distinct.contains(&normalized) {
            distinct.push(normalized);
        }
    }

    if !saw_any {
        None
    } else if saw_mixed_or_untyped || distinct.len() > 1 {
        Some(MIXED_COLLECTION_TYPE.to_string())
    } else {
        distinct.into_iter().next()
    }
}

pub(crate) fn display_collection_type<'a>(
    types: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    effective_group_collection_type(types)
        .filter(|ty| !ty.eq_ignore_ascii_case(MIXED_COLLECTION_TYPE))
}

pub(crate) fn merged_group_collection_type(current: Option<&str>, added: &str) -> Option<String> {
    let current = current.map(str::trim).filter(|s| !s.is_empty());
    if let Some(current) = current {
        effective_group_collection_type([Some(current), Some(added)])
    } else {
        effective_group_collection_type([Some(added)])
    }
}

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
    pub(crate) collection_type: Option<String>,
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

#[derive(Debug, Clone)]
pub(crate) struct ResolvedVirtualLibrary {
    pub(crate) name: String,
    pub(crate) collection_type: Option<String>,
    pub(crate) members: Vec<MappedMember>,
    pub(crate) catalog_scope_key: String,
}

#[derive(Debug, Clone)]
pub(crate) enum VirtualLibraryResolution {
    Unknown,
    Empty { name: String },
    Resolved(ResolvedVirtualLibrary),
}
