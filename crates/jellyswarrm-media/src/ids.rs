//! Typed identifiers. Opaque Jellyfin IDs are not validated: they may be
//! non-UUID strings. Deliberately no `Deref`, `AsRef<str>`, or cross-namespace
//! conversions: leaving a namespace requires an explicit wire/storage-boundary decision.
use serde::{Deserialize, Serialize};

/// Backend server identifier with transparent wire representation.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ServerId(i64);

impl ServerId {
    pub fn new(value: i64) -> Self {
        Self(value)
    }

    pub fn as_i64(self) -> i64 {
        self.0
    }
}

impl From<i64> for ServerId {
    fn from(value: i64) -> Self {
        Self::new(value)
    }
}

impl std::fmt::Display for ServerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Media identifier in the proxy's own namespace, as clients see it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VirtualItemId(String);

impl VirtualItemId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Storage lookups and session bindings compare the canonical form.
    pub fn normalized(&self) -> Self {
        Self(normalize_media_id(&self.0))
    }

    /// Leaves the namespace at a wire or JSON boundary without copying.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<String> for VirtualItemId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for VirtualItemId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Canonical form of an opaque media ID: UUIDs become lowercase and undashed;
/// anything else is preserved exactly.
pub fn normalize_media_id(value: &str) -> String {
    match uuid::Uuid::parse_str(value) {
        Ok(id) => id.simple().to_string(),
        Err(_) => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_ids_normalize_uuids_and_preserve_opaque_values() {
        let dashed = VirtualItemId::from("550E8400-E29B-41D4-A716-446655440000");
        assert_eq!(
            dashed.normalized().as_str(),
            "550e8400e29b41d4a716446655440000"
        );
        // Normalization is explicit: construction keeps the wire form verbatim.
        assert_eq!(dashed.as_str(), "550E8400-E29B-41D4-A716-446655440000");
        for opaque in ["", "Opaque-Item", "not-a-valid-uuid"] {
            assert_eq!(VirtualItemId::from(opaque).normalized().as_str(), opaque);
        }
    }
}
