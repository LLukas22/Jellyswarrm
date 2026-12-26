//! Change counters that keep in-memory read caches over SQLite tables exact.
//!
//! Each domain names a group of tables. Code that writes them bumps the
//! domain once its transaction has committed. A reader takes a [`Stamp`]
//! before it queries and keeps the result only while the stamp is current, so
//! a result read before a commit can never outlive the bump that follows it.
//! The counters are process-wide: a change to one database only costs other
//! databases (in tests) a reload.
use std::{
    hash::Hash,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

pub(crate) struct Epoch(AtomicU64);

impl Epoch {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub(crate) fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// Call after the write committed, also when it may have changed nothing.
    pub(crate) fn bump(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

/// Users, client logins, API keys, backend sessions and server mappings.
pub(crate) static AUTH: Epoch = Epoch::new();
/// The server registry. Deleting a server also deletes its media mappings,
/// version memberships and library members.
pub(crate) static SERVERS: Epoch = Epoch::new();
/// Indexed and scanned items behind the admin statistics.
pub(crate) static STATISTICS: Epoch = Epoch::new();
/// Movie-version groups, members, aliases, sightings and source routes.
pub(crate) static MEDIA_VERSIONS: Epoch = Epoch::new();
/// Items that were stored apart turned out to be copies of one title.
pub(crate) static MATCHES: Epoch = Epoch::new();
/// Links between backend items and the named entries they are.
pub(crate) static NAMED_ENTRIES: Epoch = Epoch::new();
/// Configured assignments and automatic definitions, independent of viewer inventories.
pub(crate) static LIBRARY_GROUPS: Epoch = Epoch::new();
/// Library groups, their members, discovered libraries and viewer inventories.
pub(crate) static LIBRARIES: Epoch = Epoch::new();

/// The state of some domains at one moment. Counters only grow, so their sum
/// changes whenever any of them does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Stamp(u64);

pub(crate) fn stamp(domains: &[&Epoch]) -> Stamp {
    Stamp(domains.iter().map(|domain| domain.current()).sum())
}

/// A bounded cache whose entries are valid while their domains are unchanged.
pub(crate) struct EpochCache<K, V> {
    domains: &'static [&'static Epoch],
    entries: moka::sync::Cache<K, (Stamp, V)>,
}

impl<K, V> std::fmt::Debug for EpochCache<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochCache")
            .field("entries", &self.entries.entry_count())
            .finish()
    }
}

impl<K, V> Clone for EpochCache<K, V> {
    fn clone(&self) -> Self {
        Self {
            domains: self.domains,
            entries: self.entries.clone(),
        }
    }
}

impl<K, V> EpochCache<K, V>
where
    K: Hash + Eq + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// `idle` bounds only memory; correctness comes from the domains.
    pub(crate) fn new(domains: &'static [&'static Epoch], capacity: u64, idle: Duration) -> Self {
        Self {
            domains,
            entries: moka::sync::Cache::builder()
                .max_capacity(capacity)
                .time_to_idle(idle)
                .build(),
        }
    }

    /// Sample before reading the database for an [`Self::insert`].
    pub(crate) fn stamp(&self) -> Stamp {
        stamp(self.domains)
    }

    pub(crate) fn get(&self, key: &K) -> Option<V> {
        let (stamp, value) = self.entries.get(key)?;
        (stamp == self.stamp()).then_some(value)
    }

    pub(crate) fn insert(&self, key: K, stamp: Stamp, value: V) {
        if stamp == self.stamp() {
            self.entries.insert(key, (stamp, value));
        }
    }

    /// The cached value, or `load`'s, kept when no domain changed meanwhile.
    pub(crate) async fn get_or_load<E, F>(&self, key: K, load: F) -> Result<V, E>
    where
        F: std::future::Future<Output = Result<V, E>>,
    {
        if let Some(value) = self.get(&key) {
            return Ok(value);
        }
        let stamp = self.stamp();
        let value = load.await?;
        self.insert(key, stamp, value.clone());
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST: Epoch = Epoch::new();
    const DOMAINS: &[&Epoch] = &[&TEST];

    #[tokio::test]
    async fn results_read_before_a_change_are_not_kept() {
        let cache = EpochCache::<u8, u8>::new(DOMAINS, 10, Duration::from_secs(60));
        assert_eq!(cache.get_or_load(1, async { Ok::<_, ()>(1) }).await, Ok(1));
        assert_eq!(cache.get_or_load(1, async { Ok::<_, ()>(2) }).await, Ok(1));
        TEST.bump();
        assert_eq!(cache.get(&1), None);
        // A load that overlaps a commit is used once but not cached.
        let loaded = cache
            .get_or_load(1, async {
                TEST.bump();
                Ok::<_, ()>(3)
            })
            .await;
        assert_eq!(loaded, Ok(3));
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.get_or_load(1, async { Ok::<_, ()>(4) }).await, Ok(4));
        assert_eq!(cache.get(&1), Some(4));
    }
}
