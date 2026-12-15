//! The single error type for every manager operation.
//!
//! `CacheError` is deliberately `Copy` and `#[non_exhaustive]`: Copy because
//! errors carry no payload (key and value material is never in an error
//! message), `#[non_exhaustive]` so a consumer has to handle future conditions.

use thiserror::Error;

/// What a cache operation concluded with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CacheError {
    /// The request carried no usable identity (`CacheContext::anonymous` where
    /// an authenticated principal is required).
    #[error("unauthenticated")]
    Unauthenticated,

    /// Identity was usable but the policy refused the operation for it (wrong
    /// tenant, insufficient role).
    #[error("unauthorized")]
    Unauthorized,

    /// A rung was referenced or selected but cannot be reached: not compiled
    /// in, bound but down, or never implemented. The capability API exists so
    /// a caller can distinguish those three ahead of time.
    #[error("tier unavailable")]
    TierUnavailable,

    /// A write whose outcome is unknown: the backend may have stored the bytes
    /// and may not have, and it cannot say which.
    ///
    /// This is a distinct condition from every other error here, because it is the
    /// only one where the caller's next action depends on the *data plane* rather
    /// than on the control plane. A definite failure — a full tier, a rejected
    /// write — provably stored nothing, so there is nothing to clean up and
    /// deleting the key would destroy the value already there. An indeterminate
    /// failure may have overwritten a good value with one nobody authorised, so
    /// the key has to go before the intent is released.
    ///
    /// Conflating the two is what made a failed write either leak a value or
    /// destroy a good one, depending on which mistake was made.
    #[error("write outcome indeterminate")]
    WriteIndeterminate,

    /// The policy explicitly refused the operation (not auth, not capacity --
    /// policy's own decision, e.g. fail-closed on a degraded rung).
    #[error("policy denied")]
    PolicyDenied,

    /// A positive answer is required by the operation (`get`, `exists`) and the
    /// key was absent. Distinguishing "absent" as an error keeps `Result`
    /// uniform across the manager's API; callers use `Miss` to branch.
    #[error("cache miss")]
    Miss,

    /// The fetch a population ran on this key's behalf failed; the entry is
    /// left `Failed` and the next reader may retry the population.
    #[error("population failed")]
    PopulationFailed,

    /// The operation exceeded its configured time budget (see
    /// `CacheManager::with_timeout`).
    #[error("timeout")]
    Timeout,

    /// The operation was cancelled before it could conclude; the intent was
    /// released and generation advanced rather than restored over an unknown
    /// rung state.
    #[error("cancelled")]
    Cancelled,

    /// A write or commit referenced a generation that is no longer the entry's
    /// current one; the caller reads fresh state and may re-prepare.
    #[error("stale generation")]
    StaleGeneration,

    /// A write lost the commit race on its own rung more times than the race
    /// budget allows, so it stopped retrying rather than spinning.
    ///
    /// This is deliberately distinct from [`CacheError::StaleGeneration`].
    /// Losing one race is a benign optimistic-concurrency outcome that `set`
    /// absorbs by re-preparing; only the *budget* running out is a condition a
    /// caller may want to see. It is also deliberately not a rung-level error:
    /// it says nothing about whether the rung can take the write, so the ladder
    /// walk does not treat it as a reason to descend.
    ///
    /// The payload-free message is load-bearing: `cia.confidentiality
    /// .payload_in_error_messages` requires that an error never carry key or
    /// value material, and the `security` gate proves it.
    #[error("write contended")]
    WriteContended,

    /// Stored bytes could not be decoded by the backend codec. Distinct from
    /// [`CacheError::Corrupted`]: this means "undecodable", not "wrong bytes".
    #[error("serialization failed")]
    SerializationFailed,

    /// A configuration value was rejected at construction or validation time,
    /// before any rung was contacted.
    #[error("configuration error")]
    ConfigurationError,
    /// A fixed-capacity tier is full.
    ///
    /// Was reported as `ConfigurationError`, which is a category error: a full
    /// table is a runtime condition reached under load, not a misconfiguration,
    /// and a caller reacting to it as the latter will treat a busy cache as a
    /// fatal deployment fault.
    #[error("tier capacity exhausted")]
    CapacityExhausted,

    /// Stored bytes did not match their integrity digest, or a backend returned
    /// a record too short to carry one.
    ///
    /// Distinct from `SerializationFailed` on purpose: that variant means "I
    /// could not decode this", while this means "this is not the record I
    /// wrote". Collapsing them is how silent corruption becomes a decode
    /// error the caller retries past, and the caller retries because it
    /// believes the next read will succeed.
    #[error("integrity check failed")]
    Corrupted,

    /// An in-flight commit intent exists for this key: a write reached the
    /// `prepare` phase and did not reach `commit` or `abort`.
    ///
    /// Surfacing this rather than reading as `Miss` is what makes
    /// `partial_commit_visible = false` checkable. A read of a `Prepared` entry
    /// is a miss, but recovery-visible diagnostics are not, so the manager can
    /// tell "nothing is stored" apart from "something was started".
    #[error("uncommitted write intent present")]
    UncommittedIntent,
}
