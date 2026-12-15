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

use std::time::Duration;

use thesix::crypto::{
    ContentDigest, Cryptographic, Keyring, MlDsaSuite, MlKemSuite, PqcError, SignedEntry,
};
use thesix::frame_tenant_key;
use thesix::telemetry::{KeyIdentity, Operation, OperationRecord, Outcome};

fn keyring(id: &str) -> Keyring {
    Keyring::generate(id).unwrap()
}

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

fn hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}
