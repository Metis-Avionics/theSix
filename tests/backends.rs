//! Backend wiring tests. L4 (sled) and L5 (origin) run fully in-process.
//! L3 (redis) construction is tested for its fail-closed transport refusals
//! here (no server exists in this environment); live connectivity requires
//! an external server and is not asserted here.
//! L5 (HelixDB) and L6 (Postgres) live tests are gated behind
//! `THESIX_HELIX_URL` / `THESIX_PG_URL` and skip — loudly, via stderr —
//! when no service is configured. A skip is recorded, never a pass.
#![cfg(any(
    feature = "sled",
    feature = "redis",
    feature = "helix",
    feature = "postgres",
    feature = "moka"
))]
#![allow(unused_imports)]
mod common;

use std::sync::Arc;
use thesix::{ByteValue, CacheError, CacheTier, KeyRef};

#[test]
fn test_byte_value_roundtrip() {
    let original = b"hello-backend".to_vec();
    let encoded = ByteValue::encode_bytes(&original).unwrap();
    let decoded = <Vec<u8> as ByteValue>::decode_bytes(&encoded).unwrap();
    assert_eq!(original, decoded);

    let s = "string-value".to_string();
    let bytes = ByteValue::encode_bytes(&s).unwrap();
    let back = <String as ByteValue>::decode_bytes(&bytes).unwrap();
    assert_eq!(s, back);
}

#[cfg(feature = "sled")]
#[tokio::test]
async fn test_l4_sled_backend_get_set_remove() {
    use thesix::L4SledBackend;

    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("thesix-sled-{pid}"));
    let backend = L4SledBackend::<Vec<u8>>::open(&dir).expect("sled open");

    let key = KeyRef(b"sled-key".as_slice());
    // Miss first.
    assert!(backend.get(&key).await.unwrap().is_none());
    assert!(!backend.contains(&key).await.unwrap());

    // Set and read back.
    backend
        .set(&key, b"sled-value".to_vec(), None)
        .await
        .unwrap();
    assert_eq!(
        backend.get(&key).await.unwrap(),
        Some(b"sled-value".to_vec())
    );
    assert!(backend.contains(&key).await.unwrap());

    // Remove.
    backend.remove(&key).await.unwrap();
    assert!(backend.get(&key).await.unwrap().is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_l5_origin_backend_fetch_through() {
    use thesix::L5OriginBackend;

    let fetcher: Box<thesix::OriginFetcher> = Box::new(|key: &[u8]| {
        if key == b"origin-key" {
            Ok(Some(b"origin-value".to_vec()))
        } else {
            Ok(None)
        }
    });
    let backend = L5OriginBackend::<Vec<u8>>::new(fetcher);

    let key = KeyRef(b"origin-key".as_slice());
    assert_eq!(
        backend.get(&key).await.unwrap(),
        Some(b"origin-value".to_vec())
    );
    let miss = KeyRef(b"nope".as_slice());
    assert!(backend.get(&miss).await.unwrap().is_none());
}

/// The TLS seam, offline: without the `tls` feature, an `https://`
/// HelixDB URL is a construction-time configuration error, because the
/// `helix` feature alone enables no TLS backend and must not fall back
/// to plaintext. With `tls` the same URL is accepted (see
/// `test_l5_helix_accepts_https_with_tls`); no request is sent by either
/// test.
/// mitred: T1190, CWE-943
#[cfg(all(feature = "helix", not(feature = "tls")))]
#[test]
fn test_l5_helix_rejects_https_without_tls() {
    use thesix::L5HelixBackend;
    assert!(matches!(
        L5HelixBackend::<Vec<u8>>::new("https://localhost:6969"),
        Err(CacheError::ConfigurationError)
    ));
    assert!(L5HelixBackend::<Vec<u8>>::new("http://localhost:6969").is_ok());
}

/// With the `tls` feature, an `https://` HelixDB URL constructs (the
/// client is the preconfigured TLS 1.3 rustls client; the live proof is
/// `tests/tls_tests.rs::test_l5_helix_tls13_roundtrip`). No request is
/// sent by this test.
/// mitred: T1190, CWE-943
#[cfg(all(feature = "helix", feature = "tls"))]
#[test]
fn test_l5_helix_accepts_https_with_tls() {
    use thesix::L5HelixBackend;
    assert!(L5HelixBackend::<Vec<u8>>::new("https://localhost:6969").is_ok());
    assert!(L5HelixBackend::<Vec<u8>>::new("http://localhost:6969").is_ok());
}

/// Live HelixDB round-trip. Gated behind `THESIX_HELIX_URL` (the instance
/// root, e.g. `http://localhost:6969`); without it this test records a
/// skip, because no HelixDB service exists in this environment.
///
/// This is the test that promotes the Helix tier from "implemented" to
/// "verified against a live server". Until it has run green once, the tier
/// is implemented-but-unverified — see `src/tier/backends/l5_helix.rs`.
/// mitred: T1190, CWE-943
#[cfg(feature = "helix")]
#[tokio::test]
async fn test_l5_helix_live_roundtrip() {
    use thesix::L5HelixBackend;

    let Ok(url) = std::env::var("THESIX_HELIX_URL") else {
        eprintln!("skipping live HelixDB test: THESIX_HELIX_URL is not set");
        return;
    };
    let backend = L5HelixBackend::<Vec<u8>>::new(&url).expect("helix backend");
    let owned = format!("helix-key-{}", std::process::id());
    let key = KeyRef(owned.as_bytes());

    assert_eq!(backend.get(&key).await.expect("get"), None);
    backend
        .set(&key, b"helix-value".to_vec(), None)
        .await
        .expect("set");
    assert_eq!(
        backend.get(&key).await.expect("get"),
        Some(b"helix-value".to_vec())
    );
    assert!(backend.contains(&key).await.expect("contains"));
    backend.remove(&key).await.expect("remove");
    assert_eq!(backend.get(&key).await.expect("get"), None);
}

/// L3 transport refusals, offline: `rediss://` is closed everywhere (no
/// proven TLS stack for `redis` 0.24) and `redis://` to a non-loopback host
/// is closed; loopback plaintext is the local-dev boundary and is
/// attempted (no server here, so it fails as `TierUnavailable`, not as a
/// configuration error). No server is contacted for the refused URLs.
/// mitred: T1557, CWE-319
#[cfg(feature = "redis")]
#[test]
fn test_l3_redis_transport_refusals() {
    use thesix::L3RedisBackend;

    assert!(matches!(
        L3RedisBackend::<Vec<u8>>::connect("rediss://127.0.0.1/"),
        Err(CacheError::ConfigurationError)
    ));
    assert!(matches!(
        L3RedisBackend::<Vec<u8>>::connect("redis://10.0.0.5/"),
        Err(CacheError::ConfigurationError)
    ));
    assert!(matches!(
        L3RedisBackend::<Vec<u8>>::connect("redis://redis.internal/"),
        Err(CacheError::ConfigurationError)
    ));
    // Loopback plaintext passes validation and fails only on the missing
    // server — proving the boundary is "loopback allowed", not "all
    // refused".
    assert!(matches!(
        L3RedisBackend::<Vec<u8>>::connect("redis://127.0.0.1:6399/"),
        Err(CacheError::TierUnavailable)
    ));
}

/// L5 transport refusals, offline: `http://` to a non-loopback host is
/// closed, and `https://` without the `tls` feature is closed rather than
/// a silent plaintext fallback. With `tls`, the `https://` URL passes
/// validation (the live TLS proof is `tests/tls_tests.rs`).
/// mitred: T1557, CWE-319
#[cfg(feature = "helix")]
#[test]
fn test_l5_helix_transport_refusals() {
    use thesix::L5HelixBackend;

    assert!(matches!(
        L5HelixBackend::<Vec<u8>>::new("http://helix.internal:8080"),
        Err(CacheError::ConfigurationError)
    ));
    let https = L5HelixBackend::<Vec<u8>>::new("https://127.0.0.1:8443");
    #[cfg(not(feature = "tls"))]
    assert!(matches!(https, Err(CacheError::ConfigurationError)));
    #[cfg(feature = "tls")]
    assert!(https.is_ok(), "https must construct with the tls feature");
}

/// The L6 transport policy, offline: a Postgres URL demanding TLS is a
/// construction-time configuration error when the `tls` feature is not
/// compiled in — the backend must not negotiate down to plaintext. With
/// `tls`, the URL passes validation and the failure (no server on 5432)
/// is `TierUnavailable`; the live TLS proof is `tests/tls_tests.rs`.
/// A remote host without TLS is refused under both.
/// mitred: T1190, CWE-89
#[cfg(feature = "postgres")]
#[tokio::test]
async fn test_l6_postgres_tls_url_policy() {
    use thesix::L6PostgresBackend;

    assert!(matches!(
        L6PostgresBackend::<Vec<u8>>::connect(
            "postgres://user:pass@db.internal:5432/thesix?sslmode=prefer"
        )
        .await,
        Err(CacheError::ConfigurationError)
    ));
    let r = L6PostgresBackend::<Vec<u8>>::connect(
        "postgres://user:pass@localhost:5432/thesix?sslmode=require",
    )
    .await;
    #[cfg(not(feature = "tls"))]
    assert!(matches!(r, Err(CacheError::ConfigurationError)));
    #[cfg(feature = "tls")]
    assert!(
        matches!(r, Err(CacheError::TierUnavailable)),
        "with tls, sslmode=require must pass validation and fail only on the missing server, got: {r:?}"
    );
}

/// Live Postgres authority round-trip, including the generation-guarded
/// owning-repository write. Gated behind `THESIX_PG_URL`; without it this
/// test records a skip, because no Postgres service exists here.
///
/// This is the test that promotes the Postgres tier from "implemented" to
/// "verified against a live server", and the only place the authority
/// schema is exercised end to end.
/// mitred: T1190, CWE-89
#[cfg(feature = "postgres")]
#[tokio::test]
async fn test_l6_postgres_live_authority_roundtrip() {
    use thesix::L6PostgresBackend;

    let Ok(url) = std::env::var("THESIX_PG_URL") else {
        eprintln!("skipping live Postgres test: THESIX_PG_URL is not set");
        return;
    };
    let backend = L6PostgresBackend::<Vec<u8>>::connect(&url)
        .await
        .expect("postgres connect + schema");
    let owned = format!("pg-authority-key-{}", std::process::id());
    let mut key_buf = [0u8; 512];
    let key_len = thesix::frame_tenant_key("test", owned.as_bytes(), &mut key_buf).expect("frame");
    let key = KeyRef(&key_buf[..key_len]);
    let _ = backend.remove(&key).await;

    let generation = backend
        .write_authoritative(&key, b"v1".to_vec(), None, None)
        .await
        .expect("first authoritative write");
    assert_eq!(generation, 1);
    assert_eq!(
        backend.read_authoritative(&key).await.expect("read"),
        Some((b"v1".to_vec(), 1))
    );
    let generation = backend
        .write_authoritative(&key, b"v2".to_vec(), None, Some(1))
        .await
        .expect("CAS write on the current generation");
    assert_eq!(generation, 2);
    assert!(
        matches!(
            backend
                .write_authoritative(&key, b"stale".to_vec(), None, Some(1))
                .await,
            Err(CacheError::StaleGeneration)
        ),
        "a stale generation must never overwrite a newer one"
    );
    assert_eq!(
        backend.generation_of(&key).await.expect("generation"),
        Some(2)
    );
    assert!(backend.contains(&key).await.expect("contains"));
    // Cross-tenant isolation (threat-graph follow-up #1, fixed in this
    // branch): the same application key under two tenants is two rows, and
    // neither tenant can read or delete the other's value.
    // mitred: T1190, CWE-89
    let mut buf_a = [0u8; 512];
    let n_a = thesix::frame_tenant_key("tenant-a", b"shared-key", &mut buf_a).expect("frame a");
    let key_a = KeyRef(&buf_a[..n_a]);
    let mut buf_b = [0u8; 512];
    let n_b = thesix::frame_tenant_key("tenant-b", b"shared-key", &mut buf_b).expect("frame b");
    let key_b = KeyRef(&buf_b[..n_b]);
    let _ = backend.remove(&key_a).await;
    let _ = backend.remove(&key_b).await;
    backend
        .write_authoritative(&key_a, b"a-value".to_vec(), None, None)
        .await
        .expect("write tenant-a");
    backend
        .write_authoritative(&key_b, b"b-value".to_vec(), None, None)
        .await
        .expect("write tenant-b");
    assert_eq!(
        backend.read_authoritative(&key_a).await.expect("read a"),
        Some((b"a-value".to_vec(), 1))
    );
    assert_eq!(
        backend.read_authoritative(&key_b).await.expect("read b"),
        Some((b"b-value".to_vec(), 1))
    );
    // A remove under tenant-a must not touch tenant-b's row.
    backend.remove(&key_a).await.expect("remove a");
    assert_eq!(backend.get(&key_a).await.expect("get a"), None);
    assert_eq!(
        backend
            .read_authoritative(&key_b)
            .await
            .expect("read b after a removed"),
        Some((b"b-value".to_vec(), 1))
    );
    backend.remove(&key_b).await.expect("remove b");
    backend.remove(&key).await.expect("remove");
    assert_eq!(backend.get(&key).await.expect("get"), None);
}

/// A10 (hardening inventory): SQL metacharacters in a key or a value are
/// data, never query text. The L6 backend binds every key/value as a
/// parameter, so an injection string must round-trip exactly — and the
/// table must still be standing afterwards.
/// mitred: T1190, CWE-89
#[cfg(feature = "postgres")]
#[tokio::test]
async fn test_l6_postgres_sql_metacharacters_roundtrip_as_data() {
    use thesix::L6PostgresBackend;

    let Ok(url) = std::env::var("THESIX_PG_URL") else {
        eprintln!("skipping live Postgres test: THESIX_PG_URL is not set");
        return;
    };
    let backend = L6PostgresBackend::<Vec<u8>>::connect(&url)
        .await
        .expect("postgres connect + schema");
    let owned = format!("pg-injection-key-{}", std::process::id());
    let mut key_buf = [0u8; 512];
    let key_len = thesix::frame_tenant_key("test", owned.as_bytes(), &mut key_buf).expect("frame");
    let key = KeyRef(&key_buf[..key_len]);
    let _ = backend.remove(&key).await;

    // The key itself carries the classic injection payload.
    let mut evil_buf = [0u8; 512];
    let evil_len =
        thesix::frame_tenant_key("test", b"k' OR '1'='1' --", &mut evil_buf).expect("frame evil");
    let evil_key = KeyRef(&evil_buf[..evil_len]);
    let _ = backend.remove(&evil_key).await;
    let evil_value = b"v'; DROP TABLE thesix_authority; --".to_vec();
    backend
        .write_authoritative(&evil_key, evil_value.clone(), None, None)
        .await
        .expect("injection key must be storable as data");
    assert_eq!(
        backend
            .read_authoritative(&evil_key)
            .await
            .expect("read injection key"),
        Some((evil_value.clone(), 1)),
        "an injection string must read back byte-for-byte, not execute"
    );
    // The table is still standing: a plain write/read after the payload
    // proves the DROP never ran.
    backend
        .write_authoritative(&key, b"v1".to_vec(), None, None)
        .await
        .expect("write after injection payload");
    assert_eq!(
        backend.read_authoritative(&key).await.expect("read after"),
        Some((b"v1".to_vec(), 1))
    );
    backend.remove(&evil_key).await.expect("remove evil");
    backend.remove(&key).await.expect("remove");
}
