//! The `CacheTier` trait — the data plane — plus the backend taxonomy and the
//! health record shared by every tier.
//!
//! Tier implementations decide nothing (see [`CacheTier`]); this module is the
//! interface they satisfy and the reporting types the control plane reads.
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
    /// A working stand-in standing in for a richer tier. Not durable, not shared.
    InMemoryFallback,
    /// The `moka` concurrent cache library (no in-tree binding).
    Moka,
    /// Redis (or Valkey), a shared remote store — the L3 wire protocol.
    Redis,
    /// Sled, an embedded host-local durable store (L4).
    Sled,
    /// `RocksDB`, a host-local durable store (no in-tree binding).
    RocksDb,
    /// PostgreSQL as a shared persisted store (no in-tree binding).
    Postgres,
    /// Neo4j as a graph-backed store (no in-tree binding).
    Neo4j,
    /// `HelixDB` as a graph-backed store (no in-tree binding).
    Helix,
    /// Oxigraph, an RDF/SPARQL quad store used for the search tier (L5).
    Oxigraph,
    /// The authoritative backing source itself (L5/L6 territory), the last
    /// rung a miss can fall to.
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
    /// `RocksDb`, `Postgres`, `Neo4j` and `Helix` — five backends the crate does
    /// not contain. A consumer reading `is_native() == true` for Postgres was
    /// told a store was durable and shared when nothing was even compiled in.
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
                | Self::InMemoryFallback
                | Self::Redis
                | Self::Sled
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
    /// A stable, human-readable tier name for logs and telemetry.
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

    /// Reads a value. `Ok(None)` is a miss at this rung, not an error; the
    /// control plane has already decided this rung is worth querying.
    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError>;

    /// Writes a value with an optional backend-side TTL.
    ///
    /// Implementations should treat the TTL as the backend can honour it; the
    /// control plane records staleness independently.
    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<Duration>,
    ) -> Result<(), CacheError>;

    /// Deletes a value. Deleting an absent key is `Ok(())` — idempotent.
    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError>;

    /// Whether a value is present. Cheap membership check; never returns
    /// content.
    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError>;

    /// The tier's own view of its health, consumed by the registry and the
    /// policy's fail-open/fail-closed decisions.
    fn health(&self) -> TierHealth;

    /// Which rung in the L0-L6 topology this tier reports itself as.
    ///
    /// The rung number does not imply authority; that is configured and
    /// reported separately (see [`crate::capability`]).
    fn tier_id(&self) -> TierId;
}

/// The health signals a tier reports about itself.
///
/// Read-only observations: the registry aggregates them and the policy reacts,
/// but a tier never promotes or demotes itself.
#[derive(Debug, Clone)]
pub struct TierHealth {
    /// Failures in a row; reset by any success. Five in a row opens the
    /// circuit (see `is_circuit_open`).
    pub consecutive_failures: u64,
    /// When the most recent failure was observed, for decay policies.
    pub last_failure_timestamp: Option<std::time::SystemTime>,
    /// Score in the range `0.0..=1.0` (1.0 = fully healthy).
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
    /// Whether no failure has been recorded since the last success.
    pub fn healthy(&self) -> bool {
        self.consecutive_failures == 0
    }

    /// Whether consecutive failures have reached the circuit threshold (5).
    /// An open circuit tells the ladder fall-backs to skip this rung.
    pub fn is_circuit_open(&self) -> bool {
        self.consecutive_failures >= 5
    }
}
