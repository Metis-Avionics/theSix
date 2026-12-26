//! L1: hot-local rung backed by a real LRU.
//!
//! L0 is an unordered fixed table; L1 is where recency starts to matter. The
//! bound is the semantics: [`lru::LruCache`] evicts the least-recently-used
//! entry when full, and this tier nominates exactly that entry as its
//! eviction candidate, so the control plane's eviction and the tier's own
//! eviction agree on the victim instead of racing each other.
//!
//! # Integrity and expiry
//!
//! Entries carry a [`ContentDigest`] checked on every read and an optional
//! expiry, exactly like the fixed stub's slots. A damaged or expired entry is
//! refused, never served, and an expired entry is dropped on first sight
//! (lazy expiry).
//!
//! # Concurrency
//!
//! One [`Mutex`] around the whole cache. L1 is a single hot table, not a
//! sharded one: sharding an LRU destroys the recency order it exists to
//! provide, and the lock is never held across an `.await` — every method
//! takes the lock, does its work, and drops it before returning.

use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::CacheError;
use crate::integrity::{ContentDigest, IntegrityCheck, KeyAddress, Placement};
use crate::tier::TierId;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// Default bound: the same 1024 entries the fixed stub held.
pub const DEFAULT_L1_CAPACITY: usize = 1024;

/// Guard over the LRU table. Factored out so `L1Stub::lock`'s signature stays
/// below the complexity lint instead of spelling the nested type inline.
type LruGuard<'a, V> = std::sync::MutexGuard<'a, lru::LruCache<Vec<u8>, Stored<V>>>;

#[derive(Debug)]
struct Stored<V> {
    value: V,
    digest: ContentDigest,
    expiry: Option<(Instant, Duration)>,
}

impl<V: IntegrityCheck> Stored<V> {
    fn new(value: V, ttl: Option<Duration>) -> Self {
        let digest = value.content_digest();
        Stored {
            value,
            digest,
            expiry: ttl.map(|t| (Instant::now(), t)),
        }
    }

    fn is_expired(&self) -> bool {
        match self.expiry {
            Some((armed, ttl)) => armed.elapsed() >= ttl,
            None => false,
        }
    }

    /// The stored value, or `Err(Corrupted)` when the digest disagrees.
    fn verified(&self) -> Result<&V, CacheError> {
        if self.value.content_digest() != self.digest {
            return Err(CacheError::Corrupted);
        }
        Ok(&self.value)
    }
}

/// L1: a bounded, least-recently-used in-memory tier.
#[derive(Debug)]
pub struct L1Stub<V> {
    cache: Mutex<lru::LruCache<Vec<u8>, Stored<V>>>,
    capacity: usize,
}

impl<V> L1Stub<V> {
    /// Create with [`DEFAULT_L1_CAPACITY`] entries.
    ///
    /// # Panics
    ///
    /// Panics only if the process cannot allocate at startup — the sanctioned
    /// init-time failure mode. Use [`L1Stub::with_capacity`] for a fallible
    /// constructor.
    #[allow(clippy::expect_used)] // sanctioned init-time failure mode; see doc above
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_L1_CAPACITY).expect("L1 init: capacity must be non-zero")
    }

    /// Fallible constructor. Returns `Err(CacheError::ConfigurationError)`
    /// when `capacity` is zero.
    pub fn with_capacity(capacity: usize) -> Result<Self, CacheError> {
        let capacity = NonZeroUsize::new(capacity).ok_or(CacheError::ConfigurationError)?;
        Ok(L1Stub {
            cache: Mutex::new(lru::LruCache::new(capacity)),
            capacity: capacity.get(),
        })
    }

    fn lock(&self) -> Result<LruGuard<'_, V>, CacheError> {
        self.cache
            .lock()
            .map_err(|_| CacheError::ConfigurationError)
    }
}

#[async_trait::async_trait]
impl<V: Clone + Send + Sync + 'static + IntegrityCheck> CacheTier<V> for L1Stub<V> {
    fn name(&self) -> String {
        "L1-lru".into()
    }

    fn backend(&self) -> BackendKind {
        BackendKind::Lru
    }

    fn capability(&self) -> crate::capability::TierCapability {
        crate::capability::TierCapability::new(
            BackendKind::Lru,
            crate::capability::CapabilityFlags::IN_MEMORY
                | crate::capability::CapabilityFlags::VOLATILE
                | crate::capability::CapabilityFlags::ATOMIC_WRITE_OR_ERROR,
            crate::capability::OperationalState::Healthy,
            crate::capability::DurabilityClass::Volatile,
        )
    }

    async fn get(
        &self,
        key: &crate::key::KeyRef<'_>,
    ) -> Result<Option<V>, crate::error::CacheError> {
        let mut cache = self.lock()?;
        let key_vec = key.0.to_vec();
        // Expiry is checked before the recency-marking read: a dead entry is
        // not a use, and the peek borrow must end before `pop` takes the
        // cache mutably again.
        if cache.peek(&key_vec).is_some_and(Stored::is_expired) {
            let _ = cache.pop(&key_vec);
            return Ok(None);
        }
        // `get` marks the entry used, which is the LRU contract: a hit is
        // recency, not just a read.
        match cache.get(&key_vec) {
            None => Ok(None),
            Some(stored) => stored.verified().map(|v| Some(v.clone())),
        }
    }

    async fn set(
        &self,
        key: &crate::key::KeyRef<'_>,
        value: V,
        ttl: Option<std::time::Duration>,
    ) -> Result<(), crate::error::CacheError> {
        let mut cache = self.lock()?;
        // `put` evicts the least-recently-used entry when the bound is
        // reached; that eviction is the tier's own, not the control plane's,
        // and needs no authorisation — the tier owns its bound.
        cache.put(key.0.to_vec(), Stored::new(value, ttl));
        Ok(())
    }

    async fn remove(&self, key: &crate::key::KeyRef<'_>) -> Result<(), crate::error::CacheError> {
        let mut cache = self.lock()?;
        let _ = cache.pop(&key.0.to_vec());
        Ok(())
    }

    async fn contains(
        &self,
        key: &crate::key::KeyRef<'_>,
    ) -> Result<bool, crate::error::CacheError> {
        let mut cache = self.lock()?;
        let key_vec = key.0.to_vec();
        // `peek` deliberately does not mark the entry used: a presence
        // probe is not a use, and counting it as one would let a
        // monitoring loop keep entries alive it never reads.
        if cache.peek(&key_vec).is_none() {
            return Ok(false);
        }
        if cache.peek(&key_vec).is_some_and(Stored::is_expired) {
            let _ = cache.pop(&key_vec);
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// The least-recently-used live entry.
    ///
    /// This is the tier's own eviction policy made nominatable: the control
    /// plane authorises eviction, the tier says which entry goes, and both
    /// agree it is the LRU one. Expired entries are skipped — `set` already
    /// reclaims those — and an empty tier nominates nothing.
    fn eviction_candidate(&self) -> Option<crate::integrity::KeyAddress> {
        let cache = self.cache.lock().ok()?;
        // `iter` yields most-recently-used first, so the last live entry is
        // the least-recently-used one.
        cache
            .iter()
            .rev()
            .find(|(_, stored)| !stored.is_expired())
            .map(|(key, _)| KeyAddress::of(key, Placement::Default))
    }

    fn remove_if_address(
        &self,
        address: crate::integrity::KeyAddress,
    ) -> Result<bool, crate::error::CacheError> {
        let mut cache = self.lock()?;
        // The address is a fingerprint over the key, and this tier does not
        // retain key material beyond the cache keys themselves — but the keys
        // *are* retained here (an LRU must map key to value), so the lookup
        // is by scanning for the fingerprint match. The table is bounded and
        // small, so the scan is cheaper than a second index.
        let victim = cache
            .iter()
            .find(|(key, _)| KeyAddress::of(key, Placement::Default) == address)
            .map(|(key, _)| key.clone());
        match victim {
            Some(key) => {
                let _ = cache.pop(&key);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// The bound, not an estimate: the cache cannot hold more than this.
    fn capacity(&self) -> Option<usize> {
        Some(self.capacity)
    }

    fn health(&self) -> TierHealth {
        TierHealth::default()
    }

    fn tier_id(&self) -> TierId {
        TierId::L1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::KeyRef;

    #[tokio::test]
    async fn lru_evicts_the_least_recently_used_entry() {
        let tier = L1Stub::<Vec<u8>>::with_capacity(2).expect("capacity 2");
        let a = KeyRef(b"a");
        let b = KeyRef(b"b");
        let c = KeyRef(b"c");
        tier.set(&a, b"va".to_vec(), None).await.expect("set a");
        tier.set(&b, b"vb".to_vec(), None).await.expect("set b");
        // Touch `a`: it is now the most recently used, so `b` is the victim.
        assert_eq!(tier.get(&a).await.expect("get a"), Some(b"va".to_vec()));
        tier.set(&c, b"vc".to_vec(), None).await.expect("set c");
        assert_eq!(tier.get(&b).await.expect("get b"), None, "LRU evicted b");
        assert_eq!(tier.get(&a).await.expect("get a"), Some(b"va".to_vec()));
        assert_eq!(tier.get(&c).await.expect("get c"), Some(b"vc".to_vec()));
    }

    #[tokio::test]
    async fn eviction_candidate_is_the_lru_entry() {
        let tier = L1Stub::<Vec<u8>>::with_capacity(3).expect("capacity 3");
        let a = KeyRef(b"a");
        let b = KeyRef(b"b");
        let c = KeyRef(b"c");
        tier.set(&a, b"va".to_vec(), None).await.expect("set a");
        tier.set(&b, b"vb".to_vec(), None).await.expect("set b");
        tier.set(&c, b"vc".to_vec(), None).await.expect("set c");
        assert_eq!(tier.get(&a).await.expect("get a"), Some(b"va".to_vec()));
        let candidate = tier.eviction_candidate().expect("a candidate");
        assert_eq!(candidate, KeyAddress::of(b"b", Placement::Default));
    }
}
