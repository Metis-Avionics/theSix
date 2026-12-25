//! L6 is authority, not a cache rung.
//!
//! These are the two tripwires ADR-062 names for the seventh slot:
//! `put_never_writes_l6_authority` and `invalidate_skips_l6_authority`. They
//! live here rather than only in the consuming project because the rung now
//! exists upstream, and an authority rule enforced only downstream is a rule
//! one crate refactor can drop.

#![allow(dead_code)]

mod common;

use std::sync::Arc;

use thesix::{
    BackendKind, CacheContext, CacheError, CacheManager, CacheTier, Cachelito, DefaultPolicy,
    KeyRef, L0Stub, L1Stub, L2Stub, L3Stub, L4Stub, L5Stub, MemoryPool, StrictPolicy, TierHealth,
    TierId, TierRegistry,
};

use common::test_ctx;

/// A tier that records whether it was ever written or removed.
struct RecordingTier {
    id: TierId,
    writes: Arc<std::sync::atomic::AtomicUsize>,
    removes: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl<V: Clone + Send + Sync + 'static> CacheTier<V> for RecordingTier {
    fn name(&self) -> String {
        format!("{}-recording", self.id)
    }

    fn backend(&self) -> BackendKind {
        BackendKind::Test
    }
    async fn get(&self, _k: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        Ok(None)
    }
    async fn set(
        &self,
        _k: &KeyRef<'_>,
        _v: V,
        _t: Option<std::time::Duration>,
    ) -> Result<(), CacheError> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn remove(&self, _k: &KeyRef<'_>) -> Result<(), CacheError> {
        self.removes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn contains(&self, _k: &KeyRef<'_>) -> Result<bool, CacheError> {
        Ok(false)
    }
    fn health(&self) -> TierHealth {
        TierHealth::default()
    }
    fn tier_id(&self) -> TierId {
        self.id
    }
}

struct Counters {
    writes: [Arc<std::sync::atomic::AtomicUsize>; 7],
    removes: [Arc<std::sync::atomic::AtomicUsize>; 7],
}

struct Harness {
    manager: Arc<CacheManager<String, String, DefaultPolicy>>,
    counters: Counters,
}

impl Counters {
    fn new() -> Self {
        Self {
            writes: std::array::from_fn(|_| Arc::new(std::sync::atomic::AtomicUsize::new(0))),
            removes: std::array::from_fn(|_| Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        }
    }
    fn total_writes(&self) -> usize {
        self.writes
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
            .sum()
    }
    fn total_removes(&self) -> usize {
        self.removes
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
            .sum()
    }
    fn l6_writes(&self) -> usize {
        self.writes[TierId::L6.as_usize()].load(std::sync::atomic::Ordering::SeqCst)
    }
    fn l6_removes(&self) -> usize {
        self.removes[TierId::L6.as_usize()].load(std::sync::atomic::Ordering::SeqCst)
    }
    fn l5_writes(&self) -> usize {
        self.writes[TierId::L5.as_usize()].load(std::sync::atomic::Ordering::SeqCst)
    }
    fn l5_removes(&self) -> usize {
        self.removes[TierId::L5.as_usize()].load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Seven recording tiers, so every rung is observable and the tripwires below
/// have a real control: if nothing is ever written anywhere, the "L6 was not
/// written" assertion would pass for the wrong reason.
fn harness() -> Harness {
    harness_with(TierId::L6)
}

/// The same harness, with the manager's authority configured to `authority`.
/// The default manager is L6-authority; this is how the L5-promotion
/// configuration is built.
fn harness_with(authority: TierId) -> Harness {
    let counters = Counters::new();
    let tiers: Vec<Arc<dyn CacheTier<String>>> = (0..7)
        .map(|i| {
            let id = TierId::from_usize(i).expect("0..7 maps to a tier");
            Arc::new(RecordingTier {
                id,
                writes: counters.writes[i].clone(),
                removes: counters.removes[i].clone(),
            }) as Arc<dyn CacheTier<String>>
        })
        .collect();
    let pool = MemoryPool::new(1024).expect("pool");
    Harness {
        manager: Arc::new(
            CacheManager::new(
                DefaultPolicy,
                Cachelito::new(),
                TierRegistry::new(),
                tiers,
                pool,
            )
            .with_authority(authority),
        ),
        counters,
    }
}

/// A blind put never reaches L6, whatever the policy resolves to.
/// mitred: T1190, CWE-89
#[tokio::test]
async fn put_never_writes_l6_authority() {
    let h = harness();

    // Drive a range of set operations; the ladder must keep every one off L6.
    for i in 0..8 {
        let key = format!("k{i}");
        // Some may be denied by authz; either way L6 must stay untouched.
        let _ = h.manager.set(&key, "v".to_string(), &test_ctx()).await;
    }

    assert_eq!(
        h.counters.l6_writes(),
        0,
        "a set reached the authority tier: L6 must never receive a blind put"
    );
    assert!(
        h.counters.total_writes() > 0,
        "sanity: no rung recorded a write, so the L6 assertion above is vacuous"
    );
}

/// Invalidation clears cache rungs and leaves the authority alone.
/// mitred: T1190, CWE-89
#[tokio::test]
async fn invalidate_skips_l6_authority() {
    let h = harness();

    h.manager
        .set(&"doomed".to_string(), "v".to_string(), &test_ctx())
        .await
        .expect("seed must succeed");
    let removes_before = h.counters.total_removes();
    let l6_writes_before = h.counters.l6_writes();

    h.manager
        .remove(&"doomed".to_string(), &test_ctx())
        .await
        .expect("remove must succeed");

    assert_eq!(
        h.counters.l6_removes(),
        0,
        "invalidation reached the authority tier: removing the authority row deletes the record of truth"
    );
    assert_eq!(
        h.counters.l6_writes(),
        l6_writes_before,
        "invalidation wrote to the authority tier"
    );
    assert!(
        h.counters.total_removes() > removes_before,
        "sanity: no cache rung was cleared, so the L6 skip assertion is vacuous"
    );
}

/// The ladder must not offer L6 as a fallback rung even when every cache tier
/// is unavailable.
/// mitred: T1190, CWE-89
#[test]
fn ladder_never_selects_l6() {
    assert_eq!(
        thesix::policy::LAST_CACHE_TIER,
        TierId::L5,
        "the ladder bound moved: L6 is authority and must stay out of the selection path"
    );
    assert!(
        TierId::L6 > thesix::policy::LAST_CACHE_TIER,
        "L6 must sort above the ladder bound so a bounded walk cannot reach it"
    );
}

/// A manager built without an L6 must report it unbound rather than silently
/// handing back L0's data.
#[tokio::test]
async fn unbound_l6_is_reported_not_substituted() {
    testkit::proves!("engineering.silent_backend_substitution");

    // The six-tier builder used throughout the suite has no L6.
    let manager: Arc<CacheManager<String, String, DefaultPolicy>> =
        common::make_manager(DefaultPolicy);
    assert!(
        !manager.has_tier(&TierId::L6),
        "a six-tier manager must not claim L6 is bound"
    );
    assert!(manager.has_tier(&TierId::L0));
    assert!(manager.has_tier(&TierId::L5));
}

/// And the strict policy still refuses anonymous writes after the L6 change.
#[tokio::test]
async fn strict_policy_still_denies_anonymous_writes() {
    let pool = MemoryPool::new(64).expect("pool");
    let tiers: Vec<Arc<dyn CacheTier<String>>> = vec![
        Arc::new(L0Stub::new()),
        Arc::new(L1Stub::new()),
        Arc::new(L2Stub::new()),
        Arc::new(L3Stub::new()),
        Arc::new(L4Stub::new()),
        Arc::new(L5Stub::new()),
        Arc::new(RecordingTier {
            id: TierId::L6,
            writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            removes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
    ];
    let manager: CacheManager<String, String, StrictPolicy> = CacheManager::new(
        StrictPolicy,
        Cachelito::new(),
        TierRegistry::new(),
        tiers,
        pool,
    );
    let result = manager
        .set(
            &"anon".to_string(),
            "v".to_string(),
            &CacheContext::anonymous(),
        )
        .await;
    // An anonymous context fails authentication before policy is consulted, so
    // `Unauthenticated` is the expected refusal here and not `Unauthorized` -
    // authn is pre-policy. Both are refusals; the assertion accepts either so it
    // does not pin the ordering, and `strict_policy_denies_authenticated_but_unauthorized`
    // covers the authz path specifically.
    assert!(
        matches!(
            result,
            Err(CacheError::Unauthenticated | CacheError::Unauthorized | CacheError::PolicyDenied)
        ),
        "strict policy must refuse an anonymous write, got {result:?}"
    );
}

/// An *allowed* write must still not reach the authority tier.
///
/// `StrictPolicy` denies anonymous writes; it permits an authenticated principal
/// with no roles. An earlier draft of this test asserted the opposite and failed
/// with `Ok(())` - the test's premise was wrong, not the code. The invariant worth
/// pinning here is that a write the policy *does* approve still lands on a cache
/// rung, never on L6.
#[tokio::test]
async fn an_allowed_write_still_avoids_l6() {
    let counters = Counters::new();
    let tiers: Vec<Arc<dyn CacheTier<String>>> = (0..7)
        .map(|i| {
            let id = TierId::from_usize(i).expect("0..7 maps to a tier");
            Arc::new(RecordingTier {
                id,
                writes: counters.writes[i].clone(),
                removes: counters.removes[i].clone(),
            }) as Arc<dyn CacheTier<String>>
        })
        .collect();
    let pool = MemoryPool::new(64).expect("pool");
    let manager: CacheManager<String, String, StrictPolicy> = CacheManager::new(
        StrictPolicy,
        Cachelito::new(),
        TierRegistry::new(),
        tiers,
        pool,
    );

    let ctx = CacheContext::new(thesix::IdentityContext::new(
        "nobody".to_string(),
        Vec::new(),
        "test-tenant".to_string(),
    ));
    manager
        .set(&"allowed".to_string(), "v".to_string(), &ctx)
        .await
        .expect("StrictPolicy permits an authenticated write");

    assert!(
        counters.total_writes() > 0,
        "sanity: the approved write reached no rung at all"
    );
    assert_eq!(
        counters.l6_writes(),
        0,
        "an approved write reached the authority tier"
    );
}

/// L5 promoted to authority: the manager reports L5 as authority, L4 as the
/// last cache rung, and stamps AUTHORITATIVE on L5 — and only on L5.
/// mitred: T1190, CWE-89
#[test]
fn l5_can_be_promoted_to_authority() {
    testkit::proves!("authority.l5.role", "authority.l5.promotable_to_authority");

    let h = harness_with(TierId::L5);
    assert_eq!(h.manager.authority_tier(), TierId::L5);
    assert_eq!(h.manager.last_cache_tier(), TierId::L4);
    let caps = h.manager.capabilities();
    assert!(
        caps[&TierId::L5].is_authoritative(),
        "promoted L5 must claim authority"
    );
    assert!(
        !caps[&TierId::L6].is_authoritative(),
        "L6 is no longer authority once L5 is promoted"
    );
    assert!(!caps[&TierId::L4].is_authoritative());
}

/// The authority tripwires, under the promoted configuration: a blind put
/// never reaches L5, and invalidation never clears it.
/// mitred: T1190, CWE-89
#[tokio::test]
async fn l5_authority_is_never_blind_written_or_invalidated() {
    testkit::proves!("authority.l5.promotable_to_authority");

    let h = harness_with(TierId::L5);
    for i in 0..8 {
        let key = format!("k{i}");
        let _ = h.manager.set(&key, "v".to_string(), &test_ctx()).await;
    }
    assert_eq!(
        h.counters.l5_writes(),
        0,
        "a set reached the promoted authority tier: L5 must never receive a blind put"
    );
    assert!(
        h.counters.total_writes() > 0,
        "sanity: no rung recorded a write, so the L5 assertion above is vacuous"
    );

    h.manager
        .set(&"doomed".to_string(), "v".to_string(), &test_ctx())
        .await
        .expect("seed must succeed");
    let removes_before = h.counters.total_removes();
    h.manager
        .remove(&"doomed".to_string(), &test_ctx())
        .await
        .expect("remove must succeed");
    assert_eq!(
        h.counters.l5_removes(),
        0,
        "invalidation reached the promoted authority tier"
    );
    assert!(
        h.counters.total_removes() > removes_before,
        "sanity: no cache rung was cleared, so the L5 skip assertion is vacuous"
    );
}

/// Promotion moves the ladder bound: L5 leaves the cache ladder and L4 is
/// the last cache rung, so no rung scan can reach the promoted rung.
#[test]
fn l5_authority_ladder_stops_at_l4() {
    testkit::proves!("authority.l5.last_cache_rung");

    assert_eq!(TierId::last_cache_for(TierId::L5), TierId::L4);
    assert_eq!(TierId::last_cache_for(TierId::L6), TierId::L5);
    let ladder = thesix::policy::cache_ladder_for(TierId::L4);
    assert_eq!(
        ladder,
        vec![TierId::L0, TierId::L1, TierId::L2, TierId::L3, TierId::L4]
    );
    assert!(
        !TierId::L5.is_cache_rung_under(TierId::L4),
        "L5 must not be a cache rung once promoted"
    );
    assert!(TierId::L4.is_cache_rung_under(TierId::L4));
    assert!(TierId::L5.is_authority_rung_for(TierId::L5));
    assert!(!TierId::L6.is_authority_rung_for(TierId::L5));
}

/// A cache rung cannot be made authority. This must fail at construction,
/// not at the first write that lands on it.
#[test]
#[should_panic(expected = "authority must be an authority candidate")]
fn with_authority_rejects_a_cache_rung() {
    let _ = harness_with(TierId::L2);
}

/// L6 remains the default: a manager built without `with_authority` is
/// L6-authority with L5 as the last cache rung.
#[test]
fn l6_remains_the_default_authority() {
    let h = harness();
    assert_eq!(h.manager.authority_tier(), TierId::L6);
    assert_eq!(h.manager.last_cache_tier(), TierId::L5);
}

/// The expiry sweep spares a promoted L5 exactly as it spares L6: authority
/// data is revalidated by its owning path, never by a maintenance pass.
#[test]
fn expiry_sweep_spares_a_promoted_l5_authority() {
    testkit::proves!("autonomy.sweeps.expired_sweep_spares_the_authority_rung");

    use thesix::{EntryState, IntentKind};
    let cachelito = Cachelito::new().with_authority(TierId::L5);
    for (key, tier) in [("a-cache-rung", TierId::L2), ("the-authority", TierId::L5)] {
        let token = cachelito
            .prepare(key.as_bytes(), None, tier, IntentKind::Write)
            .expect("prepare");
        cachelito
            .commit(&token, Some(std::time::Duration::from_millis(1)))
            .expect("commit");
    }
    std::thread::sleep(std::time::Duration::from_millis(30));

    assert_eq!(
        cachelito.sweep_expired(),
        1,
        "only the cache-rung entry may be demoted"
    );
    assert_eq!(
        cachelito.peek(b"the-authority").expect("peek").state,
        EntryState::Ready,
        "an authority entry is revalidated by its owning path, not by a sweep"
    );
}
