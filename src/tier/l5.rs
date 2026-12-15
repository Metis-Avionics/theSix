//! The L5 rung: the long-lived shared/search tier, capped by the ladder bound
//! ([`crate::policy::LAST_CACHE_TIER`]) so the authority above it is unselectable.
use crate::error::CacheError;
use crate::integrity::IntegrityCheck;
use crate::key::KeyRef;
use crate::tier::TierId;
use crate::tier::sharded_stub::ShardedTierStub;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// A working stand-in for the origin tier.
///
/// In 0.2.x this type refused every operation with
/// `Err(CacheError::TierUnavailable)`, which made a default six-rung manager
/// permanently fail on its upper three rungs. It now stores values in a
/// `FixedTierStub` like `L0Stub`, so the ladder functions out of the box.
///
/// It reports `BackendKind::InMemoryFallback` rather than claiming the tier's
/// real backend, and that is the whole point: it keeps reads and writes working
/// while being explicit that this rung is process-local and not the shared or
/// durable store the tier nominally is. Silently promoting a fallback to
/// "distributed" is how a consumer ends up relying on cross-process sharing it
/// does not have.
#[derive(Debug)]
pub struct L5Stub<V> {
    inner: ShardedTierStub<V>,
}

impl<V> L5Stub<V> {
    /// Create the stub with default capacity.
    ///
    /// # Panics
    ///
    /// Panics only if the process cannot allocate the fixed-capacity pool at
    /// startup (allocation failure or zero default capacity). This is the
    /// TETANUS-sanctioned init-time failure mode: construction is infallible for
    /// valid configurations and only ever fails before any data-plane work.
    /// Use [`L5Stub::with_capacity`] for a fallible constructor.
    #[allow(clippy::expect_used)] // sanctioned init-time failure mode; see doc above
    pub fn new() -> Self {
        L5Stub {
            inner: ShardedTierStub::new(),
        }
    }

    /// Fallible constructor. Returns `Err` on zero capacity or pool failure.
    pub fn with_capacity(capacity: usize) -> Result<Self, CacheError> {
        Ok(L5Stub {
            inner: ShardedTierStub::with_shards(
                crate::tier::sharded_stub::DEFAULT_SHARDS,
                capacity,
            )?,
        })
    }
}

#[async_trait::async_trait]
impl<V: Clone + Send + Sync + 'static + IntegrityCheck> CacheTier<V> for L5Stub<V> {
    fn name(&self) -> String {
        "L5-in-memory-fallback".into()
    }

    fn backend(&self) -> BackendKind {
        BackendKind::InMemoryFallback
    }

    fn capability(&self) -> crate::capability::TierCapability {
        // Deliberately claims neither SHARED nor PERSISTENT even for L4/L5,
        // whose nominal contracts are shared and persistent respectively. The
        // values really are process-local, so claiming otherwise would be a
        // durability lie the contract forbids.
        crate::capability::TierCapability::new(
            BackendKind::InMemoryFallback,
            crate::capability::CapabilityFlags::IN_MEMORY
                | crate::capability::CapabilityFlags::VOLATILE
                | crate::capability::CapabilityFlags::ATOMIC_WRITE_OR_ERROR,
            crate::capability::OperationalState::Healthy,
            crate::capability::DurabilityClass::Volatile,
        )
    }

    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        self.inner.get(key)
    }

    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<std::time::Duration>,
    ) -> Result<(), CacheError> {
        self.inner.set(key, value, ttl)
    }

    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError> {
        self.inner.remove(key)
    }

    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError> {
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
        // Honest: a fallback holds in-process state with a fixed capacity, so it
        // is neither shared nor durable, and it reports healthy because it is
        // genuinely usable - just not what the tier nominally promises.
        TierHealth::default()
    }

    fn tier_id(&self) -> TierId {
        TierId::L5
    }
}
