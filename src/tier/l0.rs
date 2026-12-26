//! L0: request-local rung.
//!
//! The hottest, shortest-lived rung. "Request-local" describes its *role* in
//! the hierarchy — the first place a value lands, and the first place it is
//! looked for — not a storage mechanism: this tier is a fixed-capacity,
//! sharded in-memory table shared by the manager that owns it, not
//! thread-local storage. True per-request scoping belongs to the caller (a
//! short TTL, or a manager whose lifetime is the request); claiming this
//! table were request-scoped would be a lie about who can see its entries.
//!
//! What distinguishes L0 from L1/L2 is the absence of a replacement policy:
//! no LRU, no admission control, just a bounded table whose eviction
//! candidate is a rotating cursor. A value that survives here does so
//! because nothing pushed it out, not because it proved itself hot —
//! proving hotness is L1's (recency) and L2's (admission) job.

use crate::error::CacheError;
use crate::integrity::IntegrityCheck;
use crate::tier::TierId;
use crate::tier::sharded_stub::ShardedTierStub;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

#[derive(Debug)]
pub struct L0Stub<V> {
    inner: ShardedTierStub<V>,
}

impl<V> L0Stub<V> {
    pub fn new() -> Self {
        L0Stub {
            inner: ShardedTierStub::new(),
        }
    }

    /// Fallible constructor with an explicit per-shard capacity.
    ///
    /// Total capacity is `DEFAULT_SHARDS * capacity_per_shard`. Returns
    /// `Err(CacheError::ConfigurationError)` on zero capacity or pool
    /// failure, matching [`L3Stub::with_capacity`](crate::tier::l3::L3Stub::with_capacity).
    pub fn with_capacity(capacity_per_shard: usize) -> Result<Self, CacheError> {
        Ok(L0Stub {
            inner: ShardedTierStub::with_shards(
                crate::tier::sharded_stub::DEFAULT_SHARDS,
                capacity_per_shard,
            )?,
        })
    }
}

#[async_trait::async_trait]
impl<V: Clone + Send + Sync + 'static + IntegrityCheck> CacheTier<V> for L0Stub<V> {
    fn name(&self) -> String {
        "L0-request-local".into()
    }

    fn backend(&self) -> BackendKind {
        BackendKind::InMemory
    }

    fn capability(&self) -> crate::capability::TierCapability {
        crate::capability::TierCapability::new(
            BackendKind::InMemory,
            crate::capability::CapabilityFlags::IN_MEMORY
                | crate::capability::CapabilityFlags::VOLATILE,
            crate::capability::OperationalState::Healthy,
            crate::capability::DurabilityClass::Volatile,
        )
    }

    async fn get(
        &self,
        key: &crate::key::KeyRef<'_>,
    ) -> Result<Option<V>, crate::error::CacheError> {
        self.inner.get(key)
    }

    async fn set(
        &self,
        key: &crate::key::KeyRef<'_>,
        value: V,
        ttl: Option<std::time::Duration>,
    ) -> Result<(), crate::error::CacheError> {
        self.inner.set(key, value, ttl)
    }

    async fn remove(&self, key: &crate::key::KeyRef<'_>) -> Result<(), crate::error::CacheError> {
        self.inner.remove(key)
    }

    async fn contains(
        &self,
        key: &crate::key::KeyRef<'_>,
    ) -> Result<bool, crate::error::CacheError> {
        self.inner.contains(key)
    }

    fn eviction_candidate(&self) -> Option<crate::integrity::KeyAddress> {
        self.inner.eviction_candidate()
    }

    fn remove_if_address(
        &self,
        address: crate::integrity::KeyAddress,
    ) -> Result<bool, crate::error::CacheError> {
        self.inner.remove_if_address(address)
    }

    /// Capacity accounting is real here: the sharded backend is pre-allocated,
    /// so its slot total is not an estimate.
    fn capacity(&self) -> Option<usize> {
        Some(self.inner.capacity())
    }

    fn health(&self) -> TierHealth {
        TierHealth::default()
    }

    fn tier_id(&self) -> TierId {
        TierId::L0
    }
}
