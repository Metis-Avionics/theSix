//! L2: local rung backed by Moka.
//!
//! L1 is a strict LRU over one table; L2 is the rung where admission starts
//! to matter. Moka is a Caffeine-inspired concurrent cache: admission is
//! controlled by `TinyLFU` (a key must prove itself worth keeping) and eviction
//! by LRU, so a scan of cold keys does not flush the hot set the way a pure
//! LRU would. That is the rung's whole reason to exist separately from L1.
//!
//! The Moka backend is behind the `moka` feature (re-added in 0.5.0 after its
//! removal in 0.2.0, when this rung was a stub). Without the feature this type
//! is the same in-memory fallback the other stubs use, and reports
//! [`BackendKind::InMemoryFallback`] rather than claiming a Moka it was not
//! built with.
//!
//! # What Moka owns, and what it does not
//!
//! Moka owns admission and eviction. This tier therefore nominates **no**
//! eviction candidate: an externally-nominated victim would be a second
//! eviction policy disagreeing with the one already running inside the
//! cache. Capacity is the configured `max_capacity`, and the control plane
//! still authorises eviction — it simply has nothing to nominate here, so a
//! saturated L2 reclaims through Moka's own eviction instead.
//!
//! Expiry is per-entry and checked here, not by Moka's cache-level TTL:
//! the control plane sets TTLs per key, and a cache-level TTL would apply
//! one deadline to every entry. An expired entry is treated as absent on
//! read and dropped on first sight (lazy expiry), exactly like L1.
//!
//! # Concurrency
//!
//! `moka::sync::Cache` is internally concurrent; no lock of this crate's is
//! held around it, and no guard is held across an `.await`.

#[cfg(feature = "moka")]
use std::time::{Duration, Instant};

use crate::error::CacheError;
#[cfg(feature = "moka")]
use crate::integrity::ContentDigest;
use crate::integrity::IntegrityCheck;
#[cfg(feature = "moka")]
use crate::key::KeyRef;
use crate::tier::TierId;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// Default bound: the same 1024 entries the fixed stub held.
pub const DEFAULT_L2_CAPACITY: usize = 1024;

#[cfg(feature = "moka")]
#[derive(Debug, Clone)]
struct Stored<V> {
    value: V,
    digest: ContentDigest,
    expiry: Option<(Instant, Duration)>,
}

#[cfg(feature = "moka")]
impl<V: IntegrityCheck> Stored<V> {
    fn new(value: V, ttl: Option<Duration>) -> Self {
        let digest = value.content_digest();
        Stored {
            value,
            digest,
            expiry: ttl.map(|t| (Instant::now(), t)),
        }
    }

    fn is_expired(&self) -> bool {
        match self.expiry {
            Some((armed, ttl)) => armed.elapsed() >= ttl,
            None => false,
        }
    }

    /// The stored value, or `Err(Corrupted)` when the digest disagrees.
    fn verified(&self) -> Result<V, CacheError>
    where
        V: Clone,
    {
        if self.value.content_digest() != self.digest {
            return Err(CacheError::Corrupted);
        }
        Ok(self.value.clone())
    }
}

/// L2: a Moka-backed local tier (or the in-memory fallback without `moka`).
///
/// `Debug` is manual: deriving it would require `V: Clone + Send + Sync` on
/// the struct itself, because `moka::sync::Cache`'s `Debug` carries those
/// bounds, and this type must stay constructible for any `V` the trait
/// accepts.
pub struct L2Stub<V> {
    #[cfg(feature = "moka")]
    cache: moka::sync::Cache<Vec<u8>, Stored<V>>,
    #[cfg(not(feature = "moka"))]
    inner: crate::tier::sharded_stub::ShardedTierStub<V>,
    capacity: usize,
}

impl<V> std::fmt::Debug for L2Stub<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L2Stub")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl<V: Clone + Send + Sync + 'static> L2Stub<V> {
    /// Create with [`DEFAULT_L2_CAPACITY`] entries.
    ///
    /// # Panics
    ///
    /// Panics only on startup allocation failure — the sanctioned init-time
    /// failure mode. Use [`L2Stub::with_capacity`] for a fallible
    /// constructor.
    #[allow(clippy::expect_used)] // sanctioned init-time failure mode; see doc above
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_L2_CAPACITY).expect("L2 init: capacity must be non-zero")
    }

    /// Fallible constructor. Returns `Err(CacheError::ConfigurationError)`
    /// when `capacity` is zero.
    pub fn with_capacity(capacity: usize) -> Result<Self, CacheError> {
        if capacity == 0 {
            return Err(CacheError::ConfigurationError);
        }
        #[cfg(feature = "moka")]
        {
            Ok(L2Stub {
                cache: moka::sync::Cache::builder()
                    .max_capacity(capacity as u64)
                    .build(),
                capacity,
            })
        }
        #[cfg(not(feature = "moka"))]
        {
            Ok(L2Stub {
                inner: crate::tier::sharded_stub::ShardedTierStub::with_shards(
                    crate::tier::sharded_stub::DEFAULT_SHARDS,
                    capacity,
                )?,
                capacity,
            })
        }
    }

    /// Backend identity: Moka when compiled in, the fallback otherwise.
    #[must_use]
    pub const fn backend_kind() -> BackendKind {
        #[cfg(feature = "moka")]
        {
            BackendKind::Moka
        }
        #[cfg(not(feature = "moka"))]
        {
            BackendKind::InMemoryFallback
        }
    }
}

#[cfg(feature = "moka")]
impl<V: Clone + Send + Sync + 'static + IntegrityCheck> L2Stub<V> {
    fn read(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        match self.cache.get(&key.0.to_vec()) {
            None => Ok(None),
            Some(stored) => {
                if stored.is_expired() {
                    self.cache.invalidate(&key.0.to_vec());
                    Ok(None)
                } else {
                    stored.verified().map(Some)
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl<V: Clone + Send + Sync + 'static + IntegrityCheck> CacheTier<V> for L2Stub<V> {
    fn name(&self) -> String {
        #[cfg(feature = "moka")]
        {
            "L2-moka".to_string()
        }
        #[cfg(not(feature = "moka"))]
        {
            "L2-in-memory-fallback".to_string()
        }
    }

    fn backend(&self) -> BackendKind {
        Self::backend_kind()
    }

    fn capability(&self) -> crate::capability::TierCapability {
        #[cfg(feature = "moka")]
        {
            // Volatile: Moka is in-process memory, however good its admission
            // policy is. Claiming persistence here would be the false
            // durability claim the contract forbids.
            crate::capability::TierCapability::new(
                BackendKind::Moka,
                crate::capability::CapabilityFlags::IN_MEMORY
                    | crate::capability::CapabilityFlags::VOLATILE
                    | crate::capability::CapabilityFlags::ATOMIC_WRITE_OR_ERROR,
                crate::capability::OperationalState::Healthy,
                crate::capability::DurabilityClass::Volatile,
            )
        }
        #[cfg(not(feature = "moka"))]
        {
            crate::capability::TierCapability::new(
                BackendKind::InMemoryFallback,
                crate::capability::CapabilityFlags::IN_MEMORY
                    | crate::capability::CapabilityFlags::VOLATILE
                    | crate::capability::CapabilityFlags::ATOMIC_WRITE_OR_ERROR,
                crate::capability::OperationalState::Healthy,
                crate::capability::DurabilityClass::Volatile,
            )
        }
    }

    async fn get(
        &self,
        key: &crate::key::KeyRef<'_>,
    ) -> Result<Option<V>, crate::error::CacheError> {
        #[cfg(feature = "moka")]
        {
            self.read(key)
        }
        #[cfg(not(feature = "moka"))]
        {
            self.inner.get(key)
        }
    }

    async fn set(
        &self,
        key: &crate::key::KeyRef<'_>,
        value: V,
        ttl: Option<std::time::Duration>,
    ) -> Result<(), crate::error::CacheError> {
        #[cfg(feature = "moka")]
        {
            // Moka's own admission may refuse a cold key under pressure;
            // that is the policy working, not a failure, so `insert` has no
            // error to report and this returns `Ok` either way.
            self.cache.insert(key.0.to_vec(), Stored::new(value, ttl));
            Ok(())
        }
        #[cfg(not(feature = "moka"))]
        {
            self.inner.set(key, value, ttl)
        }
    }

    async fn remove(&self, key: &crate::key::KeyRef<'_>) -> Result<(), crate::error::CacheError> {
        #[cfg(feature = "moka")]
        {
            self.cache.invalidate(&key.0.to_vec());
            Ok(())
        }
        #[cfg(not(feature = "moka"))]
        {
            self.inner.remove(key)
        }
    }

    async fn contains(
        &self,
        key: &crate::key::KeyRef<'_>,
    ) -> Result<bool, crate::error::CacheError> {
        #[cfg(feature = "moka")]
        {
            Ok(self.read(key)?.is_some())
        }
        #[cfg(not(feature = "moka"))]
        {
            self.inner.contains(key)
        }
    }

    /// Moka owns eviction: see the module docs. The default (`None`) is the
    /// honest nomination here, not an omission.
    #[cfg(not(feature = "moka"))]
    fn eviction_candidate(&self) -> Option<crate::integrity::KeyAddress> {
        self.inner.eviction_candidate()
    }

    #[cfg(not(feature = "moka"))]
    fn remove_if_address(
        &self,
        address: crate::integrity::KeyAddress,
    ) -> Result<bool, crate::error::CacheError> {
        self.inner.remove_if_address(address)
    }

    /// The configured bound, not an estimate.
    fn capacity(&self) -> Option<usize> {
        Some(self.capacity)
    }

    fn health(&self) -> TierHealth {
        TierHealth::default()
    }

    fn tier_id(&self) -> TierId {
        TierId::L2
    }
}

#[cfg(all(test, feature = "moka"))]
mod tests {
    use super::*;
    use crate::key::KeyRef;

    #[tokio::test]
    async fn moka_holds_and_returns_values() {
        let tier = L2Stub::<Vec<u8>>::with_capacity(16).expect("capacity 16");
        assert_eq!(tier.backend(), BackendKind::Moka);
        let key = KeyRef(b"moka-key");
        assert_eq!(tier.get(&key).await.expect("get"), None);
        tier.set(&key, b"v".to_vec(), None).await.expect("set");
        assert_eq!(tier.get(&key).await.expect("get"), Some(b"v".to_vec()));
        assert!(tier.contains(&key).await.expect("contains"));
        tier.remove(&key).await.expect("remove");
        assert_eq!(tier.get(&key).await.expect("get"), None);
    }

    #[tokio::test]
    async fn moka_bound_is_enforced() {
        // Admission is best-effort and maintenance runs asynchronously, so
        // the assertion drives maintenance explicitly rather than assuming
        // it has already run: insert well over capacity, run pending tasks,
        // and require the live count to be back at the bound.
        let tier = L2Stub::<Vec<u8>>::with_capacity(4).expect("capacity 4");
        for i in 0..32 {
            let owned = format!("k{i}");
            let key = KeyRef(owned.as_bytes());
            tier.set(&key, b"v".to_vec(), None).await.expect("set");
        }
        tier.cache.run_pending_tasks();
        assert!(
            tier.cache.entry_count() <= 4,
            "moka held {} entries against a bound of 4",
            tier.cache.entry_count()
        );
    }

    #[tokio::test]
    async fn moka_nominates_no_eviction_candidate() {
        let tier = L2Stub::<Vec<u8>>::with_capacity(4).expect("capacity 4");
        let key = KeyRef(b"k");
        tier.set(&key, b"v".to_vec(), None).await.expect("set");
        assert_eq!(tier.eviction_candidate(), None, "moka owns eviction");
    }
}
