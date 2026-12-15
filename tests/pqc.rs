//! FIPS-203 (ML-KEM) / FIPS-204 (ML-DSA) invariants declared under
//! `[cia.integrity_pqc]` and `[cia.confidentiality_pqc]` in `theSix.toml`.
//!
//! The contract gate binds each declared boolean to one of these tests (or to a
//! test in `src/`), so the guarantees are exercised rather than asserted in prose.
//!
//! # Feature gating
//!
//! Like `tests/loom/main.rs`, the file compiles only under its feature. `pqc`
//! is default-on, so a plain `cargo test --workspace` runs it; with the
//! feature off the models are irrelevant (there is no crypto module to
//! exercise) and the file compiles to an empty harness.

#![cfg(feature = "pqc")]

use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use thesix::crypto::{
    ContentDigest, Cryptographic, Keyring, MlDsaSuite, MlKemSuite, PqcError, SealedEntry,
    SignedEntry,
};
use thesix::frame_tenant_key;
use thesix::seal::{SealGenerations, SealPolicy, SealedTier};
use thesix::telemetry::{KeyIdentity, Operation, OperationRecord, Outcome};
use thesix::{
    CacheError, CacheManager, CacheTier, Cachelito, DefaultPolicy, L0Stub, MemoryPool, TierRegistry,
};

/// `cia.confidentiality_pqc.ml_kem_sealed`: ML-KEM seal/open round-trips and the
/// shared secret is KDF-derived, never stored on the wire.
#[test]
fn ml_kem_sealed() {
    testkit::proves!("cia.confidentiality_pqc.ml_kem_sealed");
    let kr = Keyring::generate_with("seal", 1, MlDsaSuite::MlDsa87, MlKemSuite::MlKem1024).unwrap();
    let plaintext = b"sealed payload";
    let sealed = kr.seal_self(plaintext).unwrap();
    assert_eq!(kr.open(&sealed).unwrap(), plaintext);
    // The raw 32-byte shared secret is not a field of the record.
    assert!(!sealed.kem_ciphertext.is_empty());
    assert!(!sealed.aead_nonce.is_empty());
    assert!(!sealed.aead_ciphertext.is_empty());
}

/// `cia.confidentiality_pqc.encryption_at_rest`: the sealed record carries no
/// plaintext bytes, so persisting it does not persist the payload.
#[test]
fn encryption_at_rest() {
    testkit::proves!("cia.confidentiality_pqc.encryption_at_rest");
    let kr = keyring("at-rest");
    let plaintext = b"plaintext-must-not-appear-at-rest";
    let sealed = kr.seal_self(plaintext).unwrap();
    let record = format!("{sealed:?}");
    assert!(!record.contains("plaintext-must-not-appear-at-rest"));
    for field in [
        &sealed.kem_ciphertext,
        &sealed.aead_nonce,
        &sealed.aead_ciphertext,
    ] {
        assert!(
            !field
                .windows(plaintext.len())
                .any(|window| window == plaintext),
            "sealed field leaked the plaintext"
        );
    }
}

/// `cia.confidentiality_pqc.key_identity_is_non_reversible`: the key identity is
/// a digest, not the key, and the keyring's `Debug` is redacted.
#[test]
fn key_identity_is_non_reversible() {
    testkit::proves!("cia.confidentiality_pqc.key_identity_is_non_reversible");
    let key = b"0123456789abcdef0123456789abcdef";
    let identity = KeyIdentity::of(key);
    assert_eq!(identity.len(), 32);
    let rendered = format!("{identity:?}");
    assert!(!rendered.contains("0123456789abcdef"));

    let kr = keyring("identity");
    let debug = format!("{kr:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains(&hex_of(kr.verifying_key_bytes())));
}

/// `cia.confidentiality_pqc.payload_in_error_messages`: failures are typed and
/// carry no payload.
#[test]
fn payload_in_error_messages() {
    testkit::proves!("cia.confidentiality_pqc.payload_in_error_messages");
    let sender = keyring("err-a");
    let other = keyring("err-b");
    let plaintext = b"payload-in-error-message";
    let sealed = sender.seal_self(plaintext).unwrap();
    let err = other.open(&sealed).unwrap_err();
    assert!(matches!(err, PqcError::Aead | PqcError::InvalidKey));
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains("payload-in-error-message"));
}

/// `cia.confidentiality_pqc.payload_in_telemetry`: the telemetry record carries a
/// key digest and no payload field.
#[test]
fn payload_in_telemetry() {
    testkit::proves!("cia.confidentiality_pqc.payload_in_telemetry");
    let payload = b"payload-in-telemetry";
    let record = OperationRecord {
        operation: Operation::Get,
        key: KeyIdentity::of(payload),
        source_tier: None,
        destination_tier: None,
        backend: None,
        generation: None,
        latency: Duration::ZERO,
        outcome: Outcome::Served,
        fallback: false,
        failure_class: None,
        recovery_state: None,
    };
    let rendered = format!("{record:?}");
    assert!(!rendered.contains("payload-in-telemetry"));
    assert!(!rendered.contains(&hex_of(payload)));
}

/// `cia.confidentiality_pqc.cross_tenant_access`: the tenant is inside the signed
/// canonical bytes and inside the framed key, so neither can be swapped.
#[test]
fn cross_tenant_access() {
    testkit::proves!("cia.confidentiality_pqc.cross_tenant_access");
    let kr = keyring("tenant");
    let entry = SignedEntry::sign(
        &kr,
        b"payload".to_vec(),
        b"key".to_vec(),
        1,
        "tenant-a".to_string(),
    )
    .unwrap();
    entry.verify(&kr).unwrap();

    let mut swapped = entry.clone();
    swapped.tenant = "tenant-b".to_string();
    assert!(swapped.verify(&kr).is_err());

    let a = frame_tenant_key("tenant-a", b"same-key", &mut [0u8; 64]).unwrap();
    let b = frame_tenant_key("tenant-b", b"same-key", &mut [0u8; 64]).unwrap();
    let mut a_buf = [0u8; 64];
    let mut b_buf = [0u8; 64];
    assert_eq!(
        a,
        frame_tenant_key("tenant-a", b"same-key", &mut a_buf).unwrap()
    );
    assert_eq!(
        b,
        frame_tenant_key("tenant-b", b"same-key", &mut b_buf).unwrap()
    );
    assert_ne!(&a_buf[..a], &b_buf[..b]);
}

/// `cia.confidentiality_pqc.cross_key_data_exposure`: one keyring cannot open or
/// verify another keyring's records.
#[test]
fn cross_key_data_exposure() {
    testkit::proves!("cia.confidentiality_pqc.cross_key_data_exposure");
    let a = keyring("cross-a");
    let b = keyring("cross-b");
    let plaintext = b"only-a-should-read-this";
    let sealed = a.seal_self(plaintext).unwrap();
    assert!(b.open(&sealed).is_err());

    let entry =
        SignedEntry::sign(&a, plaintext.to_vec(), b"k".to_vec(), 1, "t".to_string()).unwrap();
    assert!(entry.verify(&b).is_err());
    assert!(entry.verify(&a).is_ok());
}

/// `cia.integrity_pqc.signed_digest_is_cryptographic`: the signed wrapper binds
/// the digest and the payload under ML-DSA, so tampering is rejected.
#[test]
fn signed_digest_is_cryptographic() {
    testkit::proves!("cia.integrity_pqc.signed_digest_is_cryptographic");
    let kr = keyring("digest");
    let digest = ContentDigest::of_bytes(b"payload");
    assert_eq!(ContentDigest::signed(digest), digest);
    let _marker = Cryptographic;

    let entry =
        SignedEntry::sign(&kr, b"payload".to_vec(), b"k".to_vec(), 1, "t".to_string()).unwrap();
    let mut tampered = entry.clone();
    tampered.payload = b"payloae".to_vec();
    assert!(tampered.verify(&kr).is_err());

    let mut digest_tampered = entry;
    digest_tampered.content_digest ^= 1;
    assert!(digest_tampered.verify(&kr).is_err());
}

/// `cia.integrity_pqc.keyed_mac`: authenticity is a keyed ML-DSA MAC, not a
/// public checksum.
#[test]
fn keyed_mac() {
    testkit::proves!("cia.integrity_pqc.keyed_mac");
    let kr = keyring("mac");
    let msg = b"canonical bytes";
    let signature = kr.sign(msg).unwrap();
    kr.verify(msg, &signature).unwrap();
    assert!(kr.verify(b"canonical bytez", &signature).is_err());
    assert_eq!(signature.len(), 4627); // ML-DSA-87
}

/// `cia.integrity_pqc.silent_corruption`: a corrupted payload or digest is
/// rejected rather than served.
#[test]
fn silent_corruption() {
    testkit::proves!("cia.integrity_pqc.silent_corruption");
    let kr = keyring("corruption");
    let entry =
        SignedEntry::sign(&kr, b"payload".to_vec(), b"k".to_vec(), 1, "t".to_string()).unwrap();

    let mut payload_flip = entry.clone();
    payload_flip.payload[0] ^= 0xff;
    assert!(payload_flip.verify(&kr).is_err());

    let mut signature_flip = entry;
    signature_flip.signature[0] ^= 0xff;
    assert!(signature_flip.verify(&kr).is_err());
}

/// `cia.integrity_pqc.digest_is_cryptographic_for_raw_content_digest`: the raw
/// content digest is exactly the two-lane FNV-1a checksum — recomputable by
/// anyone, bound to no key — and the pqc layer adds no keyed digest on top of
/// it (`SignedEntry` signs around the digest instead). Tamper resistance is
/// `SignedEntry`'s, not the raw digest's.
#[test]
fn raw_content_digest_is_not_cryptographic() {
    testkit::proves!("cia.integrity_pqc.digest_is_cryptographic_for_raw_content_digest");

    // The same constants `src/integrity.rs` pins; restated here so this gate
    // fails loudly if the raw digest ever grows a keyed or secret-dependent
    // construction without the contract clause being revisited.
    const OFFSET_A: u64 = 0xcbf2_9ce4_8422_2325;
    const OFFSET_B: u64 = 0x9ae1_6a3b_2f90_404f;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    fn fnv1a(bytes: &[u8], offset: u64) -> u64 {
        let mut hash = offset;
        for b in bytes {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash
    }

    let bytes = b"raw content digest is a corruption checksum, not a mac";
    let digest = ContentDigest::of_bytes(bytes);
    let expected = (u128::from(fnv1a(bytes, OFFSET_A)) << 64) | u128::from(fnv1a(bytes, OFFSET_B));
    assert_eq!(digest.value(), expected);

    // No keyed or signed variant: the cryptographic marker constructor is the
    // identity on the raw value, exactly because the digest is not the
    // authenticity claim.
    assert_eq!(ContentDigest::signed(digest), digest);
}

/// Block on one bounded future.
///
/// The sealed-manager tests are plain `#[test]` fns to sit beside the
/// primitives above; each drives a short fixed sequence, so a shared
/// current-thread runtime is enough and no test races a timer.
fn keyring(id: &str) -> Keyring {
    Keyring::generate(id).unwrap()
}

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    })
    .block_on(fut)
}

fn hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

// ---------------------------------------------------------------------------
// The seal-every-tier integration (0.6.1).
//
// A sealed manager's rungs are `SealedTier` adapters over record stubs whose
// stored type is `SignedEntry`, so the signed record — and, in confidentiality
// mode, the ML-KEM/AEAD `SealedEntry` beneath it — travels through *every*
// tier, memory rungs included. The tests below are the proving tests the three
// discharged `cia.integrity_pqc` waivers cite; each names its clause.
// ---------------------------------------------------------------------------

/// A sealed manager plus direct handles onto its record rungs.
///
/// The rung handles exist for one honest reason: the fault model for "a stored
/// record was damaged" requires reaching the record tier itself, the way a
/// flipped bit in memory would. Every test that does so asserts the tamper
/// took effect through a failing read before asserting anything else, which is
/// the ledger-assertion pattern the rest of the suite follows.
struct SealedStack {
    manager: Arc<CacheManager<String, String, DefaultPolicy>>,
    /// Record-stub handle per rung index (L0..L5). L6 is unbound.
    rungs: Vec<Arc<L0Stub<SignedEntry>>>,
    /// The manager's own keyring handle, for tests that craft or verify
    /// records directly against the same trust anchor the manager holds.
    keyring: Arc<Keyring>,
}

fn record_rung() -> Arc<L0Stub<SignedEntry>> {
    Arc::new(L0Stub::<SignedEntry>::new())
}

fn sealed_stack(confidentiality: bool) -> SealedStack {
    sealed_stack_with_timeout(confidentiality, Duration::from_millis(250))
}

fn sealed_stack_with_timeout(confidentiality: bool, timeout: Duration) -> SealedStack {
    let rungs: Vec<Arc<L0Stub<SignedEntry>>> = (0..6).map(|_| record_rung()).collect();
    let record_tiers: Vec<Arc<dyn CacheTier<SignedEntry>>> = rungs
        .iter()
        .map(|r| Arc::clone(r) as Arc<dyn CacheTier<SignedEntry>>)
        .collect();
    let keyring = Arc::new(keyring("sealed-manager"));
    let plan = SealPolicy::Keyring {
        keyring: Arc::clone(&keyring),
        confidentiality,
    };
    let manager = CacheManager::with_seal(
        DefaultPolicy,
        Cachelito::new(),
        TierRegistry::new(),
        record_tiers,
        MemoryPool::new(1024).expect("pool"),
        plan,
        timeout,
    )
    .expect("a keyring plan builds a sealed manager");
    SealedStack {
        manager: Arc::new(manager),
        rungs,
        keyring,
    }
}

/// Every bound rung of a sealed stack reports the SEALED capability stamp.
#[test]
fn every_bound_rung_of_a_sealed_manager_stamps_sealed() {
    for conf in [false, true] {
        let stack = sealed_stack(conf);
        assert!(stack.manager.is_sealed(), "confidentiality={conf}");
        for (id, cap) in stack.manager.capabilities() {
            if id == thesix::TierId::L6 {
                continue; // the authority rung is unbound in this stack
            }
            assert!(
                cap.flags.contains(thesix::CapabilityFlags::SEALED),
                "rung {id} did not stamp SEALED (confidentiality={conf})"
            );
        }
    }
}

/// The sealed write path really signs: the stored record is a `SignedEntry`
/// bound to the framed key, the tenant and the commit generation.
#[test]
fn records_on_the_rung_carry_the_full_signing_schema() {
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "k".to_string();
    block_on(stack.manager.set(&key, "v".to_string(), &ctx)).expect("sealed set");
    let framed = testkit::framed_key(&ctx, &key);
    let record = block_on(stack.rungs[1].get(&thesix::KeyRef(&framed)))
        .expect("record tier read")
        .expect("the committed record is on the L1 rung");
    assert_eq!(record.key, framed);
    assert_eq!(record.tenant, ctx.identity().tenant);
    assert_eq!(
        record.generation, 0,
        "set commits under the peeked generation"
    );
    assert_eq!(
        record.content_digest,
        ContentDigest::of_bytes(&record.payload).value()
    );
    // The payload is the encoded value, transportable without the crate.
    let decoded = <String as thesix::ByteValue>::decode_bytes(&record.payload)
        .expect("the payload decodes without the crate's tiers");
    assert_eq!(decoded, "v".to_string());
}

/// `cia.integrity_pqc.silent_generation_conflict`: a record whose signed
/// generation no longer matches the control plane is refused loudly — the
/// read reports `Corrupted`, never the stale value, never a silent pass.
#[test]
fn a_generation_bump_rejects_the_sealed_entry_loudly() {
    testkit::proves!("cia.integrity_pqc.silent_generation_conflict");
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "gen-key".to_string();

    block_on(stack.manager.set(&key, "v1".to_string(), &ctx)).expect("seed");
    let served = block_on(stack.manager.get(&key, &ctx)).expect("serves before the bump");
    assert_eq!(
        served,
        Some("v1".to_string()),
        "the read path is not vacuous"
    );

    block_on(stack.manager.bump_generation(&key, &ctx)).expect("bump");
    let after = block_on(stack.manager.get(&key, &ctx));
    assert_eq!(
        after.err(),
        Some(CacheError::Corrupted),
        "a generation bump must reject the sealed record as corrupted, not \
         serve it and not report a silent miss"
    );
}

/// `cia.integrity_pqc.silent_stale_data_acceptance`: with a stale sealed value
/// in the rung, stale-while-revalidate must not resurface it. The unsealed
/// contract would serve the old value as `Freshness::Stale`; the sealed path
/// refuses, because a stale record *is* corrupt by decision.
#[test]
fn a_stale_sealed_value_is_never_served() {
    testkit::proves!("cia.integrity_pqc.silent_stale_data_acceptance");
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "stale-key".to_string();

    block_on(stack.manager.set(&key, "old".to_string(), &ctx)).expect("seed");
    block_on(stack.manager.bump_generation(&key, &ctx)).expect("bump");

    // A fetch that always fails pins the revalidation, so the only value
    // refresh *could* return is the stale record in the rung.
    let outcome = block_on(stack.manager.refresh_detailed(&key, &ctx, || async {
        Err::<String, _>(CacheError::PopulationFailed)
    }));
    assert_eq!(
        outcome.err(),
        Some(CacheError::Corrupted),
        "refresh must not serve the stale sealed value; refusing is the only \
         outcome that never accepts stale data silently"
    );
    // And a plain read refuses for the same reason.
    assert_eq!(
        block_on(stack.manager.get(&key, &ctx)).err(),
        Some(CacheError::Corrupted)
    );
}

/// `cia.integrity_pqc.corrupt_data_promoted`: a damaged record cannot ride a
/// promotion. The manager reads the source through the same verify-before-
/// serve adapter, so promotion fails with `Corrupted` and the destination
/// rung never receives the value.
#[test]
fn a_corrupted_record_is_never_promoted() {
    testkit::proves!("cia.integrity_pqc.corrupt_data_promoted");
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "promotion-key".to_string();
    let framed = testkit::framed_key(&ctx, &key);

    block_on(stack.manager.set(&key, "good".to_string(), &ctx)).expect("seed (lands on L1)");
    // Flip a payload byte on the stored record, the way a flipped bit in
    // memory would, and prove the tamper took effect by reading through the
    // manager first.
    let record = block_on(stack.rungs[1].get(&thesix::KeyRef(&framed)))
        .expect("source read")
        .expect("the record is on L1");
    let mut damaged = record.clone();
    damaged.payload[0] ^= 0xff;
    assert_ne!(damaged.payload, record.payload, "the tamper must be real");
    block_on(stack.rungs[1].set(&thesix::KeyRef(&framed), damaged, None))
        .expect("write the damaged record back");
    assert_eq!(
        block_on(stack.manager.get(&key, &ctx)).err(),
        Some(CacheError::Corrupted),
        "the manager read refuses the damaged record before promotion runs"
    );

    let promoted = block_on(stack.manager.promote(&key, &ctx));
    assert_eq!(
        promoted.err(),
        Some(CacheError::Corrupted),
        "promotion must consult the signature and refuse a corrupted record"
    );
    let destination = block_on(stack.rungs[0].get(&thesix::KeyRef(&framed)));
    assert!(
        matches!(destination, Ok(None)),
        "the promotion's destination rung must hold nothing, got {destination:?}"
    );
}

/// Positive control for the promotion refusal: an *unmodified* record
/// promote/demote round-trips, so the test above refuses because of the
/// signature, not because promotion is broken.
#[test]
fn a_valid_record_promotes_and_demotes_normally() {
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "moving-key".to_string();

    block_on(stack.manager.set(&key, "movable".to_string(), &ctx)).expect("seed");
    block_on(stack.manager.promote(&key, &ctx)).expect("promote");
    let served = block_on(stack.manager.get(&key, &ctx)).expect("serves after promote");
    assert_eq!(served, Some("movable".to_string()));
    block_on(stack.manager.demote(&key, &ctx)).expect("demote");
    let served = block_on(stack.manager.get(&key, &ctx)).expect("serves after demote");
    assert_eq!(served, Some("movable".to_string()));
}

// ---------------------------------------------------------------------------
// Negative cases at the sealed read path: wrong key, wrong suite, unknown
// key_id, wrong generation, an expired rotation hook, a torn payload. Each
// proves the refusal is typed (`Corrupted`) and that the entry is never
// served.
// ---------------------------------------------------------------------------

/// Overwrite one rung's record for `framed` with any crafted record, the way
/// an attacker with tier-write access (but not the key) would. Returns the
/// record the rung held, so the caller can assert the overwrite was real.
async fn overwrite_record(
    rung: &Arc<L0Stub<SignedEntry>>,
    framed: &[u8],
    record: SignedEntry,
) -> SignedEntry {
    let key = thesix::KeyRef(framed);
    let previous = rung
        .get(&key)
        .await
        .expect("record tier reachable")
        .expect("a record exists to overwrite");
    rung.set(&key, record, None)
        .await
        .expect("the overwrite lands");
    previous
}

/// A record signed by a key the manager's keyring does not trust (`key_id`
/// unknown to the verifier) is refused. Everything else about the record is
/// correct — the refusal is the trust failure, nothing else.
#[test]
fn a_record_signed_by_an_unknown_key_id_is_refused() {
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "k".to_string();
    let framed = testkit::framed_key(&ctx, &key);

    block_on(stack.manager.set(&key, "v".to_string(), &ctx)).expect("seed");
    // Sign the very same binding fields with a foreign keyring.
    let foreign = keyring("foreign-writer");
    let forged = SignedEntry::sign(
        &foreign,
        b"v".to_vec(),
        framed.clone(),
        0,
        ctx.identity().tenant.clone(),
    )
    .expect("foreign signature");
    block_on(overwrite_record(&stack.rungs[1], &framed, forged));
    assert_eq!(
        block_on(stack.manager.get(&key, &ctx)).err(),
        Some(CacheError::Corrupted),
        "an unknown key_id must be a loud refusal, never a served value"
    );
}

/// A valid record stored under a *different* key's slot is refused: the
/// record's `key` binding field must equal the addressing bytes.
#[test]
fn a_record_stored_under_the_wrong_key_is_refused() {
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let (a, b) = ("key-a".to_string(), "key-b".to_string());
    let framed_a = testkit::framed_key(&ctx, &a);
    let framed_b = testkit::framed_key(&ctx, &b);

    block_on(stack.manager.set(&a, "va".to_string(), &ctx)).expect("seed a");
    block_on(stack.manager.set(&b, "vb".to_string(), &ctx)).expect("seed b");
    // Swap the records: b's slot now holds a's record.
    let record_a = block_on(stack.rungs[1].get(&thesix::KeyRef(&framed_a)))
        .expect("read a")
        .expect("a's record");
    let previous = block_on(overwrite_record(&stack.rungs[1], &framed_b, record_a));
    assert_eq!(previous.key, framed_b, "b really did hold its own record");
    assert_eq!(
        block_on(stack.manager.get(&b, &ctx)).err(),
        Some(CacheError::Corrupted),
        "a record whose key field does not match the addressed key is corrupt"
    );
    // a is untouched: the swap changed only b's slot.
    assert_eq!(
        block_on(stack.manager.get(&a, &ctx)).expect("a still serves"),
        Some("va".to_string())
    );
}

/// Suite-confusion and field tampering: a record claiming another ML-DSA
/// parameter set, a moved generation field, or any altered byte in the
/// canonical material fails verification and is refused.
#[test]
fn a_record_with_a_tampered_suite_or_generation_field_is_refused() {
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "suite-key".to_string();
    let framed = testkit::framed_key(&ctx, &key);
    block_on(stack.manager.set(&key, "v".to_string(), &ctx)).expect("seed");
    let record = block_on(stack.rungs[1].get(&thesix::KeyRef(&framed)))
        .expect("read")
        .expect("record");

    // Suite confusion: the alg name is inside the signed canonical bytes.
    let mut wrong_suite = record.clone();
    wrong_suite.alg = "ml-dsa-44".to_string();
    let verified = wrong_suite.verify(&stack.keyring);
    assert!(verified.is_err(), "a suite-swapped record must not verify");

    // A moved generation field is the same story: bound by the signature.
    let mut wrong_gen = record;
    wrong_gen.generation += 1;
    assert!(wrong_gen.verify(&stack.keyring).is_err());
}

/// The rotation hook: a second manager trusting the first keyring's verifying
/// key verifies its records; the moment that trust is absent (a keyring that
/// never carried the hook, the way an expired rotation entry behaves), the
/// identical record is refused with the typed rejection.
#[test]
fn an_expired_rotation_hook_rejects_records_signed_outside_trust() {
    let stack = sealed_stack(false);
    let ctx = testkit::test_ctx();
    let key = "rotating-key".to_string();
    let framed = testkit::framed_key(&ctx, &key);
    block_on(stack.manager.set(&key, "v".to_string(), &ctx)).expect("seed");
    let record = block_on(stack.rungs[1].get(&thesix::KeyRef(&framed)))
        .expect("read")
        .expect("record");

    let trusting = {
        let mut k = Keyring::generate_with(
            "rotated-verifier",
            1,
            MlDsaSuite::MlDsa87,
            MlKemSuite::MlKem1024,
        )
        .expect("keygen");
        k.trust_verifying_key(
            "sealed-manager".to_owned(),
            stack.keyring.verifying_key_bytes().to_vec(),
            MlDsaSuite::MlDsa87,
        );
        k
    };
    record
        .verify(&trusting)
        .expect("a hooked rotation verifies");

    let expired = Keyring::generate("rotated-verifier").expect("keygen");
    let refused = record.verify(&expired).expect_err("expired trust refuses");
    assert!(
        matches!(refused, PqcError::UnknownKey),
        "the expiry surface is the unknown-key rejection, got {refused:?}"
    );
}

/// A torn ciphertext is refused by the AEAD layer even when the outer
/// signature verifies — the keyed-writer model: someone holding the signing
/// key wrote a record whose encrypted bytes no longer decrypt.
#[test]
fn a_torn_confidential_payload_is_refused_by_the_aead_layer() {
    let stack = sealed_stack(true);
    let ctx = testkit::test_ctx();
    let key = "torn-key".to_string();
    let framed = testkit::framed_key(&ctx, &key);
    block_on(stack.manager.set(&key, "secret".to_string(), &ctx)).expect("seed");
    let record = block_on(stack.rungs[1].get(&thesix::KeyRef(&framed)))
        .expect("read")
        .expect("record");

    // The record's payload is the serialized SealedEntry; tear one byte of the
    // AEAD ciphertext and re-sign. The outer signature passes (the same key
    // re-signed it); the AEAD layer must still refuse the torn bytes.
    let mut sealed_record: SealedEntry =
        serde_json::from_slice(&record.payload).expect("inner record parses");
    let last = sealed_record.aead_ciphertext.len() - 1;
    sealed_record.aead_ciphertext[last] ^= 0xff;
    let doctored_payload = serde_json::to_vec(&sealed_record).expect("serialize");
    let signed = SignedEntry::sign(
        &stack.keyring,
        doctored_payload,
        framed.clone(),
        0,
        ctx.identity().tenant.clone(),
    )
    .expect("re-sign");
    signed
        .verify(&stack.keyring)
        .expect("the outer signature passes");
    block_on(overwrite_record(&stack.rungs[1], &framed, signed));
    assert_eq!(
        block_on(stack.manager.get(&key, &ctx)).err(),
        Some(CacheError::Corrupted),
        "a torn ciphertext must be refused at the AEAD layer"
    );
}

/// Confidentiality reaches the tier path: at no point does the record on the
/// rung carry plaintext, and the served value round-trips.
#[test]
fn a_confidential_record_never_carries_plaintext_on_the_rung() {
    let stack = sealed_stack(true);
    let ctx = testkit::test_ctx();
    let key = "confidential-key".to_string();
    block_on(
        stack
            .manager
            .set(&key, "confidential-marker-7f3a".to_string(), &ctx),
    )
    .expect("seed");
    let served = block_on(stack.manager.get(&key, &ctx)).expect("serves");
    assert_eq!(served, Some("confidential-marker-7f3a".to_string()));

    let framed = testkit::framed_key(&ctx, &key);
    let record = block_on(stack.rungs[1].get(&thesix::KeyRef(&framed)))
        .expect("read")
        .expect("record");
    let rendered = format!("{record:?}");
    assert!(
        !rendered.contains("confidential-marker-7f3a"),
        "the record's Debug leaked the plaintext"
    );
    assert!(
        !record
            .payload
            .windows(24)
            .any(|w| w == b"confidential-marker-7f3a"),
        "the record's payload carried the plaintext"
    );
}

/// The unsealed managers report their posture, and no rung claims SEALED.
/// This is the loud opt-out: the decision is queryable and the capability
/// report is honest.
#[test]
fn an_unsealed_manager_names_its_posture_and_claims_no_sealing() {
    let plain = testkit::make_manager_with_timeout(DefaultPolicy, Duration::from_millis(250))
        as Arc<CacheManager<String, String, DefaultPolicy>>;
    assert!(!plain.is_sealed());
    let posture = plain.seal_policy();
    let thesix::seal::SealPolicy::Off { reason } = posture else {
        panic!("a plain manager must report an Off posture, got {posture:?}");
    };
    assert!(!reason.is_empty(), "the opt-out must carry its reason");
    let sealed_rung = plain
        .capabilities()
        .into_iter()
        .any(|(_, cap)| cap.flags.contains(thesix::CapabilityFlags::SEALED));
    assert!(
        !sealed_rung,
        "an unsealed manager must claim no SEALED rung"
    );
}

// ---------------------------------------------------------------------------
// Property tests at the trust boundary. Arbitrary payloads, tenants, keys and
// generations must round-trip; tampering any single field must reject loudly
// and typed. These run under the `pqc` gate only — bounded case counts, no
// exhaustive scheduling.
// ---------------------------------------------------------------------------

struct FixedGenerations(u64);

impl SealGenerations for FixedGenerations {
    fn generation_of(&self, _framed_key: &[u8]) -> u64 {
        self.0
    }
}

fn sealed_adapter(confidential: bool, generation: u64) -> SealedTier<Vec<u8>> {
    let records: Arc<dyn CacheTier<SignedEntry>> = Arc::new(L0Stub::<SignedEntry>::new());
    sealed_adapter_over(records, confidential, generation)
}

/// The same adapter bound to an explicit record rung, so two adapters can
/// share slots with different generation sources (the staleness model).
fn sealed_adapter_over(
    records: Arc<dyn CacheTier<SignedEntry>>,
    confidential: bool,
    generation: u64,
) -> SealedTier<Vec<u8>> {
    SealedTier::new(
        records,
        SealPolicy::Keyring {
            keyring: Arc::new(Keyring::generate("proptest").expect("keygen")),
            confidentiality: confidential,
        },
        Arc::new(FixedGenerations(generation)),
    )
    .expect("sealed adapter")
}

// Arbitrary payload / key / tenant / generation round-trip through the
// sealed adapter, in both sign-only and confidentiality modes.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn sealed_roundtrips_arbitrary_payloads_tenants_and_generations(
        payload in proptest::collection::vec(any::<u8>(), 0..256),
        tenant in "[a-z]{0,8}",
        key in "[a-z]{1,8}",
        generation in 1_u64..32,
        confidential in any::<bool>(),
    ) {
        let adapter = sealed_adapter(confidential, generation);
        let mut buf = [0u8; 512];
        let n = frame_tenant_key(&tenant, key.as_bytes(), &mut buf)
            .expect("the generated frame fits");
        let framed_bytes = buf[..n].to_vec();
        let expected = payload.clone();
        let served = block_on(async move {
            let framed = thesix::KeyRef(&framed_bytes);
            adapter
                .set(&framed, payload, None)
                .await
                .expect("sealed set");
            adapter.get(&framed).await.expect("sealed get")
        });
        assert_eq!(served.as_deref(), Some(expected.as_slice()));
    }
}

// Tampering with any one field of a sealed record is a loud typed rejection:
// every mutation path lands in `verify`'s failure or the adapter's
// binding-field equality — never in a served value.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn tampering_any_record_binding_rejects_loudly(
        payload in proptest::collection::vec(any::<u8>(), 1..64),
        tenant in "[a-z]{2,8}",
        key in "[a-z]{1,8}",
        generation in 1_u64..32,
        field in 0_usize..5,
    ) {
        let kr = Keyring::generate("tamper").expect("keygen");
        let mut record = SignedEntry::sign(
            &kr,
            payload.clone(),
            key.as_bytes().to_vec(),
            generation,
            tenant.clone(),
        )
        .expect("sign");
        record.verify(&kr).expect("the pristine record verifies");

        match field {
            0 => record.payload[0] ^= 0xff,
            1 => record.key[0] ^= 0xff,
            // A different tenant, same bytes elsewhere: the binding holds it.
            2 => record.tenant = format!("{tenant}x"),
            3 => record.signature[0] ^= 0xff,
            // A forged generation: rejected by the signature even before the
            // adapter's staleness comparison runs.
            _ => record.generation = generation.wrapping_add(1),
        }
        prop_assert!(
            record.verify(&kr).is_err(),
            "field {field}: a tampered record verified"
        );

        // Adapter-level gate: a record for the same key whose signed
        // generation no longer matches the live source is refused typed,
        // whatever the payload bytes are.
        let records: Arc<dyn CacheTier<SignedEntry>> = Arc::new(L0Stub::<SignedEntry>::new());
        let writer = sealed_adapter_over(Arc::clone(&records), false, generation);
        let reader = sealed_adapter_over(records, false, generation.checked_add(1).expect("gen"));
        let mut buf = [0u8; 512];
        let n = frame_tenant_key(&tenant, key.as_bytes(), &mut buf).expect("frame");
        let framed_bytes = buf[..n].to_vec();
        let refused = block_on(async move {
            let framed = thesix::KeyRef(&framed_bytes);
            writer
                .set(&framed, payload, None)
                .await
                .expect("seed the pristine record");
            reader
                .get(&framed)
                .await
                .expect_err("the stale-source read refuses")
        });
        prop_assert_eq!(refused, CacheError::Corrupted);
    }
}
