//! L5 `HelixDB` tier, over `HelixDB`'s Cypher HTTP endpoint.
//!
//! # Why HTTP, not the `helix-db` SDK
//!
//! The published `helix-db` crate (3.0.0 at the time of writing; docs at
//! <https://docs.helix-db.com/database/helix-db/start-here/sdk-setup/rust-project-setup>)
//! is a real, maintained SDK — but it is the wrong tool for a generic
//! key/value tier. Its DSL sends *named queries* (`query_name` + parameters)
//! that the server must already define, and its 3.0.0 `Client` has no
//! Cypher/SQL helpers (those exist only on `main`). A generic tier built on
//! it would need a Helix project of its own defining `thesix_get` /
//! `thesix_set` queries, which is a deployment, not a backend.
//!
//! `HelixDB` instead serves openCypher natively — `POST /v2/cypher` with body
//! `{"query", "parameters", "query_name"}` and response
//! `{"columns": [...], "rows": [[...], ...]}` — documented at
//! <https://docs.helix-db.com/database/helix-db/query-guides/cypher> and
//! served by local servers running `ghcr.io/helixdb/helixdb:v0.0.13` or
//! later. Cypher statements are self-contained, so this tier needs nothing
//! deployed on the server: each entry is one `ThesixEntry` node.
//!
//! # Verification status — read this before trusting the tier
//!
//! The wire shape above is verified live, not merely documented. A `HelixDB`
//! server runs in this environment (Podman container `thesix-helix`,
//! `ghcr.io/helixdb/helixdb:v0.0.22`, `http://localhost:8080` — note: 8080,
//! not 6969, which is only the `helix.toml` bridge mapping), and the exact
//! requests this tier sends were exercised against it: `POST /v2/cypher`
//! with `RETURN 1 AS n`, a `CREATE (:ThesixEntry ...)` plus a `MATCH`
//! read-back returning the stored hex value, and a `DETACH DELETE` cleanup.
//! The live integration test `test_l5_helix_live_roundtrip` in
//! `tests/backends.rs` (gated behind `THESIX_HELIX_URL`) passed against
//! that server on 2026-12-10 — 4 passed / 0 failed in the `backends` target
//! — on the swarm's dirty `feat/hierarchy-alignment` checkout, so re-run it
//! on clean merged main before citing it as certification.
//!
//! What is still unverified is durability across a restart: the server runs
//! with in-memory storage, and no test in this crate has ever read a value
//! back from a restarted `HelixDB`. That is why the capability stays
//! `Delegated`, never `Verified`, until a restart round-trip test exists.
//! # Mapping
//!
//! ```text
//! (:ThesixEntry { key: <hex(key)>, value: <hex(value)>, expiry: <millis|0> })
//! ```
//!
//! Keys and values are hex-encoded, as in the Oxigraph backend: `KeyRef` is
//! arbitrary bytes and a lossy UTF-8 conversion would silently alter binary
//! payloads. `expiry` is an absolute deadline in milliseconds since the Unix
//! epoch, or `0` for "never"; reads lazily delete expired nodes.
//!
//! # Limits
//!
//! * **No `MERGE`.** The Cypher profile rejects it, so `set` is
//!   match-then-create: `MATCH ... SET` when the node exists, `CREATE` when
//!   it does not. Two statements, not one atomic upsert — a concurrent
//!   writer can interleave between them. Last-writer-wins at the node, and
//!   correctness at the manager level rests on control-plane generations,
//!   not on this tier.
//! * **TLS 1.3 (feature `tls`).** With the `tls` feature, `https://`
//!   URLs are accepted and served by a preconfigured rustls client:
//!   TLS 1.3 only, aws-lc-rs provider, hybrid `X25519MLKEM768` key
//!   exchange, Mozilla roots plus operator roots added with
//!   [`L5HelixBackend::with_root_cert_pem`]. reqwest's stock `rustls-tls`
//!   feature is ring-based and is NOT used. `http://` to a non-loopback
//!   host is refused at construction (remote plaintext closed); `http://`
//!   to loopback stays allowed as the local-dev boundary. Without the
//!   `tls` feature, `https://` is refused at construction rather than
//!   failing opaquely at request time or falling back to plaintext.
//!   What is still unproven: no TLS-capable `HelixDB` exists in this
//!   environment (the local container serves plaintext `http://` only and
//!   Podman is not installed here), so the `https://` path is proven
//!   against an in-test rustls server, not against a real `HelixDB` — see
//!   `tests/tls_tests.rs` and the closure note in
//!   [`crate::tier::backends::tls_policy`].
//! * **No store-side authorization.** `HelixDB` applies no per-tenant authz
//!   to these nodes: tenant isolation is the framed key bytes, and the
//!   optional API key is transport authentication, not per-tenant
//!   authorization. A shared instance must therefore be trusted to the
//!   same degree as the cache itself; per-tenant store-side authz is a
//!   follow-up, not a property of this tier.
//! * **No vector/graph queries.** This tier is a key/value projection onto
//!   the graph, like the Oxigraph tier is an RDF projection. A consumer that
//!   wants traversals should query `HelixDB` directly, not through the cache.

#[cfg(feature = "tls")]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::CacheError;
use crate::key::KeyRef;
use crate::tier::TierId;
use crate::tier::backends::ByteValue;
use crate::tier::backends::tls_policy::validate_helix_url;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// Node label for cache entries. Changing it orphans every existing entry.
const ENTRY_LABEL: &str = "ThesixEntry";
const NO_EXPIRY: i64 = 0;

/// Hex-encode bytes for embedding in a Cypher string parameter.
///
/// Lossless, which matters for the same reason it matters in the Oxigraph
/// backend: `ByteValue` is defined over bytes, so the transport has to be
/// too. See `hex_decode` for the inverse.
fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(text: &str) -> Result<Vec<u8>, CacheError> {
    if !text.len().is_multiple_of(2) {
        return Err(CacheError::SerializationFailed);
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or(CacheError::SerializationFailed)?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or(CacheError::SerializationFailed)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(i64::MAX, |d| {
            i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Build the reqwest client for this backend.
///
/// Without the `tls` feature `https` is unreachable here (the URL
/// validator refuses it), so the client is always plaintext. With `tls`,
/// an `https` backend gets a preconfigured rustls client: TLS 1.3 only,
/// aws-lc-rs provider, hybrid `X25519MLKEM768` — see
/// [`tls_client_config`]. No ALPN is set on the preconfigured config:
/// hyper-rustls asserts it is empty and sets `http/1.1` itself.
fn build_client(https: bool, extra_roots: &[Vec<u8>]) -> Result<reqwest::Client, CacheError> {
    #[cfg(feature = "tls")]
    let builder = {
        // reqwest's `rustls-tls-manual-roots-no-provider` feature ships no
        // default CryptoProvider and no ring fallback: `Client::build`
        // panics ("No provider set") while constructing its default TLS
        // backend even for a plaintext-only client. Install the aws-lc-rs
        // provider as the process default once (a no-op if one is already
        // installed). This only lets reqwest's builder complete: `https://`
        // connections still use the preconfigured TLS 1.3-only config from
        // `tls_client_config`, never reqwest's default config.
        let _ = rustls::crypto::CryptoProvider::install_default(
            rustls::crypto::aws_lc_rs::default_provider(),
        );
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none());
        if https {
            builder = builder.use_preconfigured_tls(tls_client_config(extra_roots)?);
        }
        builder
    };
    #[cfg(not(feature = "tls"))]
    let builder = {
        let _ = (https, extra_roots);
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
    };
    builder.build().map_err(|_| CacheError::ConfigurationError)
}

/// The rustls client config for `https://` `HelixDB` connections (feature
/// `tls` only).
///
/// * Provider: aws-lc-rs, and the config refuses to build if the provider
///   does not offer the hybrid `X25519MLKEM768` key exchange group.
/// * Versions: TLS 1.3 only. (reqwest itself enables rustls' `tls12`
///   feature, but this config — not reqwest's default — is what the
///   connection uses, so TLS 1.2 is never offered.)
/// * Roots: the Mozilla roots, plus any operator PEM roots. No
///   `dangerously_accept_invalid_certs` anywhere: an untrusted server
///   fails the handshake, it is never silently accepted.
#[cfg(feature = "tls")]
fn tls_client_config(extra_roots: &[Vec<u8>]) -> Result<rustls::ClientConfig, CacheError> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    if !provider
        .kx_groups
        .iter()
        .any(|g| g.name() == rustls::NamedGroup::X25519MLKEM768)
    {
        return Err(CacheError::ConfigurationError);
    }
    let mut roots = rustls::RootCertStore::empty();
    // webpki-roots 1.x: TLS_SERVER_ROOTS is TrustAnchor, and RootCertStore
    // takes them via Extend — the 0.x CertificateDer form no longer applies.
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for pem in extra_roots {
        for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
            let cert = cert.map_err(|_| CacheError::ConfigurationError)?;
            roots
                .add(cert)
                .map_err(|_| CacheError::ConfigurationError)?;
        }
    }
    Ok(
        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| CacheError::ConfigurationError)?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// Decode one Helix integer: a plain JSON number, a decimal string, or the
/// lossless `{"$type": "integer", "value": "..."}` encoding the API uses
/// outside the JavaScript safe range.
fn as_i64(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.parse().ok(),
        serde_json::Value::Object(map) => map.get("value").and_then(as_i64),
        _ => None,
    }
}

/// An L5 tier backed by a `HelixDB` instance over HTTP(S).
pub struct L5HelixBackend<V> {
    client: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    database_id: Option<String>,
    /// Extra root certificates (PEM) added with
    /// [`Self::with_root_cert_pem`], TLS feature only. Stored so the client
    /// can be rebuilt when another root is added.
    #[cfg(feature = "tls")]
    extra_roots: Vec<Vec<u8>>,
    health: Mutex<TierHealth>,
    _marker: std::marker::PhantomData<V>,
}

impl<V> std::fmt::Debug for L5HelixBackend<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L5HelixBackend")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl<V: ByteValue> L5HelixBackend<V> {
    /// Build a backend for the `HelixDB` instance at `base_url`.
    ///
    /// `base_url` is the instance root, e.g. `http://localhost:6969` — the
    /// `/v2/cypher` path is appended here.
    ///
    /// Fail-closed transport (see the module docs):
    ///
    /// * `https://` requires the `tls` feature and is served by a
    ///   preconfigured rustls client (TLS 1.3 only, aws-lc-rs,
    ///   `X25519MLKEM768`); without the feature it is a
    ///   `ConfigurationError`, never a plaintext fallback.
    /// * `http://` to a non-loopback host is a `ConfigurationError`.
    /// * `http://` to loopback is allowed (local-dev boundary).
    ///
    /// # Errors
    ///
    /// Returns `Err(CacheError::ConfigurationError)` for a refused URL or
    /// a client that cannot be built.
    pub fn new(base_url: &str) -> Result<Self, CacheError> {
        let https = validate_helix_url(base_url, cfg!(feature = "tls"))?;
        let client = build_client(https, &[])?;
        Ok(L5HelixBackend {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: None,
            database_id: None,
            #[cfg(feature = "tls")]
            extra_roots: Vec::new(),
            health: Mutex::new(TierHealth::default()),
            _marker: std::marker::PhantomData,
        })
    }

    /// Trust an additional root certificate (PEM) for `https://`
    /// connections — e.g. the CA of a self-signed `HelixDB` instance in dev
    /// or test. The client is rebuilt with the new root added to the
    /// Mozilla roots; the previously configured roots are kept. Only
    /// available with the `tls` feature. On a plaintext (`http://`)
    /// backend this returns `ConfigurationError`: a backend built for
    /// `http://` cannot gain TLS by adding a root.
    ///
    /// # Errors
    ///
    /// `ConfigurationError` when the PEM parses to no certificate, or the
    /// backend is not an `https://` backend.
    #[cfg(feature = "tls")]
    pub fn with_root_cert_pem(mut self, pem: Vec<u8>) -> Result<Self, CacheError> {
        if !self.base_url.starts_with("https://") {
            return Err(CacheError::ConfigurationError);
        }
        // Parse first: a bad PEM must not be stored.
        let mut any = false;
        for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
            cert.map_err(|_| CacheError::ConfigurationError)?;
            any = true;
        }
        if !any {
            return Err(CacheError::ConfigurationError);
        }
        self.extra_roots.push(pem);
        self.client = build_client(true, &self.extra_roots)?;
        Ok(self)
    }

    /// Authenticate with a Helix cluster API key (`Authorization: Bearer`).
    /// Local servers take no authentication; Helix Cloud gateways require it.
    #[must_use]
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        assert!(!key.trim().is_empty(), "api key must not be empty");
        self.api_key = Some(key);
        self
    }

    /// Route through a shared Helix Cloud gateway (`X-Helix-Database-Id`).
    #[must_use]
    pub fn with_database_id(mut self, id: impl Into<String>) -> Self {
        let id = id.into();
        assert!(!id.trim().is_empty(), "database id must not be empty");
        self.database_id = Some(id);
        self
    }

    /// The instance root this backend talks to.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn succeed(&self) {
        if let Ok(mut h) = self.health.lock() {
            h.consecutive_failures = 0;
            h.health_score = 1.0;
        }
    }

    fn fail(&self) {
        if let Ok(mut h) = self.health.lock() {
            h.consecutive_failures += 1;
            h.last_failure_timestamp = Some(SystemTime::now());
            h.health_score = (h.health_score - 0.1).max(0.0);
        }
    }

    /// Run one Cypher statement and return its `rows`.
    ///
    /// A transport failure or non-success status is `TierUnavailable`: the
    /// server is down, the URL is wrong, or the statement was rejected — all
    /// three are "this rung cannot serve right now", and none of them is a
    /// property of the key. A response that is not JSON, or JSON without
    /// `rows`, is `SerializationFailed`: the server answered, but not in the
    /// shape this tier understands, which is a protocol mismatch rather than
    /// an outage.
    async fn cypher(
        &self,
        query: &str,
        parameters: serde_json::Value,
    ) -> Result<Vec<Vec<serde_json::Value>>, CacheError> {
        let url = format!("{}/v2/cypher", self.base_url);
        let mut request = self.client.post(url).json(&serde_json::json!({
            "query": query,
            "parameters": parameters,
        }));
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        if let Some(id) = &self.database_id {
            request = request.header("X-Helix-Database-Id", id);
        }
        let response = request.send().await.map_err(|_| {
            self.fail();
            CacheError::TierUnavailable
        })?;
        if !response.status().is_success() {
            self.fail();
            return Err(CacheError::TierUnavailable);
        }
        let body: serde_json::Value = response.json().await.map_err(|_| {
            self.fail();
            CacheError::SerializationFailed
        })?;
        let rows = body
            .get("rows")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                self.fail();
                CacheError::SerializationFailed
            })?;
        self.succeed();
        Ok(rows
            .iter()
            .map(|row| row.as_array().cloned().unwrap_or_default())
            .collect())
    }

    /// Read the raw (value, expiry) row for a key, without expiry handling.
    async fn read_row(&self, key: &KeyRef<'_>) -> Result<Option<(String, i64)>, CacheError> {
        let rows = self
            .cypher(
                &format!(
                    "MATCH (n:{ENTRY_LABEL} {{key: $key}}) RETURN n.value AS value, n.expiry AS expiry LIMIT 1"
                ),
                serde_json::json!({ "key": hex_encode(key.0) }),
            )
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        let value = row
            .first()
            .and_then(serde_json::Value::as_str)
            .ok_or(CacheError::SerializationFailed)?
            .to_string();
        // Missing/malformed expiry must not become never-expire.
        let expiry = row
            .get(1)
            .and_then(as_i64)
            .ok_or(CacheError::SerializationFailed)?;
        Ok(Some((value, expiry)))
    }
}

#[async_trait::async_trait]
impl<V: ByteValue> CacheTier<V> for L5HelixBackend<V> {
    fn name(&self) -> String {
        "L5-helix".into()
    }

    fn backend(&self) -> BackendKind {
        BackendKind::Helix
    }

    fn capability(&self) -> crate::capability::TierCapability {
        // Shared and persistent by design, Delegated not Verified: no test
        // in this crate has ever read a value back from a restarted HelixDB.
        // AUTHORITATIVE is deliberately absent — the manager stamps that
        // onto the configured authority rung, and a tier cannot know whether
        // it is the system of record.
        crate::capability::TierCapability::new(
            BackendKind::Helix,
            crate::capability::CapabilityFlags::SHARED
                | crate::capability::CapabilityFlags::PERSISTENT,
            crate::capability::OperationalState::from_failures(self.health().consecutive_failures),
            crate::capability::DurabilityClass::Delegated,
        )
    }

    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        match self.read_row(key).await? {
            None => Ok(None),
            Some((value, expiry)) => {
                if expiry != NO_EXPIRY && now_millis() >= expiry {
                    // Lazy expiry: the node is gone as far as any reader is
                    // concerned. The delete is best-effort; a failure
                    // surfaces on the next access.
                    let _ = self.remove(key).await;
                    return Ok(None);
                }
                V::decode_bytes(&hex_decode(&value)?).map(Some)
            }
        }
    }

    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let key_hex = hex_encode(key.0);
        let value_hex = hex_encode(&value.encode_bytes()?);
        let expiry = ttl.map_or(NO_EXPIRY, |t| {
            now_millis()
                .saturating_add(i64::try_from(t.as_millis()).unwrap_or(i64::MAX))
                .max(1)
        });
        let params = serde_json::json!({
            "key": key_hex,
            "value": value_hex,
            "expiry": expiry,
        });
        // No MERGE in the Cypher profile, so update-then-create. The two
        // statements are not one atomic upsert; see the module docs.
        let updated = self
            .cypher(
                &format!(
                    "MATCH (n:{ENTRY_LABEL} {{key: $key}}) SET n.value = $value, n.expiry = $expiry RETURN n.key AS key"
                ),
                params.clone(),
            )
            .await?;
        if !updated.is_empty() {
            return Ok(());
        }
        let created = self
            .cypher(
                &format!(
                    "CREATE (n:{ENTRY_LABEL} {{key: $key, value: $value, expiry: $expiry}}) RETURN n.key AS key"
                ),
                params,
            )
            .await?;
        if created.is_empty() {
            self.fail();
            return Err(CacheError::TierUnavailable);
        }
        Ok(())
    }

    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError> {
        self.cypher(
            &format!("MATCH (n:{ENTRY_LABEL} {{key: $key}}) DETACH DELETE n"),
            serde_json::json!({ "key": hex_encode(key.0) }),
        )
        .await?;
        Ok(())
    }

    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError> {
        // Shares `get`'s decoder path via `read_row` plus expiry, so the two
        // cannot disagree about whether a record is valid — the same rule
        // the sled backend follows.
        match self.read_row(key).await? {
            None => Ok(false),
            Some((_, expiry)) => Ok(expiry == NO_EXPIRY || now_millis() < expiry),
        }
    }

    fn health(&self) -> TierHealth {
        self.health
            .lock()
            .map_or_else(|_| TierHealth::poisoned(), |h| h.clone())
    }

    fn tier_id(&self) -> TierId {
        TierId::L5
    }
}
