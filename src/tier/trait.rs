use std::time::Duration;

use crate::error::CacheError;
use crate::key::KeyRef;
use crate::tier::TierId;

/// What a tier is actually bound to.
///
/// This type exists because "which backend is this?" previously had no answer.
/// A consumer could only find out by issuing an operation and receiving
/// `TierUnavailable`, which is indistinguishable between *not compiled in*,
/// *bound but down*, and *never implemented*. Those three demand different
/// responses — change the build, retry, or stop asking — and collapsing them
/// into one error is what led a downstream project to rule the whole crate
/// unusable.
///
/// A variant existing here does not mean an implementation exists. See
/// [`BackendKind::is_implemented`]. For what a given rung can be relied on,
/// see [`crate::capability::TierCapability`], which is richer than this enum
/// because durability, sharing and authority are not mutually exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    /// A real in-memory tier (L0-L2), doing its declared job.
    InMemory,
    /// L1's bounded least-recently-used tier.
    Lru,
    /// A working stand-in standing in for a richer tier. Not durable, not shared.
    InMemoryFallback,
    Moka,
    Redis,
    Sled,
    RocksDb,
    Postgres,
    Neo4j,
    Helix,
    Oxigraph,
    Origin,
    /// Test-only tier whose health is driven by the test.
    Test,
    /// The tier refused every operation in 0.2.x and refused nothing else.
    Unavailable,
}

impl BackendKind {
    /// Whether code for this backend exists anywhere in this crate.
    ///
    /// This replaces the old `is_native()`, which answered `true` for `Moka`,
    /// `RocksDb`, `Postgres`, `Neo4j` and `Helix` — backends the crate did not
    /// contain at the time. `Moka`, `Postgres` and `Helix` have since gained
    /// real, feature-gated implementations; `RocksDb` and `Neo4j` still have
    /// none, so a consumer reading `true` for them would still be lied to.
    ///
    /// This answers "is there code", not "is it bound right now": a
    /// feature-gated backend reports `true` here whether or not its feature is
    /// enabled. For what a *particular* manager actually has bound, ask
    /// [`crate::capability::TierCapability`], which comes from the tier instance
    /// and therefore cannot claim a feature that is not compiled in.
    #[must_use]
    pub const fn is_implemented(&self) -> bool {
        matches!(
            self,
            Self::InMemory
                | Self::Lru
                | Self::InMemoryFallback
                | Self::Moka
                | Self::Redis
                | Self::Sled
                | Self::Postgres
                | Self::Helix
                | Self::Oxigraph
                | Self::Origin
                | Self::Test
        )
    }

    /// Whether values written through this backend reach a store that outlives
    /// the process, according to the backend's own design.
    ///
    /// This describes the backend, not what this crate has verified. For the
    /// evidence question see `DurabilityClass`.
    #[must_use]
    pub const fn is_persistent_by_design(&self) -> bool {
        matches!(self, Self::Sled | Self::RocksDb | Self::Postgres)
    }

    /// Whether the store is reachable from more than one process, by design.
    #[must_use]
    pub const fn is_shared_by_design(&self) -> bool {
        matches!(
            self,
            Self::Redis | Self::Postgres | Self::Neo4j | Self::Helix | Self::Origin
        )
    }
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::InMemory => "in-memory",
            Self::Lru => "lru",
            Self::InMemoryFallback => "in-memory-fallback",
            Self::Moka => "moka",
            Self::Redis => "redis",
            Self::Sled => "sled",
            Self::RocksDb => "rocksdb",
            Self::Postgres => "postgres",
            Self::Neo4j => "neo4j",
            Self::Helix => "helix",
            Self::Oxigraph => "oxigraph",
            Self::Origin => "origin",
            Self::Test => "test",
            Self::Unavailable => "unavailable",
        };
        f.write_str(s)
    }
}

/// The data plane: a tier stores and retrieves values. It decides nothing.
///
/// Routing, authorization, single-flight ownership, generation and health live
/// in the control plane (`Cachelito`), which stays synchronous. A tier must
/// therefore never hold entry state, generation counters or population
/// ownership — if a backend needs those, it is doing the control plane's job.
///
/// # Why these methods are `async`
///
/// Real backends are I/O: `Redis`, `Postgres`, `Neo4j`, `HelixDB`, `RocksDB` and `Oxigraph`
/// all block or await. Before 1.0 this trait was synchronous, so those backends
/// could only be reached by blocking inside a sync method — which deadlocks
/// whenever the caller is already on a runtime thread. `CacheManager`'s own
/// methods were already `async`, so this trait was the last synchronous edge in
/// the data path.
///
/// Making the trait `async` is necessary but not sufficient: an `async fn` that
/// calls a blocking syscall still blocks the reactor thread it is running on. A
/// backend that does real I/O must additionally declare
/// [`CapabilityFlags::BLOCKING_IO`](crate::capability::CapabilityFlags::BLOCKING_IO)
/// or move the work to `spawn_blocking`, and a consumer needs to be able to tell
/// which it is.
///
/// The control plane stays sync deliberately: `Cachelito` is a pre-allocated
/// sharded slot map (no `DashMap`, TETANUS Rule 3) whose `acquire()` returns an
/// owned `ControlSnapshot`. Because the snapshot is owned, no shard guard is
/// ever held across an `.await`. The `concurrency` and `loom` test layers assert
/// that property rather than trusting it, since async-ing the tiers made it
/// load-bearing.
///
/// `#[async_trait]` rather than native `async fn in trait`: this trait is used
/// as `Arc<dyn CacheTier<V>>`, and native AFIT is not dyn-compatible.
#[async_trait::async_trait]
pub trait CacheTier<V>: Send + Sync {
    fn name(&self) -> String;

    /// What this tier is bound to. Required as of 1.0: a tier that cannot say
    /// what it is cannot be reported on, which is the whole point.
    fn backend(&self) -> BackendKind;

    /// What this tier can be relied on for, right now.
    ///
    /// The default is deliberately pessimistic: it reports `Unavailable` and
    /// claims nothing. A tier that can do better must say so, because a
    /// silently-optimistic default is the misreporting this surface exists to
    /// prevent — and every in-tree tier overrides it.
    fn capability(&self) -> crate::capability::TierCapability {
        crate::capability::TierCapability::new(
            self.backend(),
            crate::capability::CapabilityFlags::EMPTY,
            crate::capability::OperationalState::Unavailable,
            crate::capability::DurabilityClass::Volatile,
        )
    }

    /// Nominate one stored entry as an eviction candidate, if this tier has any.
    ///
    /// A tier **nominates**; it never decides. The default is `None`: a tier
    /// that does not implement eviction says so, rather than the manager
    /// assuming a victim exists. Overriders must be deterministic -- a
    /// nondeterministic policy makes eviction untestable, and this crate holds
    /// its tiers to provable behaviour.
    ///
    /// The returned address is the control-plane address of the entry, not the
    /// key. A tier cannot return the key: retaining key material is exactly
    /// what the confidentiality invariant forbids.
    fn eviction_candidate(&self) -> Option<crate::integrity::KeyAddress> {
        None
    }

    /// How many slots this tier can hold, when it tracks a fixed capacity.
    ///
    /// The default is `None`: a tier without capacity accounting says so, rather
    /// than a maintenance loop inferring pressure from `None`. Same shape as
    /// [`Self::capability`]'s pessimistic default — a tier that can answer
    /// honestly must override this — and the same rule applies: reporting a
    /// capacity that does not exist is the misreporting this surface exists to
    /// prevent.
    ///
    /// `Some(n)` claims fixed slots, not bytes: a backend with an unbounded or
    /// externally-managed ceiling (redis, sled) reports `None` even when it is
    /// configured with one elsewhere, because the tier cannot see that.
    fn capacity(&self) -> Option<usize> {
        None
    }

    /// Remove the slot at `address`, but **only if it still holds that
    /// address**.
    ///
    /// The conditionality is the whole point. The control plane reserves an
    /// eviction by advancing the entry's generation, but between that and this
    /// await the slot may have been refilled. An unconditional remove would
    /// then delete a *newer* value that the control plane has already
    /// committed, which is the silent-stale defect this pairing exists to
    /// prevent. Returning `false` when the address moved is the safe answer:
    /// the reserved value is already invalidated by the generation bump.
    ///
    /// Default `Ok(false)`, consistent with `eviction_candidate`.
    fn remove_if_address(&self, address: crate::integrity::KeyAddress) -> Result<bool, CacheError> {
        let _ = address;
        Ok(false)
    }

    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError>;

    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<Duration>,
    ) -> Result<(), CacheError>;

    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError>;

    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError>;

    fn health(&self) -> TierHealth;

    fn tier_id(&self) -> TierId;
}

#[derive(Debug, Clone)]
pub struct TierHealth {
    pub consecutive_failures: u64,
    pub last_failure_timestamp: Option<std::time::SystemTime>,
    pub health_score: f64,
    /// Remaining capacity signal in the range `0.0..=1.0` (1.0 = fully free).
    /// Tiers that do not track capacity leave this at the default.
    pub availability: f64,
}

impl Default for TierHealth {
    fn default() -> Self {
        TierHealth {
            consecutive_failures: 0,
            last_failure_timestamp: None,
            health_score: 1.0,
            availability: 1.0,
        }
    }
}

impl TierHealth {
    /// Health reported when the health lock itself is poisoned: maximally
    /// unhealthy, never the healthy default. A poisoned lock masking itself
    /// as `TierHealth::default()` is fail-open circuit-breaker reporting.
    #[must_use]
    pub fn poisoned() -> Self {
        TierHealth {
            consecutive_failures: u64::MAX,
            last_failure_timestamp: None,
            health_score: 0.0,
            availability: 0.0,
        }
    }

    pub fn healthy(&self) -> bool {
        self.consecutive_failures == 0
    }

    pub fn is_circuit_open(&self) -> bool {
        self.consecutive_failures >= 5
    }
}
