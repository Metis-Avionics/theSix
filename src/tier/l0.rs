//! The L0 rung: process-local, request-facing, volatile in-memory tier.
//!
//! A sharded in-memory stub reporting `BackendKind::InMemory`; the rung
//! topology and its position are the only differences between the L0-L2 stubs.
use crate::integrity::IntegrityCheck;
use crate::tier::TierId;
use crate::tier::sharded_stub::ShardedTierStub;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// The L0 rung implementation, backed by [`ShardedTierStub`].
#[derive(Debug)]
pub struct L0Stub<V> {
    inner: ShardedTierStub<V>,
}

impl<V> L0Stub<V> {
    /// Builds an L0 rung with the stub's default shard count.
    pub fn new() -> Self {
        L0Stub {
            inner: ShardedTierStub::new(),
        }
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
