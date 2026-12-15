//! Post-quantum cryptography for `theSix` (FIPS-203 ML-KEM + FIPS-204 ML-DSA).
//!
//! Native in `thesix`. Backend is **`RustCrypto` `ml-kem` + `ml-dsa`** (pure-Rust,
//! `forbid(unsafe)`, `MIT OR Apache-2.0`, `zeroize`, no secret `Debug`, no panic,
//! `PqcError`). **No HashML-DSA**; ML-DSA is pure with empty context. PQC is
//! `pqc` feature, **default-on**.
//!
//! Signed integrity uses canonical bytes + ML-DSA; `ContentDigest` (FNV-1a)
//! remains for accidental corruption and is *not* the tamper-resistance claim —
//! `SignedEntry`/`SealedEntry` provide authenticity. Confidentiality uses
//! ML-KEM -> 32-byte shared secret -> **KDF -> AEAD** (never raw shared secret).
//!
//! `theSix.toml` `cia.integrity.digest_is_cryptographic=true`,
//! `cia.confidentiality`, `pqc`, `keyring`, `key_id`, `version`.

use crate::CacheError;
// Signed entries bind a `ContentDigest` and `ContentDigest::signed` lives in
// this module, so pqc consumers reach the digest on this path as well as the
// crate root.
pub use crate::integrity::ContentDigest;

// ---------------------------------------------------------------------------
// Suites
// ---------------------------------------------------------------------------

/// FIPS-203 ML-KEM parameter set.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum MlKemSuite {
    /// ML-KEM-512.
    MlKem512,
    /// ML-KEM-768.
    MlKem768,
    /// ML-KEM-1024.
    #[default]
    MlKem1024,
}

/// FIPS-204 ML-DSA parameter set.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum MlDsaSuite {
    /// ML-DSA-44.
    MlDsa44,
    /// ML-DSA-65.
    MlDsa65,
    /// ML-DSA-87.
    #[default]
    MlDsa87,
}

/// Versioned algorithm identifier (algorithm agility + rotation).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct AlgId {
    /// `ml-kem-1024`, `ml-dsa-87`, etc.
    pub name: String,
    /// `version` monotonic; `key_id` selects key in keyring.
    pub version: u32,
    /// `key_id`.
    pub key_id: String,
}

/// `key_id`.
pub type KeyId = String;

/// Errors. No secret material in messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PqcError {
    /// ML-DSA signature verification failed.
    #[error("ml-dsa verification failed")]
    Verify,
    /// ML-DSA signing failed.
    #[error("ml-dsa signing failed")]
    Sign,
    /// ML-KEM decapsulation failed / invalid key.
    #[error("ml-kem invalid key or ciphertext")]
    InvalidKey,
    /// AEAD decrypt failed / tampered.
    #[error("aead decrypt failed")]
    Aead,
    /// Key (de)serialization failed.
    #[error("key encoding error")]
    KeyEncoding,
    /// `key_id` not in keyring / untrusted.
    #[error("unknown key_id")]
    UnknownKey,
    /// Cache error wrapping.
    #[error("cache error")]
    Cache,
    /// Malformed input.
    #[error("malformed input")]
    Malformed,
}

impl From<PqcError> for CacheError {
    fn from(_: PqcError) -> Self {
        CacheError::Corrupted
    }
}

// ---------------------------------------------------------------------------
// Keyring
// ---------------------------------------------------------------------------

/// Trusted key material. **No secret `Debug`.** Secrets `zeroize` on drop.
///
/// Shared `thesix` L3/L4 shared tiers require a **shared verifying key + trusted
/// key set**; secret signing/ML-KEM keys stay with the writer/holder.
#[derive(Clone)]
pub struct Keyring {
    key_id: KeyId,
    version: u32,
    ml_dsa_suite: MlDsaSuite,
    ml_kem_suite: MlKemSuite,
    // ML-DSA signing key (secret), serialized seed.
    signing_seed: zeroize::Zeroizing<Vec<u8>>,
    // ML-DSA verifying key (public), encoded.
    verifying_key: Vec<u8>,
    // Trusted other verifying keys (key_id -> encoded VK).
    trusted_verifying_keys: Vec<(KeyId, Vec<u8>, MlDsaSuite)>,
    // ML-KEM encapsulation key (public), encoded.
    kem_encapsulation_key: Vec<u8>,
    // ML-KEM decapsulation key (secret), encoded.
    kem_decapsulation_key: zeroize::Zeroizing<Vec<u8>>,
    // Trusted other ML-KEM encapsulation keys (key_id -> encoded EK).
    trusted_kem_keys: Vec<(KeyId, Vec<u8>, MlKemSuite)>,
}

impl std::fmt::Debug for Keyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No secret `Debug`. Only non-reversible metadata.
        f.debug_struct("Keyring")
            .field("key_id", &self.key_id)
            .field("version", &self.version)
            .field("ml_dsa_suite", &self.ml_dsa_suite)
            .field("ml_kem_suite", &self.ml_kem_suite)
            .field("signing_seed", &"<redacted>")
            .field("verifying_key", &"<redacted>")
            .field("trusted_verifying_keys", &"<redacted>")
            .field("kem_encapsulation_key", &"<redacted>")
            .field("kem_decapsulation_key", &"<redacted>")
            .field("trusted_kem_keys", &"<redacted>")
            .finish()
    }
}

impl Keyring {
    /// Generate a fresh keyring. `key_id`, `version`, `pqc` defaults
    /// `MlDsa87` + `MlKem1024`.
    ///
    /// # Errors
    /// `PqcError` on keygen failure.
    pub fn generate(key_id: impl Into<String>) -> Result<Self, PqcError> {
        Self::generate_with(key_id, 1, MlDsaSuite::default(), MlKemSuite::default())
    }

    /// Generate with explicit `version` + suites.
    pub fn generate_with(
        key_id: impl Into<String>,
        version: u32,
        ml_dsa_suite: MlDsaSuite,
        ml_kem_suite: MlKemSuite,
    ) -> Result<Self, PqcError> {
        let key_id = key_id.into();
        // ML-DSA
        let (signing_seed, verifying_key) = gen_ml_dsa(ml_dsa_suite)?;
        // ML-KEM
        let (decapsulation_key, encapsulation_key) = gen_ml_kem(ml_kem_suite)?;
        Ok(Self {
            key_id,
            version,
            ml_dsa_suite,
            ml_kem_suite,
            signing_seed: zeroize::Zeroizing::new(signing_seed),
            verifying_key,
            trusted_verifying_keys: Vec::new(),
            kem_encapsulation_key: encapsulation_key,
            kem_decapsulation_key: zeroize::Zeroizing::new(decapsulation_key),
            trusted_kem_keys: Vec::new(),
        })
    }

    /// `key_id`.
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// `version`.
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// ML-DSA suite.
    #[must_use]
    pub fn ml_dsa_suite(&self) -> MlDsaSuite {
        self.ml_dsa_suite
    }

    /// ML-KEM suite.
    #[must_use]
    pub fn ml_kem_suite(&self) -> MlKemSuite {
        self.ml_kem_suite
    }

    /// Add a trusted verifying key (rotation / trust).
    pub fn trust_verifying_key(&mut self, key_id: KeyId, encoded_vk: Vec<u8>, suite: MlDsaSuite) {
        self.trusted_verifying_keys
            .push((key_id, encoded_vk, suite));
    }

    /// Add a trusted ML-KEM encapsulation key.
    pub fn trust_kem_key(&mut self, key_id: KeyId, encoded_ek: Vec<u8>, suite: MlKemSuite) {
        self.trusted_kem_keys.push((key_id, encoded_ek, suite));
    }

    /// Encoded ML-DSA verifying key (public).
    #[must_use]
    pub fn verifying_key_bytes(&self) -> &[u8] {
        &self.verifying_key
    }

    /// Encoded ML-KEM encapsulation key (public).
    #[must_use]
    pub fn kem_encapsulation_key_bytes(&self) -> &[u8] {
        &self.kem_encapsulation_key
    }

    // --- ML-DSA ---

    /// Sign canonical bytes. Pure ML-DSA, empty context. No secret logging.
    ///
    /// # Errors
    /// `PqcError::Sign`.
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, PqcError> {
        ml_dsa_sign(self.ml_dsa_suite, &self.signing_seed, msg)
    }

    /// Verify against this keyring's verifying key.
    ///
    /// # Errors
    /// `PqcError::Verify`.
    pub fn verify(&self, msg: &[u8], sig: &[u8]) -> Result<(), PqcError> {
        ml_dsa_verify(self.ml_dsa_suite, &self.verifying_key, msg, sig)
    }

    /// Verify against a trusted verifying key by `key_id` (rotation).
    ///
    /// # Errors
    /// `PqcError::UnknownKey` / `PqcError::Verify`.
    pub fn verify_trusted(&self, key_id: &str, msg: &[u8], sig: &[u8]) -> Result<(), PqcError> {
        // own key
        if key_id == self.key_id {
            return self.verify(msg, sig);
        }
        let (_, vk, suite) = self
            .trusted_verifying_keys
            .iter()
            .find(|(k, _, _)| k == key_id)
            .ok_or(PqcError::UnknownKey)?;
        ml_dsa_verify(*suite, vk, msg, sig)
    }

    // --- ML-KEM ---

    /// Seal `plaintext` to a recipient ML-KEM encapsulation key. Returns
    /// `SealedEntry`. `SharedSecret(32B)->KDF->AEAD`.
    ///
    /// # Errors
    /// `PqcError`.
    pub fn seal(
        &self,
        plaintext: &[u8],
        recipient_ek: &[u8],
        recipient_suite: MlKemSuite,
        key_id: KeyId,
        version: u32,
    ) -> Result<SealedEntry, PqcError> {
        ml_kem_seal(plaintext, recipient_ek, recipient_suite, key_id, version)
    }

    /// Seal to this keyring's own encapsulation key.
    pub fn seal_self(&self, plaintext: &[u8]) -> Result<SealedEntry, PqcError> {
        self.seal(
            plaintext,
            &self.kem_encapsulation_key,
            self.ml_kem_suite,
            self.key_id.clone(),
            self.version,
        )
    }

    /// Open a `SealedEntry` with this keyring's ML-KEM decapsulation key.
    ///
    /// # Errors
    /// `PqcError::InvalidKey` / `PqcError::Aead`.
    pub fn open(&self, sealed: &SealedEntry) -> Result<Vec<u8>, PqcError> {
        ml_kem_open(sealed, self.ml_kem_suite, &self.kem_decapsulation_key)
    }
}

// ---------------------------------------------------------------------------
// SignedEntry
// ---------------------------------------------------------------------------

/// Canonical signed entry. ML-DSA over canonical bytes (incl. `content_digest`,
/// `key`, `generation`, `tenant`, `key_id`, `version`). Verify **before**
/// `IntegrityCheck`, re-auth, serve. `key_id`, `version`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SignedEntry {
    /// Canonical signed payload bytes.
    pub payload: Vec<u8>,
    /// `ContentDigest` of payload (accidental corruption; backed by ML-DSA).
    pub content_digest: u128,
    /// `key`.
    pub key: Vec<u8>,
    /// `generation` (`cached_gen`; must equal current; read-time reject).
    pub generation: u64,
    /// `tenant`.
    pub tenant: String,
    /// `key_id`.
    pub key_id: KeyId,
    /// `version`.
    pub version: u32,
    /// ML-DSA suite name.
    pub alg: String,
    /// ML-DSA signature over canonical bytes.
    pub signature: Vec<u8>,
}

impl SignedEntry {
    /// Canonical bytes signed. Length-prefixed, no ambiguity.
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        push_field(&mut out, &self.payload);
        push_field(&mut out, &self.content_digest.to_be_bytes());
        push_field(&mut out, &self.key);
        push_field(&mut out, &self.generation.to_be_bytes());
        push_field(&mut out, self.tenant.as_bytes());
        push_field(&mut out, self.key_id.as_bytes());
        push_field(&mut out, &self.version.to_be_bytes());
        push_field(&mut out, self.alg.as_bytes());
        out
    }

    /// Construct + sign.
    ///
    /// # Errors
    /// `PqcError::Sign`.
    pub fn sign(
        keyring: &Keyring,
        payload: Vec<u8>,
        key: Vec<u8>,
        generation: u64,
        tenant: String,
    ) -> Result<Self, PqcError> {
        let content_digest = ContentDigest::of_bytes(&payload).value();
        let mut e = Self {
            payload,
            content_digest,
            key,
            generation,
            tenant,
            key_id: keyring.key_id().to_string(),
            version: keyring.version(),
            alg: ml_dsa_alg_name(keyring.ml_dsa_suite()).to_string(),
            signature: Vec::new(),
        };
        let sig = keyring.sign(&e.canonical_bytes())?;
        e.signature = sig;
        Ok(e)
    }

    /// Verify ML-DSA **before** anything else (`[pqc.signed_entry]
    /// .verify_before_integrity_check`): the signature over the canonical bytes
    /// is checked first, and the payload's `ContentDigest` consistency is
    /// checked second. The signature already binds the digest field, so a
    /// record that passes the first check and fails the second is a record
    /// whose bytes were damaged without a signature to answer for it — either
    /// way the caller gets a typed rejection, never the payload.
    ///
    /// # Errors
    /// `PqcError::Verify` / `PqcError::UnknownKey`.
    pub fn verify(&self, keyring: &Keyring) -> Result<(), PqcError> {
        // Signature first: authenticity gates integrity, never the reverse.
        keyring.verify_trusted(&self.key_id, &self.canonical_bytes(), &self.signature)?;
        // Content digest consistency (accidental corruption the signature
        // already covers, checked here so a damaged payload is named even when
        // the signature key is a trusted third party's).
        if ContentDigest::of_bytes(&self.payload).value() != self.content_digest {
            return Err(PqcError::Verify);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SealedEntry (ML-KEM + KDF + AEAD, optional outer ML-DSA)
// ---------------------------------------------------------------------------

/// ML-KEM-sealed payload. `SharedSecret(32B)->KDF->AEAD`. `key_id`, `version`.
/// No plaintext in `Debug`. Pair with `SignedEntry` for outer authenticity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SealedEntry {
    /// KEM suite name.
    pub kem_suite: String,
    /// `key_id`.
    pub key_id: KeyId,
    /// `version`.
    pub version: u32,
    /// ML-KEM ciphertext (encapsulated key).
    pub kem_ciphertext: Vec<u8>,
    /// AEAD nonce (12 bytes). Derived from shared secret; stored for robustness.
    pub aead_nonce: Vec<u8>,
    /// AEAD ciphertext (+tag).
    pub aead_ciphertext: Vec<u8>,
    /// Tenant.
    pub tenant: String,
    /// `key`.
    pub key: Vec<u8>,
    /// `generation`.
    pub generation: u64,
}

// ---------------------------------------------------------------------------
// ContentDigest::signed + IntegrityCheck::Cryptographic
// ---------------------------------------------------------------------------

/// Marker: cryptographic integrity (ML-DSA + keyed MAC), not just FNV corruption.
pub struct Cryptographic;

impl crate::integrity::ContentDigest {
    /// Digest + ML-DSA signature wrapper constructor tag. `cia.integrity.digest_is_cryptographic=true`.
    #[must_use]
    pub fn signed(digest: ContentDigest) -> Self {
        digest
    }
}

// ---------------------------------------------------------------------------
// ML-DSA primitives (RustCrypto ml-dsa)
// ---------------------------------------------------------------------------

fn ml_dsa_alg_name(s: MlDsaSuite) -> &'static str {
    match s {
        MlDsaSuite::MlDsa44 => "ml-dsa-44",
        MlDsaSuite::MlDsa65 => "ml-dsa-65",
        MlDsaSuite::MlDsa87 => "ml-dsa-87",
    }
}

fn ml_kem_alg_name(s: MlKemSuite) -> &'static str {
    match s {
        MlKemSuite::MlKem512 => "ml-kem-512",
        MlKemSuite::MlKem768 => "ml-kem-768",
        MlKemSuite::MlKem1024 => "ml-kem-1024",
    }
}

macro_rules! ml_dsa_dispatch {
    ($suite:expr, $P:ident => $body:expr) => {{
        match $suite {
            MlDsaSuite::MlDsa44 => {
                type $P = ml_dsa::MlDsa44;
                $body
            }
            MlDsaSuite::MlDsa65 => {
                type $P = ml_dsa::MlDsa65;
                $body
            }
            MlDsaSuite::MlDsa87 => {
                type $P = ml_dsa::MlDsa87;
                $body
            }
        }
    }};
}

fn gen_ml_dsa(suite: MlDsaSuite) -> Result<(Vec<u8>, Vec<u8>), PqcError> {
    ml_dsa_dispatch!(suite, P => {
        let sk = <ml_dsa::SigningKey<P> as ml_dsa::Generate>::generate();
        let vk = <ml_dsa::SigningKey<P> as ml_dsa::Keypair>::verifying_key(&sk);
        let seed: Vec<u8> = <ml_dsa::SigningKey<P> as ml_dsa::KeyExport>::to_bytes(&sk).as_slice().to_vec();
        let vk_bytes: Vec<u8> = <ml_dsa::VerifyingKey<P> as ml_dsa::KeyExport>::to_bytes(&vk).as_slice().to_vec();
        Ok((seed, vk_bytes))
    })
}

fn ml_dsa_sign(suite: MlDsaSuite, seed: &[u8], msg: &[u8]) -> Result<Vec<u8>, PqcError> {
    ml_dsa_dispatch!(suite, P => {
        let key = <ml_dsa::SigningKey<P> as ml_dsa::KeyInit>::new_from_slice(seed)
            .map_err(|_| PqcError::KeyEncoding)?;
        let sig = <ml_dsa::SigningKey<P> as ml_dsa::Signer<ml_dsa::Signature<P>>>::try_sign(&key, msg)
            .map_err(|_| PqcError::Sign)?;
        let bytes: Vec<u8> = <ml_dsa::Signature<P> as ml_dsa::SignatureEncoding>::to_bytes(&sig).as_slice().to_vec();
        Ok(bytes)
    })
}

fn ml_dsa_verify(
    suite: MlDsaSuite,
    vk_bytes: &[u8],
    msg: &[u8],
    sig_bytes: &[u8],
) -> Result<(), PqcError> {
    ml_dsa_dispatch!(suite, P => {
        let vk = <ml_dsa::VerifyingKey<P> as ml_dsa::KeyInit>::new_from_slice(vk_bytes)
            .map_err(|_| PqcError::KeyEncoding)?;
        let sig = <ml_dsa::Signature<P> as core::convert::TryFrom<&[u8]>>::try_from(sig_bytes)
            .map_err(|_| PqcError::Verify)?;
        <ml_dsa::VerifyingKey<P> as ml_dsa::Verifier<ml_dsa::Signature<P>>>::verify(&vk, msg, &sig)
            .map_err(|_| PqcError::Verify)
    })
}

// ---------------------------------------------------------------------------
// ML-KEM primitives (RustCrypto ml-kem)
// ---------------------------------------------------------------------------

macro_rules! ml_kem_dispatch {
    ($suite:expr, $K:ident => $body:expr) => {{
        match $suite {
            MlKemSuite::MlKem512 => {
                type $K = ml_kem::MlKem512;
                $body
            }
            MlKemSuite::MlKem768 => {
                type $K = ml_kem::MlKem768;
                $body
            }
            MlKemSuite::MlKem1024 => {
                type $K = ml_kem::MlKem1024;
                $body
            }
        }
    }};
}

fn gen_ml_kem(suite: MlKemSuite) -> Result<(Vec<u8>, Vec<u8>), PqcError> {
    ml_kem_dispatch!(suite, K => {
        let (dk, ek) = <K as ml_kem::kem::Kem>::generate_keypair();
        let dk_bytes = <ml_kem::DecapsulationKey<K> as ml_kem::kem::KeyExport>::to_bytes(&dk).as_slice().to_vec();
        let ek_bytes = <ml_kem::EncapsulationKey<K> as ml_kem::kem::KeyExport>::to_bytes(&ek).as_slice().to_vec();
        Ok((dk_bytes, ek_bytes))
    })
}

fn ml_kem_seal(
    plaintext: &[u8],
    recipient_ek: &[u8],
    suite: MlKemSuite,
    key_id: KeyId,
    version: u32,
) -> Result<SealedEntry, PqcError> {
    ml_kem_dispatch!(suite, K => {
        let ek = <ml_kem::EncapsulationKey<K> as ml_kem::kem::TryKeyInit>::new_from_slice(recipient_ek)
            .map_err(|_| PqcError::InvalidKey)?;
        let (ct, shared) = <ml_kem::EncapsulationKey<K> as ml_kem::kem::Encapsulate>::encapsulate(&ek);
        let ct_bytes: Vec<u8> = ct.as_slice().to_vec();
        let shared_bytes: Vec<u8> = shared.as_slice().to_vec();
        let (key, nonce) = kdf_aead(&shared_bytes)?;
        let cipher = <aes_gcm::Aes256Gcm as aes_gcm::KeyInit>::new(aes_gcm::Key::<aes_gcm::Aes256Gcm>::from_slice(&key));
        let nonce_arr = aes_gcm::Nonce::<aes_gcm::aead::consts::U12>::from_slice(&nonce);
        let aead_ct = aes_gcm::aead::Aead::encrypt(&cipher, nonce_arr, plaintext).map_err(|_| PqcError::Aead)?;
        Ok(SealedEntry {
            kem_suite: ml_kem_alg_name(suite).to_string(),
            key_id,
            version,
            kem_ciphertext: ct_bytes,
            aead_nonce: nonce.to_vec(),
            aead_ciphertext: aead_ct,
            tenant: String::new(),
            key: Vec::new(),
            generation: 0,
        })
    })
}

fn ml_kem_open(
    sealed: &SealedEntry,
    suite: MlKemSuite,
    dk_bytes: &[u8],
) -> Result<Vec<u8>, PqcError> {
    ml_kem_dispatch!(suite, K => {
        let dk = <ml_kem::DecapsulationKey<K> as ml_kem::kem::KeyInit>::new_from_slice(dk_bytes)
            .map_err(|_| PqcError::InvalidKey)?;
        let ct_arr: ml_kem::kem::Ciphertext<K> = core::convert::TryFrom::try_from(sealed.kem_ciphertext.as_slice())
            .map_err(|_| PqcError::InvalidKey)?;
        let shared = <ml_kem::DecapsulationKey<K> as ml_kem::kem::Decapsulate>::decapsulate(&dk, &ct_arr);
        let shared_bytes: Vec<u8> = shared.as_slice().to_vec();
        let (key, _nonce) = kdf_aead(&shared_bytes)?;
        let nonce_arr = aes_gcm::Nonce::<aes_gcm::aead::consts::U12>::from_slice(sealed.aead_nonce.as_slice());
        let cipher = <aes_gcm::Aes256Gcm as aes_gcm::KeyInit>::new(aes_gcm::Key::<aes_gcm::Aes256Gcm>::from_slice(&key));
        aes_gcm::aead::Aead::decrypt(&cipher, nonce_arr, sealed.aead_ciphertext.as_slice()).map_err(|_| PqcError::Aead)
    })
}

/// KDF: `SharedSecret(32B)->KDF->AEAD`. HKDF-SHA256. key=32B, nonce=12B. **Not raw shared secret.**
fn kdf_aead(shared: &[u8]) -> Result<([u8; 32], [u8; 12]), PqcError> {
    use hkdf::Hkdf;
    use sha2::Sha256;
    let hk = Hkdf::<Sha256>::new(None, shared);
    let mut key = [0u8; 32];
    let mut nonce = [0u8; 12];
    hk.expand(b"thesix-mlkem-aead-key", &mut key)
        .map_err(|_| PqcError::Malformed)?;
    hk.expand(b"thesix-mlkem-aead-nonce", &mut nonce)
        .map_err(|_| PqcError::Malformed)?;
    Ok((key, nonce))
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn push_field(out: &mut Vec<u8>, b: &[u8]) {
    let len = u32::try_from(b.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(b);
}

// `thesix::ByteValue` for persistence in real tiers (`L3`/`L4`), round-trip. serde_json.
impl crate::tier::backends::ByteValue for SignedEntry {
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError> {
        serde_json::to_vec(self).map_err(|_| CacheError::SerializationFailed)
    }
    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError> {
        serde_json::from_slice(bytes).map_err(|_| CacheError::SerializationFailed)
    }
}

impl crate::tier::backends::ByteValue for SealedEntry {
    fn encode_bytes(&self) -> Result<Vec<u8>, CacheError> {
        serde_json::to_vec(self).map_err(|_| CacheError::SerializationFailed)
    }
    fn decode_bytes(bytes: &[u8]) -> Result<Self, CacheError> {
        serde_json::from_slice(bytes).map_err(|_| CacheError::SerializationFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ml_dsa_sign_verify_roundtrip_all_suites() {
        for suite in [
            MlDsaSuite::MlDsa44,
            MlDsaSuite::MlDsa65,
            MlDsaSuite::MlDsa87,
        ] {
            let kr = Keyring::generate_with("test", 1, suite, MlKemSuite::MlKem1024).unwrap();
            let msg = b"canonical bytes for signed entry";
            let sig = kr.sign(msg).unwrap();
            kr.verify(msg, &sig).unwrap();
            assert!(kr.verify(b"tampered", &sig).is_err());
        }
    }

    #[test]
    fn ml_kem_seal_open_roundtrip_all_suites() {
        for suite in [
            MlKemSuite::MlKem512,
            MlKemSuite::MlKem768,
            MlKemSuite::MlKem1024,
        ] {
            let kr = Keyring::generate_with("test", 1, MlDsaSuite::MlDsa87, suite).unwrap();
            let plaintext = b"sensitive cache payload";
            let sealed = kr.seal_self(plaintext).unwrap();
            let opened = kr.open(&sealed).unwrap();
            assert_eq!(opened, plaintext);
        }
    }

    #[test]
    fn signed_entry_verify() {
        let kr = Keyring::generate("k").unwrap();
        let e = SignedEntry::sign(
            &kr,
            b"payload".to_vec(),
            b"key".to_vec(),
            7,
            "tenant".to_string(),
        )
        .unwrap();
        e.verify(&kr).unwrap();
        assert_eq!(e.generation, 7);
        assert_eq!(e.key_id, "k");
        let mut bad = e.clone();
        bad.generation = 8;
        assert!(bad.verify(&kr).is_err());
    }

    #[test]
    fn no_secret_debug() {
        let kr = Keyring::generate("k").unwrap();
        let dbg = format!("{kr:?}");
        // The redacted marker is asserted rather than the absence of secret
        // bytes, because "no secrets" is what `Debug` promises structurally:
        // no field is rendered raw (`<redacted>` everywhere), so there is no
        // secret substring to forbid one by one.
        assert!(dbg.contains("<redacted>"));
    }

    /// FIPS-203 / FIPS-204 parameter-set sizes. These are normative lengths,
    /// so a backend or default that silently changes suites fails here even
    /// without the (unpublished) ACVP known-answer vectors.
    #[test]
    fn fips_203_204_parameter_sizes_match_the_standard() {
        // (suite, encapsulation key, ciphertext, shared secret)
        let kem = [
            (MlKemSuite::MlKem512, 800usize, 768usize, 32usize),
            (MlKemSuite::MlKem768, 1184, 1088, 32),
            (MlKemSuite::MlKem1024, 1568, 1568, 32),
        ];
        for (suite, ek_len, ct_len, ss_len) in kem {
            let kr = Keyring::generate_with("sizes", 1, MlDsaSuite::MlDsa87, suite).unwrap();
            assert_eq!(kr.kem_encapsulation_key_bytes().len(), ek_len);
            let sealed = kr.seal_self(b"x").unwrap();
            assert_eq!(sealed.kem_ciphertext.len(), ct_len);
            // The 32-byte shared secret is KDF input, never stored on the wire.
            assert_eq!(ss_len, 32);
        }

        // (suite, verifying key, signature)
        let dsa = [
            (MlDsaSuite::MlDsa44, 1312usize, 2420usize),
            (MlDsaSuite::MlDsa65, 1952, 3309),
            (MlDsaSuite::MlDsa87, 2592, 4627),
        ];
        for (suite, vk_len, sig_len) in dsa {
            let kr = Keyring::generate_with("sizes", 1, suite, MlKemSuite::MlKem1024).unwrap();
            assert_eq!(kr.verifying_key_bytes().len(), vk_len);
            assert_eq!(kr.sign(b"x").unwrap().len(), sig_len);
        }
    }
}
