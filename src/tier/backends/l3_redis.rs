//! L3 distributed tier backed by Redis (shared, cluster scope).
//!
//! Uses a synchronous `redis::Connection` guarded by a `Mutex` so the tier
//! satisfies the synchronous `CacheTier` trait. Requires the `redis` feature.
//!
//! # Transport — CLOSED for remote use (fail-closed, 2026-12-11)
//!
//! `connect` accepts `redis://` to a loopback host only. Two closures:
//!
//! * `rediss://` is refused outright. `redis` 0.24's `tls-rustls` feature
//!   is rustls 0.21 over ring: it cannot do TLS 1.3-only and cannot offer
//!   the hybrid `X25519MLKEM768` key exchange, so enabling it would be
//!   shipping unproven TLS under a TLS label. The unblocker is a `redis`
//!   1.x upgrade (rustls 0.23 + aws-lc-rs), a major-version migration.
//! * `redis://` to a non-loopback host is refused. Remote plaintext is
//!   closed; loopback plaintext is the local-dev boundary (see
//!   [`crate::tier::backends::tls_policy`]).
//!
//! The validators live in `tls_policy` and are unit-tested there without
//! a server; `connect` applies them before any socket is opened.

use std::sync::Mutex;
use std::time::Duration;

use redis::Commands;

use crate::error::CacheError;
use crate::key::KeyRef;
use crate::tier::TierId;
use crate::tier::backends::ByteValue;
use crate::tier::backends::tls_policy::validate_redis_url;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

pub struct L3RedisBackend<V> {
    conn: Mutex<redis::Connection>,
    health: Mutex<TierHealth>,
    _marker: std::marker::PhantomData<V>,
}

impl<V> std::fmt::Debug for L3RedisBackend<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L3RedisBackend").finish_non_exhaustive()
    }
}

impl<V: ByteValue> L3RedisBackend<V> {
    /// Connect to a Redis instance at `url` (e.g. `redis://127.0.0.1/`).
    ///
    /// Fail-closed transport (see the module docs): `rediss://` is refused
    /// (no proven TLS stack for `redis` 0.24) and `redis://` to a
    /// non-loopback host is refused. Loopback plaintext is the local-dev
    /// boundary. A refused URL is `ConfigurationError`, raised before any
    /// socket is opened.
    pub fn connect(url: &str) -> Result<Self, CacheError> {
        validate_redis_url(url)?;
        let client = redis::Client::open(url).map_err(|_| CacheError::ConfigurationError)?;
        let conn = client
            .get_connection()
            .map_err(|_| CacheError::TierUnavailable)?;
        Ok(L3RedisBackend {
            conn: Mutex::new(conn),
            health: Mutex::new(TierHealth::default()),
            _marker: std::marker::PhantomData,
        })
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
            h.last_failure_timestamp = Some(std::time::SystemTime::now());
            h.health_score = (h.health_score - 0.1).max(0.0);
        }
    }

    /// Fold a redis `()` result into our error type, updating health.
    fn finish_unit(&self, result: &redis::RedisResult<()>) -> Result<(), CacheError> {
        if result.is_ok() {
            self.succeed();
            Ok(())
        } else {
            self.fail();
            Err(CacheError::TierUnavailable)
        }
    }

    /// Fold a redis `bool` result into our error type, updating health.
    fn finish_bool(&self, result: &redis::RedisResult<bool>) -> Result<bool, CacheError> {
        if let Ok(v) = result {
            self.succeed();
            return Ok(*v);
        }
        self.fail();
        Err(CacheError::TierUnavailable)
    }
}

#[async_trait::async_trait]
impl<V: ByteValue> CacheTier<V> for L3RedisBackend<V> {
    fn name(&self) -> String {
        "L3-redis-distributed".to_string()
    }

    fn backend(&self) -> BackendKind {
        BackendKind::Redis
    }

    fn capability(&self) -> crate::capability::TierCapability {
        // The redis crate's client is synchronous and holds a connection mutex
        // across a blocking round trip. Saying so is what lets a consumer decide
        // whether to await this from a runtime worker; the alternative is
        // discovering it as unexplained latency.
        crate::capability::TierCapability::new(
            BackendKind::Redis,
            crate::capability::CapabilityFlags::SHARED
                | crate::capability::CapabilityFlags::BLOCKING_IO
                | crate::capability::CapabilityFlags::ATOMIC_WRITE_OR_ERROR,
            crate::capability::OperationalState::from_failures(self.health().consecutive_failures),
            crate::capability::DurabilityClass::Delegated,
        )
    }

    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CacheError::ConfigurationError)?;
        let result: Result<Option<Vec<u8>>, redis::RedisError> = conn.get(key.0);
        match result {
            Ok(Some(bytes)) => {
                self.succeed();
                V::decode_bytes(&bytes).map(Some)
            }
            Ok(None) => {
                self.succeed();
                Ok(None)
            }
            Err(_) => {
                self.fail();
                Err(CacheError::TierUnavailable)
            }
        }
    }

    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let bytes = value.encode_bytes()?;
        // Millisecond precision: as_secs() truncated sub-second TTLs to
        // SETEX 0 (error) and 1.9s to 1s. Zero TTL expires immediately:
        // refuse rather than store-then-serve.
        if ttl == Some(Duration::ZERO) {
            return Err(CacheError::ConfigurationError);
        }
        let millis: Option<u64> =
            ttl.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1));
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CacheError::ConfigurationError)?;
        let result: redis::RedisResult<()> = match millis {
            Some(ms) => conn.pset_ex(key.0, bytes, ms),
            None => conn.set(key.0, bytes),
        };
        self.finish_unit(&result)
    }

    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CacheError::ConfigurationError)?;
        let result: redis::RedisResult<()> = conn.del(key.0);
        self.finish_unit(&result)
    }

    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CacheError::ConfigurationError)?;
        let result: redis::RedisResult<bool> = conn.exists(key.0);
        self.finish_bool(&result)
    }

    fn health(&self) -> TierHealth {
        self.health
            .lock()
            .map_or_else(|_| TierHealth::poisoned(), |h| h.clone())
    }

    fn tier_id(&self) -> TierId {
        TierId::L3
    }
}
