//! Benchmarks for the ladder's core operations (criterion harness).
#![allow(unused_imports, missing_docs)] // criterion_group! generates a public fn with no doc surface
use criterion::{Criterion, criterion_group, criterion_main};
use std::sync::Arc;

use thesix::{
    CacheManager, CachePolicy, Cachelito, DefaultPolicy, KeyRef, L0Stub, L1Stub, L2Stub, L3Stub,
    L4Stub, L5Stub, MemoryPool, TierRegistry,
};

fn make_manager() -> Arc<CacheManager<String, String, DefaultPolicy>> {
    let cachelito = Cachelito::new();
    let tier_registry = TierRegistry::new();
    let tiers: Vec<Arc<dyn thesix::CacheTier<String>>> = vec![
        Arc::new(L0Stub::new()),
        Arc::new(L1Stub::new()),
        Arc::new(L2Stub::new()),
        Arc::new(L3Stub::new()),
        Arc::new(L4Stub::new()),
        Arc::new(L5Stub::new()),
    ];
    let pool = MemoryPool::new(1024).expect("MemoryPool allocation failed");
    Arc::new(CacheManager::new(
        DefaultPolicy,
        cachelito,
        tier_registry,
        tiers,
        pool,
    ))
}

fn bench_uncontended_get(c: &mut Criterion) {
    let manager = make_manager();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ctx = thesix::CacheContext::new(thesix::IdentityContext::new(
        "bench".to_string(),
        vec![],
        "bench".to_string(),
    ));
    c.bench_function("uncontended_get", |b| {
        b.iter(|| {
            let m = Arc::clone(&manager);
            let ctx = ctx.clone();
            rt.block_on(async move {
                m.set(&"key".to_string(), "value".to_string(), &ctx)
                    .await
                    .unwrap();
                m.get(&"key".to_string(), &ctx).await.unwrap();
            });
        });
    });
}

fn bench_cachelito_lookup(c: &mut Criterion) {
    let cachelito = Arc::new(Cachelito::new());
    let key = Arc::new(b"bench-key".to_vec());
    let rt = tokio::runtime::Runtime::new().unwrap();
    c.bench_function("cachelito_lookup", |b| {
        b.iter(|| {
            let c = Arc::clone(&cachelito);
            let k = Arc::clone(&key);
            rt.block_on(async move {
                let _ = c.acquire(&k, thesix::TierId::L0);
            });
        });
    });
}

fn bench_policy_evaluation(c: &mut Criterion) {
    let policy = DefaultPolicy;
    let rt = tokio::runtime::Runtime::new().unwrap();
    c.bench_function("policy_evaluation", |b| {
        b.iter(|| {
            let policy = policy.clone();
            let request: thesix::CacheRequest<&str, &str> =
                thesix::CacheRequest::new(thesix::CacheOperation::Get, "key");
            let state = thesix::CacheState::new();
            let identity = thesix::IdentityContext::anonymous();
            rt.block_on(async move {
                let _ = policy.select(&request, &state, &identity);
            });
        });
    });
}

criterion_group!(
    benches,
    bench_uncontended_get,
    bench_sealed_sign_only,
    bench_sealed_confidential,
    bench_sealed_read_only,
    bench_cachelito_lookup,
    bench_policy_evaluation
);
criterion_main!(benches);

// ---------------------------------------------------------------------------
// Sealed ladders (0.6.1): the throughput cost of sign/verify on every tier
// operation, measured against the plain ladder above. Each sealed benchmark
// performs the identical set+get that `uncontended_get` does, so the delta is
// the sealing cost: ML-DSA-87 sign on the write, ML-DSA-87 verify on the
// read, and — in the confidentiality variant — an ML-KEM encapsulation plus
// AES-256-GCM seal on the write and the reverse on the read.
// ---------------------------------------------------------------------------

#[cfg(feature = "pqc")]
fn make_sealed_manager(confidential: bool) -> Arc<CacheManager<String, String, DefaultPolicy>> {
    use thesix::crypto::{Keyring, SignedEntry};
    use thesix::seal::SealPolicy;

    let rungs: Vec<Arc<thesix::L0Stub<SignedEntry>>> = (0..6)
        .map(|_| Arc::new(thesix::L0Stub::<SignedEntry>::new()))
        .collect();
    let record_tiers: Vec<Arc<dyn thesix::CacheTier<SignedEntry>>> = rungs
        .iter()
        .map(|r| Arc::clone(r) as Arc<dyn thesix::CacheTier<SignedEntry>>)
        .collect();
    let plan = SealPolicy::Keyring {
        keyring: Arc::new(Keyring::generate("bench-seal").unwrap()),
        confidentiality: confidential,
    };
    let pool = MemoryPool::new(1024).unwrap();
    Arc::new(
        CacheManager::with_seal(
            DefaultPolicy,
            Cachelito::new(),
            TierRegistry::new(),
            record_tiers,
            pool,
            plan,
            std::time::Duration::from_secs(5),
        )
        .unwrap(),
    )
}

#[cfg(feature = "pqc")]
fn bench_sealed_sign_only(c: &mut Criterion) {
    use thesix::CacheContext;
    let manager = make_sealed_manager(false);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ctx = CacheContext::new(thesix::IdentityContext::new(
        "bench".to_string(),
        vec![],
        "bench".to_string(),
    ));
    c.bench_function("sealed_sign_only_set_get", |b| {
        b.iter(|| {
            let m = Arc::clone(&manager);
            let ctx = ctx.clone();
            rt.block_on(async move {
                m.set(&"key".to_string(), "value".to_string(), &ctx)
                    .await
                    .unwrap();
                m.get(&"key".to_string(), &ctx).await.unwrap();
            });
        })
    });
}

#[cfg(feature = "pqc")]
fn bench_sealed_confidential(c: &mut Criterion) {
    use thesix::CacheContext;
    let manager = make_sealed_manager(true);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ctx = CacheContext::new(thesix::IdentityContext::new(
        "bench".to_string(),
        vec![],
        "bench".to_string(),
    ));
    c.bench_function("sealed_confidential_set_get", |b| {
        b.iter(|| {
            let m = Arc::clone(&manager);
            let ctx = ctx.clone();
            rt.block_on(async move {
                m.set(&"key".to_string(), "value".to_string(), &ctx)
                    .await
                    .unwrap();
                m.get(&"key".to_string(), &ctx).await.unwrap();
            });
        })
    });
}

#[cfg(feature = "pqc")]
fn bench_sealed_read_only(c: &mut Criterion) {
    use thesix::CacheContext;
    let manager = make_sealed_manager(false);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ctx = CacheContext::new(thesix::IdentityContext::new(
        "bench".to_string(),
        vec![],
        "bench".to_string(),
    ));
    rt.block_on(async {
        manager
            .set(&"key".to_string(), "value".to_string(), &ctx)
            .await
            .unwrap();
    });
    c.bench_function("sealed_sign_only_get", |b| {
        b.iter(|| {
            let m = Arc::clone(&manager);
            let ctx = ctx.clone();
            rt.block_on(async move { m.get(&"key".to_string(), &ctx).await.unwrap() });
        })
    });
}

// The sealed benchmarks need their functions declared even without the
// feature, because the group lists them unconditionally; keep the group
// pqc-gated so the default bench run compiles the plain set only.
#[cfg(not(feature = "pqc"))]
fn bench_sealed_sign_only(_c: &mut Criterion) {}

#[cfg(not(feature = "pqc"))]
fn bench_sealed_confidential(_c: &mut Criterion) {}

#[cfg(not(feature = "pqc"))]
fn bench_sealed_read_only(_c: &mut Criterion) {}
