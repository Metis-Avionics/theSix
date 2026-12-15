//! The L1 rung: process-local secondary in-memory tier for capacity.
use crate::integrity::IntegrityCheck;
use crate::tier::TierId;
use crate::tier::sharded_stub::ShardedTierStub;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// The L1 rung implementation, backed by [`ShardedTierStub`].
#[derive(Debug)]
pub struct L1Stub<V> {
    inner: ShardedTierStub<V>,
}

impl<V> L1Stub<V> {
    /// Builds an L1 rung with the stub's default shard count.
    pub fn new() -> Self {
        L1Stub {
            inner: ShardedTierStub::new(),
        }
    }
}

#[async_trait::async_trait]
impl<V: Clone + Send + Sync + 'static + IntegrityCheck> CacheTier<V> for L1Stub<V> {
    fn name(&self) -> String {
        "L1-hot-local".into()
    }

    fn backend(&self) -> BackendKind {
        BackendKind::InMemory
    }

    fn capability(&self) -> crate::capability::TierCapability {
        crate::capability::TierCapability::new(
            BackendKind::InMemory,
            crate::capability::CapabilityFlags::IN_MEMORY
                | crate::capability::CapabilityFlags::VOLATILE
                | crate::capability::CapabilityFlags::ATOMIC_WRITE_OR_ERROR,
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
        TierId::L1
    }
}
