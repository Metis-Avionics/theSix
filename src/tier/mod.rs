#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TierId {
    L0,
    L1,
    L2,
    L3,
    L4,
    L5,
    /// Authority. Not a cache rung: it is never blind-written and never
    /// invalidated. Writes reach it through the owning repository, which then
    /// invalidates downward.
    L6,
}

impl TierId {
    /// Every rung, in ladder order. `capabilities()` iterates this so a new
    /// rung cannot be forgotten by a hand-written list.
    pub const ALL: [TierId; 7] = [
        TierId::L0,
        TierId::L1,
        TierId::L2,
        TierId::L3,
        TierId::L4,
        TierId::L5,
        TierId::L6,
    ];

    pub const fn as_usize(&self) -> usize {
        match self {
            TierId::L0 => 0,
            TierId::L1 => 1,
            TierId::L2 => 2,
            TierId::L3 => 3,
            TierId::L4 => 4,
            TierId::L5 => 5,
            TierId::L6 => 6,
        }
    }

    pub const fn from_usize(idx: usize) -> Option<Self> {
        match idx {
            0 => Some(TierId::L0),
            1 => Some(TierId::L1),
            2 => Some(TierId::L2),
            3 => Some(TierId::L3),
            4 => Some(TierId::L4),
            5 => Some(TierId::L5),
            6 => Some(TierId::L6),
            _ => None,
        }
    }

    /// Whether this rung participates in the cache ladder.
    ///
    /// The authority rung is not a rung. Policy selection, promotion, demotion
    /// and the fail-open fallback all ask this rather than comparing against a
    /// literal, so adding a rung above the authority cannot silently widen any
    /// scan.
    #[must_use]
    pub const fn is_cache_rung(self) -> bool {
        self.as_usize() <= LAST_CACHE_RUNG_INDEX
    }

    /// Whether this rung is the configured authority.
    ///
    /// Reads the same constant the contract's `[authority.l6]` names — the
    /// *default* configuration, in which L6 is authority. It cannot know a
    /// runtime promotion: a manager configured with L5 as authority must use
    /// [`Self::is_authority_rung_for`] with its own configured rung, and
    /// [`Self::is_authority_candidate`] for the admission check. The
    /// distinction matters because the previous code compared against
    /// `TierId::L6` in three places by two different mechanisms, one of which
    /// indexed the caller's tier vector and so misfired on a reordered vec.
    #[must_use]
    pub const fn is_authority_rung(self) -> bool {
        self.as_usize() == AUTHORITY_RUNG_INDEX
    }

    /// Whether this rung may be configured as authority at all.
    ///
    /// Only L5 (promoted, when Postgres is not needed) and L6 (the default)
    /// are candidates. A cache rung can never be authority: making one so is
    /// how a fallback ends up serving as the system of record.
    #[must_use]
    pub const fn is_authority_candidate(self) -> bool {
        matches!(self, TierId::L5 | TierId::L6)
    }

    /// Whether this rung is the authority rung *under a given configuration*.
    ///
    /// The runtime form of [`Self::is_authority_rung`]: pass the authority
    /// rung the manager (or control plane) was configured with, not the
    /// default. When L5 is promoted, L5 — not L6 — is authority, and L6 is
    /// simply unbound.
    #[must_use]
    pub const fn is_authority_rung_for(self, authority: TierId) -> bool {
        self.as_usize() == authority.as_usize()
    }

    /// Whether this rung is a cache rung under a given ladder bound.
    ///
    /// The runtime form of [`Self::is_cache_rung`]: when L5 is authority
    /// the bound is L4, so L5 is no longer a cache rung even though the
    /// default bound would include it.
    #[must_use]
    pub const fn is_cache_rung_under(self, last_cache: TierId) -> bool {
        self.as_usize() <= last_cache.as_usize()
    }

    /// The last cache rung for an authority configuration: the rung directly
    /// below the authority rung. L6 authority → L5; L5 authority → L4.
    #[must_use]
    pub const fn last_cache_for(authority: TierId) -> TierId {
        match authority.as_usize() {
            0 => TierId::L0,
            n => match Self::from_usize(n - 1) {
                Some(tier) => tier,
                None => TierId::L5,
            },
        }
    }

    /// The discriminant, for storage in a fixed-size record.
    ///
    /// The control plane stores rung ids as `u8` so a commit intent stays
    /// allocation-free and `Copy`; that is only safe if the mapping is total.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.as_usize() as u8
    }

    /// Inverse of [`Self::as_u8`]. Returns `None` for a byte that is not a rung.
    #[must_use]
    pub const fn from_index(index: u8) -> Option<Self> {
        if (index as usize) < 7 {
            Self::from_usize(index as usize)
        } else {
            None
        }
    }

    /// Parse the `"L3"` spelling used by `TierId::Display` and by the contract.
    ///
    /// Exists so the contract's `last_cache_rung = "L5"` can be checked against
    /// the code's `LAST_CACHE_TIER` rather than being a second, unverified
    /// spelling of the same bound.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        // Exact spelling only: "L03"/"L+3" are not rung names.
        match s {
            "L0" => Some(TierId::L0),
            "L1" => Some(TierId::L1),
            "L2" => Some(TierId::L2),
            "L3" => Some(TierId::L3),
            "L4" => Some(TierId::L4),
            "L5" => Some(TierId::L5),
            "L6" => Some(TierId::L6),
            _ => None,
        }
    }
}

impl std::fmt::Display for TierId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TierId::L0 => write!(f, "L0"),
            TierId::L1 => write!(f, "L1"),
            TierId::L2 => write!(f, "L2"),
            TierId::L3 => write!(f, "L3"),
            TierId::L4 => write!(f, "L4"),
            TierId::L5 => write!(f, "L5"),
            TierId::L6 => write!(f, "L6"),
        }
    }
}

/// Index of the last rung in the cache ladder. Mirrors
/// [`crate::policy::LAST_CACHE_TIER`]; the contract gate asserts the two agree.
pub const LAST_CACHE_RUNG_INDEX: usize = 5;

/// Index of the authority rung.
pub const AUTHORITY_RUNG_INDEX: usize = 6;

#[derive(Debug)]
pub struct TierRegistry {
    tiers: Vec<TierId>,
    health: Vec<std::sync::RwLock<TierHealth>>,
}

impl TierRegistry {
    pub fn new() -> Self {
        // Fixed tier set; no fallible operation, so no unwrap is needed.
        let tiers: Vec<TierId> = vec![
            TierId::L0,
            TierId::L1,
            TierId::L2,
            TierId::L3,
            TierId::L4,
            TierId::L5,
            TierId::L6,
        ];
        // One health slot per tier. Sized from the tier list rather than a
        // literal so adding a rung cannot desynchronise the two.
        let health = (0..tiers.len())
            .map(|_| std::sync::RwLock::new(TierHealth::default()))
            .collect();
        TierRegistry { tiers, health }
    }

    pub fn all(&self) -> &[TierId] {
        &self.tiers
    }

    pub fn len(&self) -> usize {
        self.tiers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tiers.is_empty()
    }

    pub fn tier_health(&self, tier: TierId) -> TierHealth {
        self.health[tier.as_usize()]
            .read()
            .map_or_else(|_| TierHealth::poisoned(), |h| h.clone())
    }

    /// Record a failure against a tier; increments the consecutive-failure
    /// counter and degrades the health score. Used by the circuit breaker.
    pub fn fail(&self, tier: TierId) {
        if let Ok(mut h) = self.health[tier.as_usize()].write() {
            h.consecutive_failures += 1;
            h.last_failure_timestamp = Some(std::time::SystemTime::now());
            h.health_score = (h.health_score - 0.1).max(0.0);
        }
    }

    /// Reset a tier's health after a successful operation.
    pub fn recover(&self, tier: TierId) {
        if let Ok(mut h) = self.health[tier.as_usize()].write() {
            h.consecutive_failures = 0;
            h.health_score = 1.0;
            h.last_failure_timestamp = None;
        }
    }

    pub fn is_circuit_open(&self, tier: TierId) -> bool {
        self.health[tier.as_usize()]
            .read()
            .map_or(true, |h| h.is_circuit_open())
    }

    pub fn try_fallback_tier(&self, exclude: TierId) -> Option<TierId> {
        for &tier in &self.tiers {
            // Never offer the authority rung as a fallback.
            if tier == exclude || !tier.is_cache_rung() {
                continue;
            }
            if !self.is_circuit_open(tier) {
                return Some(tier);
            }
        }
        None
    }
}

impl Default for TierRegistry {
    fn default() -> Self {
        Self::new()
    }
}

pub mod fixed_tier_stub;
pub mod hot_rung;
pub mod l0;
pub mod l1;
pub mod l2;
pub mod l3;
pub mod l4;
pub mod l5;
pub mod sharded_stub;
pub mod test;

pub mod backends;

#[path = "trait.rs"]
pub mod tier_trait;

pub use hot_rung::HotRungTier;
pub use tier_trait::{BackendKind, CacheTier, TierHealth};

#[cfg(test)]
mod failopen_tests {
    use super::*;

    #[test]
    fn failopen_registry_fallback_never_offers_authority() {
        let reg = TierRegistry::new();
        for exclude in TierId::ALL {
            assert_ne!(reg.try_fallback_tier(exclude), Some(TierId::L6));
        }
        assert_eq!(TierId::parse("L03"), None);
        assert_eq!(TierId::parse("L+3"), None);
        assert_eq!(TierId::parse("L3"), Some(TierId::L3));
    }
}
