//! Proving tests for TLS 1.3 on the remote backends (feature `tls`).
//!
//! * L5: the `https://` client against an in-test rustls server that
//!   emulates the HelixDB Cypher endpoint — proves TLS 1.3 + the hybrid
//!   `X25519MLKEM768` group on the wire (observed server-side), a real
//!   set/get round-trip over it, and that `https://` to a plaintext server
//!   fails instead of falling back.
//! * L6: live TLS 1.3 round-trip against a TLS-enabled Postgres, gated
//!   behind `THESIX_PG_TLS_URL`. `connect` itself enforces TLS 1.3 via
//!   `pg_stat_ssl` and fails closed otherwise, so a green round-trip is
//!   the proof; see `TLS.md` (repo root) for the cluster setup and the
//!   `openssl s_client` cross-check.
//!
//! No live HelixDB with TLS exists in this environment, and no Redis
//! server at all — those paths are covered by the construction-time
//! refusal tests in `tests/backends.rs` and the unit tests in
//! `tier::backends::tls_policy`.
//!
//! mitred: T1557, CWE-319, CWE-326, CWE-295

#![cfg(feature = "tls")]

#[cfg(feature = "helix")]
use std::collections::HashMap;
#[cfg(feature = "helix")]
use std::sync::{Arc, Mutex};

#[cfg(feature = "helix")]
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
#[cfg(feature = "helix")]
use tokio::io::BufReader;
#[cfg(feature = "helix")]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

#[cfg(feature = "helix")]
fn test_identity() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "thesix test CA");
    let ca = CertifiedIssuer::self_signed(ca_params, ca_key).unwrap();
    let ca_pem = ca.pem().into_bytes();

    let leaf_key = KeyPair::generate().unwrap();
    let leaf_key_pem = leaf_key.serialize_pem().into_bytes();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    let leaf = CertifiedIssuer::signed_by(leaf_params, leaf_key, &ca).unwrap();
    (ca_pem, leaf.pem().into_bytes(), leaf_key_pem)
}

/// The TLS server's view of one handshake: (negotiated version, negotiated
/// key-exchange group), both as `Debug` strings.
#[cfg(feature = "helix")]
type Observed = Arc<Mutex<Vec<(String, String)>>>;
#[cfg(feature = "helix")]
type Store = Arc<Mutex<HashMap<String, (String, i64)>>>;

/// A fake HelixDB Cypher endpoint behind a TLS 1.3-only rustls listener.
/// It emulates exactly the four statements the L5 backend sends (see
/// `l5_helix.rs`): read-row, update-then-create, create, detach-delete.
#[cfg(feature = "helix")]
async fn start_fake_helix_tls(
    leaf_pem: Vec<u8>,
    leaf_key_pem: Vec<u8>,
) -> (std::net::SocketAddr, Observed) {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    assert!(
        provider
            .kx_groups
            .iter()
            .any(|g| g.name() == rustls::NamedGroup::X25519MLKEM768),
        "test server requires the hybrid group in its provider"
    );
    let mut certs = Vec::new();
    for cert in rustls_pemfile::certs(&mut leaf_pem.as_slice()) {
        certs.push(cert.unwrap());
    }
    let key = rustls_pemfile::private_key(&mut leaf_key_pem.as_slice())
        .unwrap()
        .unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let observed: Observed = Arc::new(Mutex::new(Vec::new()));
    let observed_out = observed.clone();
    let store: Store = Arc::new(Mutex::new(HashMap::new()));
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let observed = observed.clone();
            let store = store.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                {
                    let (_, conn) = tls.get_ref();
                    let version = conn
                        .protocol_version()
                        .map(|v| format!("{v:?}"))
                        .unwrap_or_default();
                    let group = conn
                        .negotiated_key_exchange_group()
                        .map(|g| format!("{:?}", g.name()))
                        .unwrap_or_default();
                    observed.lock().unwrap().push((version, group));
                }
                let mut reader = BufReader::new(tls);
                // Request line + headers. Header names arrive lowercase
                // from hyper/reqwest, so match case-insensitively — a
                // case-sensitive "Content-Length:" match reads a zero-length
                // body and every query answers with empty rows.
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        return;
                    };
                    if n == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                if reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                let reply = fake_cypher_reply(&body, &store);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                );
                let _ = reader.into_inner().write_all(response.as_bytes()).await;
            });
        }
    });
    (addr, observed_out)
}

/// Answer one Cypher request the way the L5 backend expects HelixDB to.
#[cfg(feature = "helix")]
fn fake_cypher_reply(body: &[u8], store: &Store) -> String {
    let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let query = value
        .get("query")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let params = value.get("parameters").cloned().unwrap_or_default();
    let key = params
        .get("key")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let rows: Vec<serde_json::Value> = if query.contains("DETACH DELETE") {
        store.lock().unwrap().remove(&key);
        Vec::new()
    } else if query.starts_with("CREATE") {
        let v = params
            .get("value")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let expiry = params
            .get("expiry")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        store.lock().unwrap().insert(key.clone(), (v, expiry));
        vec![serde_json::json!([key])]
    } else if query.contains("SET n.value") {
        let mut map = store.lock().unwrap();
        if let Some(entry) = map.get_mut(&key) {
            let v = params
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            let expiry = params
                .get("expiry")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            *entry = (v, expiry);
            vec![serde_json::json!([key])]
        } else {
            Vec::new()
        }
    } else if query.contains("RETURN n.value") {
        match store.lock().unwrap().get(&key) {
            Some((v, expiry)) => vec![serde_json::json!([v, expiry])],
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    serde_json::json!({"columns": [], "rows": rows}).to_string()
}

/// L5 over `https://` to the in-test TLS server: a real set/get
/// round-trip over TLS 1.3 with the hybrid group, observed server-side.
/// mitred: T1557, CWE-319, CWE-326
#[cfg(feature = "helix")]
#[tokio::test]
async fn test_l5_helix_tls13_roundtrip() {
    use thesix::{CacheTier, KeyRef, L5HelixBackend};

    let (ca_pem, leaf_pem, leaf_key_pem) = test_identity();
    let (addr, observed) = start_fake_helix_tls(leaf_pem, leaf_key_pem).await;
    let backend = L5HelixBackend::<Vec<u8>>::new(&format!("https://localhost:{}/", addr.port()))
        .expect("https backend")
        .with_root_cert_pem(ca_pem)
        .expect("test CA as an extra root");
    let key = KeyRef(b"tls-key");

    assert_eq!(backend.get(&key).await.expect("get"), None);
    backend
        .set(&key, b"tls-value".to_vec(), None)
        .await
        .expect("set over TLS");
    assert_eq!(
        backend.get(&key).await.expect("get"),
        Some(b"tls-value".to_vec())
    );
    assert!(backend.contains(&key).await.expect("contains"));
    backend.remove(&key).await.expect("remove");
    assert_eq!(backend.get(&key).await.expect("get"), None);

    // Wire evidence, from the server side: every handshake this test made
    // negotiated TLS 1.3 with the hybrid group — nothing else.
    let observed = observed.lock().unwrap();
    assert!(!observed.is_empty(), "no handshake was observed");
    for (version, group) in observed.iter() {
        assert_eq!(version, "TLSv1_3", "negotiated version must be TLS 1.3");
        assert_eq!(group, "X25519MLKEM768", "negotiated group must be hybrid");
    }
    eprintln!("L5 TLS handshakes observed (version, group): {observed:?}");
}

/// `https://` to a plaintext server fails closed: the handshake fails and
/// the backend reports `TierUnavailable` — it never reads the plaintext
/// response as if it were data.
/// mitred: T1557, CWE-319
#[cfg(feature = "helix")]
#[tokio::test]
async fn test_l5_helix_https_to_plaintext_fails_closed() {
    use thesix::{CacheError, CacheTier, KeyRef, L5HelixBackend};

    // A plaintext HTTP server that answers 200 to anything.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 26\r\n\r\n{\"columns\":[],\"rows\":[]}")
                    .await;
            });
        }
    });
    let backend = L5HelixBackend::<Vec<u8>>::new(&format!("https://127.0.0.1:{}/", addr.port()))
        .expect("https backend");
    assert!(
        matches!(
            backend.get(&KeyRef(b"k")).await,
            Err(CacheError::TierUnavailable)
        ),
        "https to a plaintext server must fail the handshake, not read plaintext"
    );
}

/// L6 over TLS 1.3 against a live Postgres. Gated behind
/// `THESIX_PG_TLS_URL`, e.g.
/// `postgres://postgres@127.0.0.1:55433/thesix_tls?sslmode=verify-full&sslrootcert=<ca.crt>`.
/// `connect` enforces TLS 1.3 via `pg_stat_ssl` and refuses the pool
/// otherwise, so a green round-trip here is the proof — the TLS version
/// is not asserted from the test side because the pool is not exposed.
/// The server side is additionally cross-checked with
/// `openssl s_client -tls1_2` (must fail) / `-tls1_3` (must succeed);
/// see `TLS.md` (repo root).
/// mitred: T1557, CWE-319, CWE-326
#[cfg(feature = "postgres")]
#[tokio::test]
async fn test_l6_postgres_tls13_live_roundtrip() {
    use thesix::{CacheTier, KeyRef, L6PostgresBackend};

    let Ok(url) = std::env::var("THESIX_PG_TLS_URL") else {
        eprintln!("skipping live Postgres TLS test: THESIX_PG_TLS_URL is not set");
        return;
    };
    let backend = L6PostgresBackend::<Vec<u8>>::connect(&url)
        .await
        .expect("TLS connect + schema (fails closed unless the session is TLSv1.3)");
    let owned = format!("pg-tls-key-{}", std::process::id());
    let key = KeyRef(owned.as_bytes());
    let _ = backend.remove(&key).await;
    let generation = backend
        .write_authoritative(&key, b"tls-v1".to_vec(), None, None)
        .await
        .expect("authoritative write over TLS");
    assert_eq!(generation, 1);
    assert_eq!(
        backend.read_authoritative(&key).await.expect("read"),
        Some((b"tls-v1".to_vec(), 1))
    );
    backend.remove(&key).await.expect("remove");
    assert_eq!(backend.get(&key).await.expect("get"), None);
}
