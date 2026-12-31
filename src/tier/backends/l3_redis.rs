//! L3 distributed tier backed by Redis (shared, cluster scope).
//!
//! The `redis` crate's client is synchronous: every command is a blocking
//! network round trip, and the single connection is guarded by a `Mutex`.
//! Running those commands inline in the tier's `async` methods would execute
//! them on the caller's Tokio worker thread, where a slow or hung server
//! stalls every other task that worker owns — and a manager-side timeout
//! cannot preempt work already running on the thread.
//!
//! So every command is offloaded: owned inputs move into
//! `tokio::task::spawn_blocking` (see [`super::offload`]), and the mutex wait
//! and the round trip happen on Tokio's blocking pool instead. Concurrency
//! is bounded by a semaphore: at most `max_blocking_ops` commands may occupy
//! blocking-pool threads for this backend at once, and further callers wait
//! asynchronously for a permit rather than queueing on the connection mutex
//! from a runtime worker. The permit is released only when the blocking work
//! finishes — never when the caller stops waiting — so the bound holds even
//! under caller cancellation.
//!
//! Cancellation semantics, stated plainly: dropping a returned future (or a
//! manager timeout expiring) stops the *wait*, not a command that has
//! already started. A started command runs to completion on the blocking
//! pool, its result is discarded, and the connection mutex is released when
//! it returns. Nothing here claims a timeout aborts in-flight Redis work.
//! Requires the `redis` feature.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use redis::Commands;

use crate::error::CacheError;
use crate::key::KeyRef;
use crate::tier::TierId;
use crate::tier::backends::ByteValue;
use crate::tier::backends::offload;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// Default bound on Redis commands simultaneously occupying blocking-pool
/// threads for one backend. The single connection serialises the commands
/// themselves; the bound caps how many blocking threads one backend may hold
/// (one executing, the rest waiting on the connection mutex) when callers
/// pile up against a slow server.
pub const DEFAULT_MAX_BLOCKING_OPS: usize = 8;

pub struct L3RedisBackend<V> {
    conn: Arc<Mutex<redis::Connection>>,
    health: Arc<Mutex<TierHealth>>,
    permits: Arc<tokio::sync::Semaphore>,
    in_flight: Arc<AtomicUsize>,
    peak_in_flight: Arc<AtomicUsize>,
    _marker: std::marker::PhantomData<V>,
}

impl<V> std::fmt::Debug for L3RedisBackend<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L3RedisBackend").finish_non_exhaustive()
    }
}

impl<V: ByteValue> L3RedisBackend<V> {
    /// Connect to a Redis instance at `url` (e.g. `redis://127.0.0.1/`).
    pub fn connect(url: &str) -> Result<Self, CacheError> {
        Self::connect_with_blocking_limit(url, DEFAULT_MAX_BLOCKING_OPS)
    }

    /// Connect with an explicit bound on simultaneous blocking-pool commands.
    ///
    /// `max_blocking_ops` must be at least 1; a bound of 0 would make every
    /// command wait forever for a permit that can never be granted, so it is
    /// rejected as a configuration error rather than honoured.
    pub fn connect_with_blocking_limit(
        url: &str,
        max_blocking_ops: usize,
    ) -> Result<Self, CacheError> {
        if max_blocking_ops == 0 {
            return Err(CacheError::ConfigurationError);
        }
        let client = redis::Client::open(url).map_err(|_| CacheError::ConfigurationError)?;
        let conn = client
            .get_connection()
            .map_err(|_| CacheError::TierUnavailable)?;
        Ok(L3RedisBackend {
            conn: Arc::new(Mutex::new(conn)),
            health: Arc::new(Mutex::new(TierHealth::default())),
            permits: Arc::new(tokio::sync::Semaphore::new(max_blocking_ops)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak_in_flight: Arc::new(AtomicUsize::new(0)),
            _marker: std::marker::PhantomData,
        })
    }

    /// Redis commands currently occupying a blocking-pool thread for this
    /// backend (executing, or waiting on the connection mutex). Never
    /// exceeds the configured blocking limit.
    #[must_use]
    pub fn blocking_in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// High-water mark of [`Self::blocking_in_flight`] since construction.
    #[must_use]
    pub fn blocking_peak_in_flight(&self) -> usize {
        self.peak_in_flight.load(Ordering::SeqCst)
    }

    fn succeed_in(health: &Mutex<TierHealth>) {
        if let Ok(mut h) = health.lock() {
            h.consecutive_failures = 0;
            h.health_score = 1.0;
        }
    }

    fn fail_in(health: &Mutex<TierHealth>) {
        if let Ok(mut h) = health.lock() {
            h.consecutive_failures += 1;
            h.last_failure_timestamp = Some(std::time::SystemTime::now());
            h.health_score = (h.health_score - 0.1).max(0.0);
        }
    }

    /// Run one Redis command off the runtime workers.
    ///
    /// Acquires a blocking permit asynchronously, then moves the command —
    /// with the permit — into `spawn_blocking`. Moving the permit with the
    /// work is what keeps the concurrency bound honest under cancellation:
    /// a caller that times out and drops its future does not free a slot
    /// while its command is still running on the pool.
    async fn run<T, F>(&self, op: F) -> Result<T, CacheError>
    where
        F: FnOnce(&mut redis::Connection, &Mutex<TierHealth>) -> Result<T, CacheError>
            + Send
            + 'static,
        T: Send + 'static,
    {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| CacheError::TierUnavailable)?;
        let conn = Arc::clone(&self.conn);
        let health = Arc::clone(&self.health);
        let in_flight = Arc::clone(&self.in_flight);
        let peak_in_flight = Arc::clone(&self.peak_in_flight);
        offload(move || {
            // Held for the whole blocking call, including the mutex wait,
            // and released only when the work finishes — even if the caller
            // has already stopped waiting on it.
            let _permit = permit;
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak_in_flight.fetch_max(now, Ordering::SeqCst);
            let result = match conn.lock() {
                Ok(mut guard) => op(&mut guard, &health),
                Err(_) => Err(CacheError::ConfigurationError),
            };
            in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        })
        .await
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
        // discovering it as unexplained latency. The blocking character is
        // declared, and the round trip itself is offloaded to the blocking
        // pool (see the module docs): the flag describes the I/O, the offload
        // is where it runs.
        crate::capability::TierCapability::new(
            BackendKind::Redis,
            crate::capability::CapabilityFlags::SHARED
                | crate::capability::CapabilityFlags::BLOCKING_IO
                | crate::capability::CapabilityFlags::ATOMIC_WRITE_OR_ERROR,
            crate::capability::OperationalState::Healthy,
            crate::capability::DurabilityClass::Delegated,
        )
    }

    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        let key = key.0.to_vec();
        self.run(move |conn, health| {
            let result: Result<Option<Vec<u8>>, redis::RedisError> = conn.get(&key);
            match result {
                Ok(Some(bytes)) => {
                    Self::succeed_in(health);
                    V::decode_bytes(&bytes).map(Some)
                }
                Ok(None) => {
                    Self::succeed_in(health);
                    Ok(None)
                }
                Err(_) => {
                    Self::fail_in(health);
                    Err(CacheError::TierUnavailable)
                }
            }
        })
        .await
    }

    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let key = key.0.to_vec();
        let bytes = value.encode_bytes()?;
        // Saturate at redis u64 seconds; TTL of None uses plain SET.
        let secs: Option<u64> = ttl.map(|d| d.as_secs());
        self.run(move |conn, health| {
            let result: redis::RedisResult<()> = match secs {
                Some(s) => conn.set_ex(key, bytes, s),
                None => conn.set(key, bytes),
            };
            if result.is_ok() {
                Self::succeed_in(health);
                Ok(())
            } else {
                Self::fail_in(health);
                Err(CacheError::TierUnavailable)
            }
        })
        .await
    }

    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError> {
        let key = key.0.to_vec();
        self.run(move |conn, health| {
            let result: redis::RedisResult<()> = conn.del(key);
            if result.is_ok() {
                Self::succeed_in(health);
                Ok(())
            } else {
                Self::fail_in(health);
                Err(CacheError::TierUnavailable)
            }
        })
        .await
    }

    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError> {
        let key = key.0.to_vec();
        self.run(move |conn, health| {
            let result: redis::RedisResult<bool> = conn.exists(key);
            if let Ok(v) = result {
                Self::succeed_in(health);
                return Ok(v);
            }
            Self::fail_in(health);
            Err(CacheError::TierUnavailable)
        })
        .await
    }

    fn health(&self) -> TierHealth {
        self.health
            .lock()
            .map_or_else(|_| TierHealth::default(), |h| h.clone())
    }

    fn tier_id(&self) -> TierId {
        TierId::L3
    }
}
