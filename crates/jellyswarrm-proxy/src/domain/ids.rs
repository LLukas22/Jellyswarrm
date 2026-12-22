//! Typed identifiers. Opaque Jellyfin IDs are not validated: they may be
//! non-UUID strings. Deliberately no `Deref`, `AsRef<str>`, or cross-namespace
//! conversions: leaving a namespace requires an explicit wire/storage-boundary decision.
use jellyswarrm_media::normalize_media_id;

macro_rules! opaque_identity {
    ($($name:ident),+ $(,)?) => { $(
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub(crate) struct $name(String);
        impl $name {
            pub(crate) fn as_str(&self) -> &str { &self.0 }
        }
        impl From<String> for $name {
            fn from(value: String) -> Self { Self(value) }
        }
        impl From<&str> for $name {
            fn from(value: &str) -> Self { Self(value.to_owned()) }
        }
    )+ };
}

opaque_identity!(
    BackendItemId,
    VirtualLiveStreamId,
    BackendLiveStreamId,
    PlaybackSessionId,
);

impl BackendItemId {
    /// Storage lookups and session bindings compare the canonical form.
    pub(crate) fn normalized(&self) -> Self {
        Self(normalize_media_id(&self.0))
    }

    /// Leaves the namespace at a wire or JSON boundary without copying.
    pub(crate) fn into_string(self) -> String {
        self.0
    }
}

/// Caller identity keeps its namespace while sharing local-user normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewerId(super::user_id::UserId);

impl ViewerId {
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl From<String> for ViewerId {
    fn from(value: String) -> Self {
        Self(value.into())
    }
}

impl From<&str> for ViewerId {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_ids_normalize_uuids_and_preserve_opaque_values() {
        let dashed = BackendItemId::from("550E8400-E29B-41D4-A716-446655440000");
        assert_eq!(
            dashed.normalized().as_str(),
            "550e8400e29b41d4a716446655440000"
        );
        // Normalization is explicit: construction keeps the wire form verbatim.
        assert_eq!(dashed.as_str(), "550E8400-E29B-41D4-A716-446655440000");
        for opaque in ["", "Opaque-Item", "not-a-valid-uuid"] {
            assert_eq!(BackendItemId::from(opaque).normalized().as_str(), opaque);
        }
    }
}
