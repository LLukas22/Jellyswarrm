//! Typed identifiers. Opaque Jellyfin IDs are not validated: they may be
//! non-UUID strings. Deliberately no `Deref`, `AsRef<str>`, or cross-namespace
//! conversions: leaving a namespace requires an explicit wire/storage-boundary decision.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Backend server identifier with transparent wire representation.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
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

/// An item's ID as a number, for indexes that hold millions of them. Jellyfin's
/// IDs are 128 bits written in hex. Others are hashed.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ItemId(u128);

impl ItemId {
    /// Stands for a link an item does not have.
    pub const NONE: Self = Self(0);

    pub fn new(id: &str) -> Self {
        if let Ok(uuid) = uuid::Uuid::parse_str(id) {
            return Self(uuid.as_u128());
        }
        let hash = Sha256::digest(id.as_bytes());
        Self(u128::from_be_bytes(
            hash[..16].try_into().expect("the slice has 16 bytes"),
        ))
    }

    pub fn of(id: Option<&str>) -> Self {
        id.map_or(Self::NONE, Self::new)
    }
}

impl From<u128> for ItemId {
    fn from(value: u128) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for ItemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:032x}", self.0)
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
        assert_eq!(
            ItemId::new(dashed.as_str()).to_string(),
            dashed.normalized().as_str()
        );
        assert_eq!(
            ItemId::new(dashed.as_str()),
            ItemId::new(dashed.normalized().as_str())
        );
        assert_ne!(ItemId::new("Opaque"), ItemId::new("opaque"));
        // Normalization is explicit: construction keeps the wire form verbatim.
        assert_eq!(dashed.as_str(), "550E8400-E29B-41D4-A716-446655440000");
        for opaque in ["", "Opaque-Item", "not-a-valid-uuid"] {
            assert_eq!(VirtualItemId::from(opaque).normalized().as_str(), opaque);
        }
    }
}
