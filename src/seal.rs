//! The seal plane: how [`SignedEntry`] / [`SealedEntry`] ride through
//! [`crate::CacheManager`] and **every** tier, including the local memory rungs.
//!
//! # What sealing means here (the integration decision, recorded)
//!
//! The `pqc` feature is default-on, but a tier stores whatever value type it
//! is generic over — a `SignedEntry` cannot appear in a `CacheTier<String>`
//! by wishing. So the sealed path is a **record plane**: a rung in a sealed
//! manager is a [`SealedTier`] adapter wrapping a tier whose stored type is
//! the signed record (`thesix::crypto::SignedEntry`) itself.
//! [`crate::CacheManager::with_seal`] takes record tiers, installs a keyring
//! handle, wraps every rung in an adapter and then hands the manager its
//! ordinary `CacheTier<V>` surface, where `V: SealPayload` — a value that can
//! encode to and decode from bytes, the same requirement the
//! byte-transporting backends already make.
//!
//! On every write the adapter signs payload + framed key + **generation** +
//! tenant with the construction-time keyring, exactly following
//! `SignedEntry::sign`'s schema. On every read the adapter verifies the
//! signature **before anything is served**, re-opens the record, checks its
//! binding fields, then decodes. A record failing any of those checks is
//! rejected as [`CacheError::Corrupted`] — never served, never dropped
//! silently.
//!
//! # Staleness semantics (precise)
//!
//! A sealed record binds the control-plane generation `G` of its key at the
//! moment the manager signed it — which is the generation the value commits
//! under (`prepare` records the current generation without advancing it;
//! `acquire` advances it *before* the data step; any advance between signing
//! and `commit`/`publish` fails the commit rather than the signature). The
//! record is servable **only while the control plane's generation for that
//! key still equals `G`**:
//!
//! * [`SealedTier`]'s decode-time check compares the record's generation
//!   against the live control plane through the [`SealGenerations`] source the
//!   manager installed;
//! * the manager's post-read recheck re-peeks after the tier read and refuses
//!   when the generation moved across the read window (the manager half of
//!   verify-before-serve; the adapter half ran inside `tier.get`).
//!
//! Therefore `bump_generation` — and every other generation advance
//! (`invalidate`, eviction reservation, an unclean `abort`) — poisons every
//! existing sealed record for that key: the next read reports
//! [`CacheError::Corrupted`] instead of serving. A stale record is garbage; a
//! rung sheds it only when the key is next written there, because the fresh
//! record signed at the new generation reuses the same slot. This is
//! deliberately *stricter* than the unsealed read path, which serves a `Ready`
//! entry regardless of generation drift; sealed mode trades that liveness for
//! the guarantee the `cia.integrity_pqc` clauses demand.
//!
//! # Opt-out
//!
//! [`SealPolicy::Off`] is how an unsealed manager reports sealed-absence, and
//! it always names why. Constructing a plain manager is an explicit choice of
//! an unsealed ladder; constructing a sealed one is `with_seal`. Neither is
//! silent: the mode is visible through
//! [`crate::CacheManager::seal_policy`] and — structurally — in the
//! [`crate::capability::CapabilityFlags::SEALED`] stamp every adapter puts on
//! its rung's capability report.

use std::marker::PhantomData;
use std::sync::Arc;

use crate::control::cachelito::Cachelito;
use crate::crypto::{Keyring, SealedEntry, SignedEntry};
use crate::error::CacheError;
use crate::key::{KeyRef, TENANT_SEPARATOR};
use crate::tier::TierId;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// The construction-time sealing posture of a manager.
///
/// `Off` carries the reason the operator chose it. The reason is not optional:
/// the plain constructors report a fixed one, and any manager built without a
/// keyring says so through [`crate::CacheManager::seal_policy`] — an opt-out
/// that cannot be observed is a silent downgrade of the integrity posture.
#[derive(Clone, Debug)]
pub enum SealPolicy {
    /// Records are signed with the named keyring; `confidentiality` wraps
    /// each payload in an ML-KEM + AEAD `SealedEntry` beneath the signature,
    /// sealed under the same keyring's encapsulation key.
    Keyring {
        /// The signing/verifying and encapsulation/decapsulation key handle.
        keyring: Arc<Keyring>,
        /// Whether payloads are additionally confidentiality-sealed.
        confidentiality: bool,
    },
    /// Sealing is off by decision, and the decision is written down here.
    Off {
        /// Why sealing is not installed on this manager.
        reason: String,
    },
}

impl SealPolicy {
    /// The status a manager built without `with_seal` reports.
    #[must_use]
    pub fn off_predeclared() -> Self {
        let reason = "constructor predates sealing; use CacheManager::with_seal \
                      to install a keyring handle"
            .to_owned();
        // Postcondition of the type itself: an Off posture that failed to name
        // why it is off would be exactly the silent downgrade this enum
        // exists to make impossible.
        debug_assert!(!reason.is_empty(), "an Off posture must name why");
        Self::Off { reason }
    }

    /// Whether this posture seals records at all.
    #[must_use]
    pub const fn is_sealing(&self) -> bool {
        matches!(self, Self::Keyring { .. })
    }
}

/// The generation source the sealed rungs consult.
///
/// Signing binds, and serving compares against, the **control plane's live
/// generation** for the framed key — so the wire between the seal plane and
/// the control plane is this one read. It stays synchronous: `Cachelito` takes
/// and releases its shard guard inside the call and no guard leaves it.
pub trait SealGenerations: Send + Sync {
    /// The generation `framed_key` must be signed and verified under.
    fn generation_of(&self, framed_key: &[u8]) -> u64;
}

/// The manager's source: the control plane itself.
pub struct CachelitoSealSource {
    cachelito: Arc<Cachelito>,
}

impl CachelitoSealSource {
    /// Reads generations from the process's own control plane; the usual
    /// source for a manager that seals its own entries.
    #[must_use]
    pub fn new(cachelito: Arc<Cachelito>) -> Self {
        Self { cachelito }
    }
}

impl SealGenerations for CachelitoSealSource {
    fn generation_of(&self, framed_key: &[u8]) -> u64 {
        self.cachelito.key_generation(framed_key).0
    }
}

/// A value that can ride the sealed plane.
///
/// Identical in shape to [`crate::tier::backends::ByteValue`], restated as a
/// marker so the sealed surface reads independently of the backend story. A
/// blanket impl covers every `ByteValue` (so `String`, `Vec<u8>` and the
/// serde-backed records qualify). A value that cannot produce bytes has no
/// signed-integrity story — the same declared limit its digest story has.
pub trait SealPayload: crate::tier::backends::ByteValue {}

impl<T: crate::tier::backends::ByteValue> SealPayload for T {}

/// One rung of a sealed ladder.
///
/// The adapter owns the **verify-before-serve** obligation for its rung: a
/// record is opened, checked and decoded before it can leave `get`, and every
/// failure — signature, digest, binding fields, generation, torn payload —
/// surfaces as [`CacheError::Corrupted`]. It stores records only; no
/// unsealed value ever reaches the wrapped tier.
pub struct SealedTier<V> {
    /// The record tier this rung fronts. Its stored type is `SignedEntry`;
    /// in confidentiality mode the record's payload is itself a serialized,
    /// AEAD-sealed `SealedEntry`.
    inner: Arc<dyn CacheTier<SignedEntry>>,
    plan: SealPolicy,
    /// The live generation source, installed by the manager from its own
    /// control plane.
    generations: Arc<dyn SealGenerations>,
    _value: PhantomData<fn(&V)>,
}

impl<V> std::fmt::Debug for SealedTier<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No record bytes and no key material can appear here: the inner
        // tier is named only through its own `name()`, and the plan's `Debug`
        // is already redacted by `Keyring`'s.
        let confidentiality = match &self.plan {
            SealPolicy::Keyring {
                confidentiality, ..
            } => *confidentiality,
            SealPolicy::Off { .. } => false,
        };
        f.debug_struct("SealedTier")
            .field("inner", &self.inner.name())
            .field("confidentiality", &confidentiality)
            .finish_non_exhaustive()
    }
}

impl<V> SealedTier<V> {
    /// The keyring handle this rung signs and verifies with.
    ///
    /// Structurally unreachable for an `Off` plan: [`Self::new`] refuses one,
    /// so a live adapter always holds a keyring.
    #[must_use]
    pub fn keyring(&self) -> &Arc<Keyring> {
        let SealPolicy::Keyring { keyring, .. } = &self.plan else {
            unreachable!("SealedTier::new refused an Off plan at construction");
        };
        keyring
    }

    /// Whether this rung additionally confidentiality-seals payloads.
    #[must_use]
    pub fn confidentiality(&self) -> bool {
        match &self.plan {
            SealPolicy::Keyring {
                confidentiality, ..
            } => *confidentiality,
            SealPolicy::Off { .. } => false,
        }
    }
}

impl<V> SealedTier<V>
where
    V: SealPayload,
{
    /// Seal one rung around a tier that stores signed records.
    ///
    /// # Errors
    /// `ConfigurationError` for an [`SealPolicy::Off`] plan: there is no
    /// keyring to verify records with, so a sealed rung cannot exist.
    pub fn new(
        inner: Arc<dyn CacheTier<SignedEntry>>,
        plan: SealPolicy,
        generations: Arc<dyn SealGenerations>,
    ) -> Result<Self, CacheError> {
        if plan.is_sealing() {
            Ok(Self {
                inner,
                plan,
                generations,
                _value: PhantomData,
            })
        } else {
            Err(CacheError::ConfigurationError)
        }
    }

    /// Sign a value into a record bound to `framed_key`, its tenant and the
    /// live generation.
    ///
    /// The generation is read from the control plane via the installed source
    /// at the moment of signing. In the manager's two-phase write that is the
    /// generation the value commits under; a bump landing between signing and
    /// the commit fails the commit — the signature and the control plane can
    /// disagree only about a value that never becomes visible.
    fn seal_value(&self, value: &V, framed_key: &[u8]) -> Result<SignedEntry, CacheError> {
        let generation = self.generations.generation_of(framed_key);
        let tenant = tenant_in_frame(framed_key).ok_or(CacheError::ConfigurationError)?;
        let payload = self.payload_bytes(value, framed_key, tenant, generation)?;
        SignedEntry::sign(
            self.keyring(),
            payload,
            framed_key.to_vec(),
            generation,
            tenant.to_owned(),
        )
        .map_err(CacheError::from)
    }

    /// Encode the value, adding the ML-KEM/AEAD layer in confidentiality mode.
    fn payload_bytes(
        &self,
        value: &V,
        framed_key: &[u8],
        tenant: &str,
        generation: u64,
    ) -> Result<Vec<u8>, CacheError> {
        let plain = value.encode_bytes()?;
        if !self.confidentiality() {
            // Sign-only mode: the signed payload is the encoded value itself.
            return Ok(plain);
        }
        let keyring = self.keyring();
        let mut sealed = keyring.seal(
            &plain,
            keyring.kem_encapsulation_key_bytes(),
            keyring.ml_kem_suite(),
            keyring.key_id().to_owned(),
            keyring.version(),
        )?;
        // Mirror the binding fields into the inner record. They are covered
        // twice: by the outer signature over the serialized record, and again
        // at reopen, where a mismatch with the outer fields is a corruption
        // signal rather than an ambiguity.
        tenant.clone_into(&mut sealed.tenant);
        sealed.key = framed_key.to_vec();
        sealed.generation = generation;
        serde_json::to_vec(&sealed).map_err(|_| CacheError::SerializationFailed)
    }

    /// Verify-before-serve: open a record read back from the rung.
    ///
    /// Order, per `[pqc.signed_entry]`: signature — which binds the payload
    /// digest, key, tenant, generation, `key_id`, `version` and alg — then the
    /// digest consistency inside the same verify, then the binding-field
    /// equality, then the AEAD open in confidentiality mode, then decode.
    /// Every failure is the same loud typed error.
    fn open_record(&self, record: &SignedEntry, framed_key: &[u8]) -> Result<V, CacheError> {
        record
            .verify(self.keyring())
            .map_err(|_| CacheError::Corrupted)?;
        let tenant = tenant_in_frame(framed_key).ok_or(CacheError::Corrupted)?;
        if record.key != framed_key || record.tenant != tenant {
            return Err(CacheError::Corrupted);
        }
        if record.generation != self.generations.generation_of(framed_key) {
            // Staleness is a corruption verdict by decision: a generation bump
            // invalidates every record signed before it, and the read is loud
            // about it — never a silent miss, never the old value.
            return Err(CacheError::Corrupted);
        }
        self.decode_payload(record)
    }

    /// Decode a verified record's payload, opening the confidentiality layer.
    fn decode_payload(&self, record: &SignedEntry) -> Result<V, CacheError> {
        if !self.confidentiality() {
            return V::decode_bytes(&record.payload);
        }
        let sealed: SealedEntry =
            serde_json::from_slice(&record.payload).map_err(|_| CacheError::Corrupted)?;
        // The inner record carries the same binding fields the outer signature
        // certified; disagreeing bytes are exactly what tampering leaves.
        if sealed.generation != record.generation || sealed.key != record.key {
            return Err(CacheError::Corrupted);
        }
        let plain = self
            .keyring()
            .open(&sealed)
            .map_err(|_| CacheError::Corrupted)?;
        V::decode_bytes(&plain)
    }
}

/// The tenant prefix of a framed key, or `None` when the frame is not one.
///
/// A tenant cannot contain the separator byte (`IdentityContext` rejects it),
/// so the first `0x00` is the frame boundary and everything before it is the
/// tenant. An empty tenant frames as an empty prefix and parses back as the
/// empty string — round-tripped, not invented.
#[must_use]
pub fn tenant_in_frame(framed_key: &[u8]) -> Option<&str> {
    let end = framed_key.iter().position(|b| *b == TENANT_SEPARATOR)?;
    core::str::from_utf8(&framed_key[..end]).ok()
}

#[async_trait::async_trait]
impl<V> CacheTier<V> for SealedTier<V>
where
    V: SealPayload + Send + Sync + 'static,
{
    fn name(&self) -> String {
        format!("sealed-{}", self.inner.name())
    }

    fn backend(&self) -> BackendKind {
        self.inner.backend()
    }

    fn capability(&self) -> crate::capability::TierCapability {
        let mut cap = self.inner.capability();
        cap.flags |= crate::capability::CapabilityFlags::SEALED;
        cap
    }

    fn health(&self) -> TierHealth {
        self.inner.health()
    }

    fn tier_id(&self) -> TierId {
        self.inner.tier_id()
    }

    fn eviction_candidate(&self) -> Option<crate::integrity::KeyAddress> {
        self.inner.eviction_candidate()
    }

    fn remove_if_address(&self, address: crate::integrity::KeyAddress) -> Result<bool, CacheError> {
        self.inner.remove_if_address(address)
    }

    fn capacity(&self) -> Option<usize> {
        self.inner.capacity()
    }

    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        let Some(record) = self.inner.get(key).await? else {
            return Ok(None);
        };
        Ok(Some(self.open_record(&record, key.0)?))
    }

    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<std::time::Duration>,
    ) -> Result<(), CacheError> {
        let record = self.seal_value(&value, key.0)?;
        self.inner.set(key, record, ttl).await
    }

    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError> {
        self.inner.remove(key).await
    }

    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError> {
        self.inner.contains(key).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{MlDsaSuite, MlKemSuite};
    use crate::key::frame_tenant_key;
    use crate::tier::l0::L0Stub;

    fn handle(id: &str) -> Arc<Keyring> {
        Arc::new(Keyring::generate_with(id, 1, MlDsaSuite::MlDsa87, MlKemSuite::MlKem1024).unwrap())
    }

    struct FixedSource(u64);

    impl SealGenerations for FixedSource {
        fn generation_of(&self, _framed_key: &[u8]) -> u64 {
            self.0
        }
    }

    fn record_tier() -> Arc<dyn CacheTier<SignedEntry>> {
        Arc::new(L0Stub::<SignedEntry>::new())
    }

    fn sealed_mode() -> SealPolicy {
        SealPolicy::Keyring {
            keyring: handle("seal-unit"),
            confidentiality: false,
        }
    }

    fn framed(tenant: &str, key: &str) -> std::rc::Rc<Vec<u8>> {
        let mut buf = [0u8; 512];
        let n = frame_tenant_key(tenant, key.as_bytes(), &mut buf).unwrap();
        std::rc::Rc::new(buf[..n].to_vec())
    }

    /// The frame parses back to the tenant that framed it — the property the
    /// record's `tenant` binding field relies on.
    #[test]
    fn tenant_prefix_round_trips_through_the_frame() {
        assert_eq!(tenant_in_frame(b"tenant-a\x00key"), Some("tenant-a"));
        assert_eq!(tenant_in_frame(b"\x00key"), Some(""));
        assert_eq!(tenant_in_frame(b"no-separator"), None);
    }

    #[test]
    fn an_off_plan_cannot_build_a_sealed_rung() {
        let plan = SealPolicy::Off {
            reason: "test".to_owned(),
        };
        let err =
            SealedTier::<String>::new(record_tier(), plan, Arc::new(FixedSource(1))).unwrap_err();
        assert_eq!(err, CacheError::ConfigurationError);
    }

    #[tokio::test]
    async fn a_written_record_verifies_and_decodes_at_the_same_generation() {
        let tier =
            SealedTier::<String>::new(record_tier(), sealed_mode(), Arc::new(FixedSource(3)))
                .unwrap();
        let key = framed("t", "k");
        let key_ref = KeyRef(key.as_slice());

        tier.set(&key_ref, "payload".to_owned(), None)
            .await
            .unwrap();
        let served = tier.get(&key_ref).await.unwrap();
        assert_eq!(served, Some("payload".to_owned()));
        assert!(
            tier.capability()
                .flags
                .contains(crate::capability::CapabilityFlags::SEALED),
            "a sealed rung must stamp SEALED on its own capability report"
        );
    }

    /// Staleness is a corruption verdict: sign at 3 with the control plane at
    /// 3, then read with the control plane having moved to 4. The read must
    /// be loud, never a miss, never the old value.
    #[tokio::test]
    async fn a_generation_move_rejects_the_record_loudly() {
        let records = record_tier();
        let key = framed("t", "k");
        let key_ref = KeyRef(key.as_slice());

        let writer =
            SealedTier::<String>::new(records.clone(), sealed_mode(), Arc::new(FixedSource(3)))
                .unwrap();
        writer
            .set(&key_ref, "payload".to_owned(), None)
            .await
            .unwrap();
        let served = writer.get(&key_ref).await.unwrap();
        assert_eq!(served, Some("payload".to_owned()));

        let drifted = SealedTier::<String>::new(
            records,
            SealPolicy::Keyring {
                keyring: writer.keyring().clone(),
                confidentiality: false,
            },
            Arc::new(FixedSource(4)),
        )
        .unwrap();
        let err = drifted
            .get(&KeyRef(key.as_slice()))
            .await
            .expect_err("the staleness read fails loudly");
        assert_eq!(err, CacheError::Corrupted);
    }
}
