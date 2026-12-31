//! Value codec for real tier backends.
//!
//! The in-memory tier stubs store `V` directly. Real backends (Redis, sled,
//! origin HTTP) transport and persist **bytes**, so they require a codec to
//! serialize and deserialize `V`. This module provides that codec without
//! changing the core `CacheTier<V>` contract: backends are generic over
//! `V: ByteValue`.
//!
//! A value that is already bytes (`Vec<u8>`) satisfies `ByteValue` with a
//! zero-copy pass-through. Other value types can implement `ByteValue` via a
//! serde-based wrapper of the application's choosing.

use crate::error::CacheError;

/// Runs a synchronous backend operation on Tokio's blocking pool.
///
/// Backends whose storage engine is synchronous — a `redis` round trip, a
/// `sled` call, an `oxigraph` store operation — declare
/// [`CapabilityFlags::BLOCKING_IO`](crate::capability::CapabilityFlags::BLOCKING_IO):
/// the work blocks whatever thread performs it. Performed inline in an
/// `async fn`, it blocks a runtime worker for the duration — for a network
/// backend, potentially for as long as the server takes to answer — and no
/// caller-side timeout can preempt work already running on a worker.
/// `spawn_blocking` moves the call to the blocking pool, whose threads exist
/// to be blocked on; runtime workers stay free, and a caller's timeout can
/// fire while the work runs.
///
/// Cancellation semantics, stated plainly: dropping the future this returns
/// (or a timeout expiring around it) stops the *wait*, not the work. A
/// closure that has already started runs to completion on the blocking pool
/// and its result is discarded. Nothing here claims a timeout aborts
/// blocking work that is already running.
#[cfg(any(feature = "redis", feature = "sled", feature = "oxigraph"))]
pub(crate) async fn offload<T, F>(op: F) -> Result<T, CacheError>
where
    F: FnOnce() -> Result<T, CacheError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|_| CacheError::TierUnavailable)?
}

#[cfg(feature = "redis")]
pub mod l3_redis;
#[cfg(feature = "sled")]
pub mod l4_sled;
pub mod l5_origin;

#[cfg(feature = "redis")]
pub use l3_redis::L3RedisBackend;
#[cfg(feature = "sled")]
pub use l4_sled::L4SledBackend;
pub use l5_origin::{L5OriginBackend, OriginFetcher, OriginWriter};

#[cfg(feature = "oxigraph")]
pub mod l5_oxigraph;
#[cfg(feature = "oxigraph")]
pub use l5_oxigraph::L5OxigraphBackend;

/// A value that can be encoded to and decoded from raw bytes for storage in a
/// real backend. Implementations must round-trip: `from_bytes(to_bytes())`
/// must succeed and yield an equivalent value.
pub trait ByteValue: Clone + Send + Sync + 'static {
    /// Encode the value to bytes. `Err` on serialization failure.
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError>;

    /// Decode a value from bytes previously produced by `encode_bytes`.
    /// `Err` on deserialization failure.
    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError>;
}

impl ByteValue for Vec<u8> {
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError> {
        Ok(self.clone())
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError> {
        Ok(bytes.to_vec())
    }
}

impl ByteValue for String {
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError> {
        Ok(self.as_bytes().to_vec())
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError> {
        String::from_utf8(bytes.to_vec()).map_err(|_| CacheError::SerializationFailed)
    }
}
