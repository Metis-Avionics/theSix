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

#[cfg(feature = "redis")]
pub mod l3_redis;
#[cfg(feature = "sled")]
pub mod l4_sled;
pub mod l5_origin;

/// Fail-closed transport policy for the remote backends. Pure URL
/// validation shared by L3/L5/L6; see the module docs for the closures
/// recorded there (notably: L3 `rediss://` is refused — no proven TLS
/// stack for `redis` 0.24).
pub mod tls_policy;

#[cfg(feature = "redis")]
pub use l3_redis::L3RedisBackend;
#[cfg(feature = "sled")]
pub use l4_sled::L4SledBackend;
pub use l5_origin::{L5OriginBackend, OriginFetcher, OriginWriter};

#[cfg(feature = "oxigraph")]
pub mod l5_oxigraph;
#[cfg(feature = "oxigraph")]
pub use l5_oxigraph::L5OxigraphBackend;

#[cfg(feature = "helix")]
pub mod l5_helix;
#[cfg(feature = "helix")]
pub use l5_helix::L5HelixBackend;

#[cfg(feature = "postgres")]
pub mod l6_postgres;
#[cfg(feature = "postgres")]
pub use l6_postgres::L6PostgresBackend;

/// Largest encoded value the manager will admit, in bytes (16 MiB).
///
/// A cache tier holds values, not blobs: a value larger than this belongs in
/// object storage, not in a rung whose capacity is measured in entries. The
/// bound exists so one write cannot exhaust a rung or blow the memory budget
/// of an in-process tier (L0/L4/L5-Oxigraph). It is enforced at admission
/// (`CacheManager::set`, `populate_once`) and fails closed with
/// [`CacheError::ConfigurationError`], never truncates: a truncated value
/// would read back as different data.
pub const MAX_VALUE_SIZE: usize = 16 * 1024 * 1024;

/// A value that can be encoded to and decoded from raw bytes for storage in a
/// real backend. Implementations must round-trip: `from_bytes(to_bytes())`
/// must succeed and yield an equivalent value.
pub trait ByteValue: Clone + Send + Sync + 'static {
    /// Encode the value to bytes. `Err` on serialization failure.
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError>;

    /// Encoded length in bytes, without necessarily materialising the bytes.
    ///
    /// The default implementation encodes and measures; types whose encoded
    /// form is their own bytes (`String`, `Vec<u8>`) override it with a
    /// zero-copy length. Used by the admission bound (`MAX_VALUE_SIZE`) so a
    /// size check does not cost an extra allocation on the write path.
    fn encoded_len(&self) -> Result<usize, CacheError> {
        Ok(self.encode_bytes()?.len())
    }

    /// Decode a value from bytes previously produced by `encode_bytes`.
    /// `Err` on deserialization failure.
    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError>;
}

impl ByteValue for Vec<u8> {
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError> {
        Ok(self.clone())
    }

    fn encoded_len(&self) -> Result<usize, CacheError> {
        Ok(self.len())
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError> {
        Ok(bytes.to_vec())
    }
}

impl ByteValue for String {
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError> {
        Ok(self.as_bytes().to_vec())
    }

    fn encoded_len(&self) -> Result<usize, CacheError> {
        Ok(self.len())
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError> {
        String::from_utf8(bytes.to_vec()).map_err(|_| CacheError::SerializationFailed)
    }
}
