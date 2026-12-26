//! L6 Postgres authority backend, via sqlx.
//!
//! The authority rung is the system of record. Everything about this tier
//! follows from that one fact, and the manager enforces most of it — this
//! backend only has to not undermine it:
//!
//! * **Never blind-written.** `CacheManager::set` refuses any write whose
//!   policy decision lands on the authority rung, and `remove` skips it.
//!   Writes reach this tier only through the owning repository, which then
//!   invalidates downward. The trait `set` below exists because `CacheTier`
//!   requires it; the owning-repository path is
//!   [`L6PostgresBackend::write_authoritative`], which is generation-guarded
//!   and is the only write this backend's documentation blesses.
//! * **Never invalidated.** Same manager rule, same reason: removing the
//!   authority row deletes the record of truth.
//! * **Generation-guarded.** Every row carries a monotonic `generation`,
//!   bumped on every write. A stale generation never overwrites a newer one:
//!   `write_authoritative` compares-and-swaps on it and reports
//!   [`CacheError::StaleGeneration`] on mismatch, which is the
//!   `acid.consistency.stale_generation_may_overwrite_newer_generation =
//!   false` clause made executable.
//!
//! # Schema
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS thesix_authority (
//!     key        BYTEA PRIMARY KEY,
//!     tenant_id  TEXT NOT NULL DEFAULT '',
//!     value      BYTEA NOT NULL,
//!     generation BIGINT NOT NULL DEFAULT 1,
//!     expiry_ms  BIGINT NOT NULL DEFAULT 0,
//!     updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
//! );
//! ```
//!
//! `key` is the framed key bytes (`KeyRef`), not the application key: the
//! tenant framing the manager applies is part of the identity, and storing
//! the framed bytes keeps tenant isolation a property of the row, not of
//! the caller's discipline. `tenant_id` is the tenant derived from those
//! framed bytes (everything before the first `0x00` separator — the
//! derivation is a pure function of the framed key, so the backend needs
//! no tenant plumbed through a second channel). `expiry_ms` is an absolute deadline in
//! milliseconds since the Unix epoch, or `0` for "never"; reads lazily
//! delete expired rows. `generation` is this backend's own per-key counter
//! for the owning repository's compare-and-swap — it is *not* the control
//! plane's generation, which lives in `Cachelito` and is a different
//! counter over a different lifetime.
//!
//! # TLS (feature `tls`)
//!
//! With the `tls` feature, sqlx is built with `tls-rustls-aws-lc-rs`
//! (rustls 0.23 over aws-lc-rs — the only sqlx TLS stack that can offer
//! the hybrid `X25519MLKEM768` key exchange; the default `tls-rustls` is
//! ring and is not used). A URL demanding TLS (`sslmode=require`,
//! `verify-ca`, `verify-full`) then negotiates it; without the feature
//! such a URL is still rejected at connect time as `ConfigurationError`
//! rather than negotiated down to plaintext. A remote host (anything but
//! loopback) with `sslmode=disable` / `prefer` / absent is likewise
//! refused: remote plaintext is closed. Loopback plaintext stays allowed
//! as the local-dev boundary (see
//! [`crate::tier::backends::tls_policy`]).
//!
//! TLS 1.3-only is enforced by this backend, not by sqlx: sqlx 0.8.6
//! builds its rustls client with `with_safe_default_protocol_versions()`
//! (TLS 1.2 + 1.3), so after connecting with TLS demanded, `connect`
//! checks `pg_stat_ssl` for the live session and refuses the pool unless
//! it is TLSv1.3. A server that only offers TLS 1.2 cannot serve this
//! backend. Operators should additionally set
//! `ssl_min_protocol_version = 'TLSv1.3'` server-side so the server
//! itself refuses older versions.
//!
//! Certificate verification: `sslmode=verify-full` (recommended) verifies
//! the server certificate and hostname against the CA given by
//! `sslrootcert` in the URL (sqlx also loads the Mozilla roots). Never
//! use `sslmode=require` in production: it encrypts without verifying
//! who you are talking to.
//!
//! # Tenant isolation — `tenant_id` + row-level security
//!
//! `thesix_authority` carries a `tenant_id` column, populated from the
//! framed key on every write, and every query in this backend scopes on
//! both the key *and* `tenant_id`. On top of that the table has row-level
//! security enabled and **forced** (`FORCE ROW LEVEL SECURITY`, so it
//! applies to the table owner too, not only to unprivileged roles), with a
//! single policy:
//!
//! ```sql
//! CREATE POLICY tenant_isolation ON thesix_authority
//!   USING (tenant_id = current_setting('app.tenant_id', true))
//!   WITH CHECK (tenant_id = current_setting('app.tenant_id', true));
//! ```
//!
//! Each operation runs inside one transaction that first does
//! `SELECT set_config('app.tenant_id', $1, true)` (`SET LOCAL` scope), so
//! the policy sees exactly the tenant the framed key names. Two layers,
//! both fail-closed:
//!
//! * The `WHERE tenant_id = $tenant` clause enforces isolation even where
//!   RLS does not apply at all — a superuser connection bypasses RLS
//!   unconditionally, and the in-repo live tests connect as one.
//! * The RLS policy enforces it for every other role, including the table
//!   owner, so a future least-privilege app role that somehow issues a
//!   query without the tenant predicate still sees only its own rows.
//!
//! A missing `app.tenant_id` setting reads as `''` (the `missing_ok`
//! argument), so an operation that forgot to set it can only ever see
//! tenant-`''` rows — never another tenant's. The empty tenant is also
//! what an unframed key maps to (see `tenant_of`): direct backend callers
//! that bypass the manager and pass a raw application key get the legacy
//! unframed namespace, which is exactly the namespace the pre-`tenant_id`
//! schema already had. The manager always frames, so production traffic
//! never lands there.
//!
//! Migration: `connect` runs `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`
//! plus a backfill that derives `tenant_id` from existing rows' framed
//! keys, so a table created by an earlier version of this backend gains
//! the column and the policy without a manual migration. The backfill
//! only touches rows whose `tenant_id` is still `''` and whose key
//! contains the separator; a row whose key has no separator keeps `''`,
//! which is the correct label for an unframed key.
//!
//! # Verification status
//!
//! Verified live. A native PostgreSQL 16.16 server runs in this
//! environment (cluster `main`, database `thesix`), and this code has run
//! against it: connect + schema + `tenant_id` migration, `write_authoritative`
//! CAS generations 1 → 2, a stale-generation write correctly rejected with
//! `StaleGeneration`, `read_authoritative`, `generation_of`, `contains`,
//! `get`, and `remove` — plus cross-tenant isolation: two tenants writing
//! the same application key each read back only their own value, and a
//! `remove` under one tenant leaves the other's row untouched. The in-repo
//! live test `test_l6_postgres_live_authority_roundtrip` in
//! `tests/backends.rs` (gated behind `THESIX_PG_URL`) exercises the same
//! path including the cross-tenant check; re-run it on clean merged main
//! before citing it as certification.
//!
//! Durability across a restart is still unproven by a test: the schema
//! statement is idempotent, but no test has yet read a value back from a
//! restarted Postgres. That is why the capability stays `Delegated`, never
//! `Verified`, until a restart round-trip test exists.

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::CacheError;
use crate::key::KeyRef;
use crate::tier::TierId;
use crate::tier::backends::ByteValue;
use crate::tier::backends::tls_policy::validate_pg_url;
use crate::tier::tier_trait::{BackendKind, CacheTier, TierHealth};

/// Schema for the authority table. `CREATE TABLE IF NOT EXISTS` so a
/// restart against an existing database is a no-op, not a migration.
const ENSURE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS thesix_authority (
    key BYTEA PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT '',
    value BYTEA NOT NULL,
    generation BIGINT NOT NULL DEFAULT 1,
    expiry_ms BIGINT NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
)";

/// Migration for tables created before `tenant_id` existed: add the column,
/// backfill it from the framed key bytes (tenant = bytes before the first
/// `0x00` separator), then enable and force row-level security with the
/// single `tenant_isolation` policy. Each statement is idempotent, so
/// `connect` can run them on every connect. The policy is dropped and
/// recreated rather than `CREATE POLICY IF NOT EXISTS` (which Postgres does
/// not offer), so a stale policy definition can never survive a reconnect.
const MIGRATE_TENANT_ID: &[&str] = &[
    "ALTER TABLE thesix_authority ADD COLUMN IF NOT EXISTS tenant_id TEXT NOT NULL DEFAULT ''",
    "UPDATE thesix_authority SET tenant_id = convert_from(substring(key from 1 for position('\\x00'::bytea in key) - 1), 'UTF8') WHERE tenant_id = '' AND position('\\x00'::bytea in key) > 0",
    "ALTER TABLE thesix_authority ENABLE ROW LEVEL SECURITY",
    "ALTER TABLE thesix_authority FORCE ROW LEVEL SECURITY",
    "DROP POLICY IF EXISTS tenant_isolation ON thesix_authority",
    "CREATE POLICY tenant_isolation ON thesix_authority USING (tenant_id = current_setting('app.tenant_id', true)) WITH CHECK (tenant_id = current_setting('app.tenant_id', true))",
];

const NO_EXPIRY: i64 = 0;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(i64::MAX, |d| {
            i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
        })
}

/// An L6 tier backed by Postgres, the authority node.
pub struct L6PostgresBackend<V> {
    pool: sqlx::PgPool,
    health: Mutex<TierHealth>,
    _marker: std::marker::PhantomData<V>,
}

impl<V> std::fmt::Debug for L6PostgresBackend<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L6PostgresBackend").finish_non_exhaustive()
    }
}

impl<V: ByteValue> L6PostgresBackend<V> {
    /// The tenant owning a framed key: bytes before the first `0x00`.
    /// Unframed/non-UTF8 keys are refused (failopen sweep), not mapped to
    /// the shared empty tenant.
    fn tenant_of<'k>(key: &KeyRef<'k>) -> Result<&'k str, CacheError> {
        // Unframed or non-UTF8-tenant keys are refused, not mapped to the
        // shared empty tenant: that mapping let any direct caller land in
        // (and read) the legacy namespace RLS treats as tenant ''.
        let pos = key
            .0
            .iter()
            .position(|b| *b == crate::key::TENANT_SEPARATOR)
            .ok_or(CacheError::ConfigurationError)?;
        // A framed-but-empty tenant (`\0key`, from an authenticated
        // principal with no tenant) lands in the same legacy '' namespace
        // the unframed refusal above exists to close, shared by every
        // tenantless caller. Refuse it at the authority rung.
        if pos == 0 {
            return Err(CacheError::ConfigurationError);
        }
        std::str::from_utf8(&key.0[..pos]).map_err(|_| CacheError::ConfigurationError)
    }

    /// Begin a transaction authorized for one tenant for RLS: `SET LOCAL`
    /// (via `set_config(..., true)`) makes
    /// `current_setting('app.tenant_id')` return this tenant for the
    /// transaction only, so the `tenant_isolation` policy sees it and the
    /// setting can never leak to another checkout of the pooled
    /// connection. The caller commits (or drops, rolling back) the returned
    /// transaction. The name is deliberate: this is the authorization step
    /// of every L6 operation, and the `tenant_isolation` policy is the
    /// enforcement — a transaction that skipped it would see only
    /// tenant-`''` rows.
    async fn authorize_tenant_tx(
        &self,
        tenant: &str,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, CacheError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|_| CacheError::TierUnavailable)?;
        sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .map_err(|_| CacheError::TierUnavailable)?;
        Ok(tx)
    }

    /// Connect to Postgres at `url` and ensure the authority schema exists.
    ///
    /// `url` is a Postgres connection string, e.g.
    /// `postgres://user:pass@localhost:5432/thesix`. Only the runtime query
    /// API is used — no `query!` macros — so compiling needs no live
    /// database; the check happens here, at connect time.
    ///
    /// Fail-closed transport (see the module docs): a URL demanding TLS
    /// without the `tls` feature is refused; a remote host without TLS is
    /// refused; and when TLS is demanded, the live session is checked
    /// against `pg_stat_ssl` and the pool is refused unless it is TLSv1.3.
    /// A refused URL or a non-TLS-1.3 session is `ConfigurationError`.
    ///
    /// # Errors
    ///
    /// Returns `Err(CacheError::ConfigurationError)` when the URL is
    /// refused by the transport policy or the session is not TLS 1.3, and
    /// `Err(CacheError::TierUnavailable)` when the server cannot be reached
    /// or the schema cannot be created.
    pub async fn connect(url: &str) -> Result<Self, CacheError> {
        let tls_demanded = validate_pg_url(url, cfg!(feature = "tls"))?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .connect(url)
            .await
            .map_err(|_| CacheError::TierUnavailable)?;
        if tls_demanded {
            // Enforce TLS 1.3 on the live session before creating any
            // schema: a pool that negotiated TLS 1.2 (or plaintext, if the
            // server allowed it) is dropped here, not used.
            Self::enforce_tls13(&pool).await?;
        }
        sqlx::query(ENSURE_SCHEMA)
            .execute(&pool)
            .await
            .map_err(|_| CacheError::TierUnavailable)?;
        for statement in MIGRATE_TENANT_ID {
            sqlx::query(statement)
                .execute(&pool)
                .await
                .map_err(|_| CacheError::TierUnavailable)?;
        }
        Ok(L6PostgresBackend {
            pool,
            health: Mutex::new(TierHealth::default()),
            _marker: std::marker::PhantomData,
        })
    }

    /// Enforce TLS 1.3 on a freshly connected pool.
    ///
    /// sqlx's rustls client allows TLS 1.2 as well as 1.3, so the version
    /// is proven on the live session: `pg_stat_ssl` reports the version
    /// the server actually negotiated for this backend. Anything other
    /// than `ssl = true, version = 'TLSv1.3'` — including a missing row,
    /// which must never be read as "probably fine" — is
    /// `ConfigurationError` and the caller drops the pool.
    async fn enforce_tls13(pool: &sqlx::PgPool) -> Result<(), CacheError> {
        let row = sqlx::query_as::<_, (bool, Option<String>)>(
            "SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        )
        .fetch_optional(pool)
        .await
        .map_err(|_| CacheError::TierUnavailable)?;
        match row {
            Some((true, Some(version))) if version == "TLSv1.3" => Ok(()),
            _ => Err(CacheError::ConfigurationError),
        }
    }

    /// The owning repository's write: compare-and-swap on `generation`.
    ///
    /// `expected` is the generation the caller read (`None` for "this key
    /// must not exist yet"). The write lands only when the stored
    /// generation still matches, and bumps it by one. A mismatch is
    /// [`CacheError::StaleGeneration`]: the caller's view of the record is
    /// out of date, and overwriting it would be a stale generation
    /// overwriting a newer one — the exact failure the authority rung
    /// exists to prevent.
    ///
    /// Returns the new generation on success.
    ///
    /// # Errors
    ///
    /// `StaleGeneration` on a generation mismatch (including "expected
    /// absent, but a row exists"), `TierUnavailable` when Postgres cannot
    /// be reached.
    pub async fn write_authoritative(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<Duration>,
        expected: Option<i64>,
    ) -> Result<i64, CacheError> {
        let payload = value.encode_bytes()?;
        let expiry = ttl.map_or(NO_EXPIRY, |t| {
            now_millis()
                .saturating_add(i64::try_from(t.as_millis()).unwrap_or(i64::MAX))
                .max(1)
        });
        let tenant = Self::tenant_of(key)?;
        // One transaction: the RLS setting and the write see each other,
        // and the write commits only with the tenant scope attached. A
        // stale-generation return drops the transaction (rollback), which
        // is the correct outcome — nothing was written.
        let mut tx = self.authorize_tenant_tx(tenant).await?;
        let new_generation = match expected {
            None => {
                let row: Option<(i64,)> = sqlx::query_as(
                    "INSERT INTO thesix_authority (key, tenant_id, value, generation, expiry_ms) \
                     VALUES ($1, $2, $3, 1, $4) ON CONFLICT (key) DO NOTHING \
                     RETURNING generation",
                )
                .bind(key.0)
                .bind(tenant)
                .bind(payload)
                .bind(expiry)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| CacheError::TierUnavailable)?;
                match row {
                    Some((generation,)) => {
                        self.succeed();
                        generation
                    }
                    None => return Err(CacheError::StaleGeneration),
                }
            }
            Some(expected) => {
                let row: Option<(i64,)> = sqlx::query_as(
                    "UPDATE thesix_authority SET value = $2, generation = $3, \
                     expiry_ms = $4, tenant_id = $6, updated_at = now() \
                     WHERE key = $1 AND generation = $5 AND tenant_id = $6 RETURNING generation",
                )
                .bind(key.0)
                .bind(payload)
                .bind(expected.checked_add(1).ok_or(CacheError::StaleGeneration)?)
                .bind(expiry)
                .bind(expected)
                .bind(tenant)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| CacheError::TierUnavailable)?;
                match row {
                    Some((generation,)) => {
                        self.succeed();
                        generation
                    }
                    None => return Err(CacheError::StaleGeneration),
                }
            }
        };
        tx.commit().await.map_err(|_| CacheError::TierUnavailable)?;
        Ok(new_generation)
    }

    /// The owning repository's read: the value and its generation.
    ///
    /// Returns `Ok(None)` for a missing or expired key. An expired row is
    /// deleted best-effort, as in `get`.
    ///
    /// # Errors
    ///
    /// `TierUnavailable` when Postgres cannot be reached,
    /// `SerializationFailed` when the stored bytes do not decode.
    pub async fn read_authoritative(
        &self,
        key: &KeyRef<'_>,
    ) -> Result<Option<(V, i64)>, CacheError> {
        match self.read_row(key).await? {
            None => Ok(None),
            Some((value, generation, _expiry)) => Ok(Some((value, generation))),
        }
    }

    /// The stored generation for a key, or `None` when the key is absent.
    /// Exposed so the owning repository can read-then-CAS without going
    /// through the value.
    ///
    /// # Errors
    ///
    /// `TierUnavailable` when Postgres cannot be reached.
    pub async fn generation_of(&self, key: &KeyRef<'_>) -> Result<Option<i64>, CacheError> {
        // Via read_row so an expired row reports absent, not its generation.
        Ok(self
            .read_row(key)
            .await?
            .map(|(_, generation, _)| generation))
    }

    /// Read the raw row: value, generation, expiry. Shared by `get`,
    /// `contains` and `read_authoritative` so they cannot disagree about
    /// whether a record is valid. Expired rows are deleted best-effort and
    /// reported as absent.
    async fn read_row(&self, key: &KeyRef<'_>) -> Result<Option<(V, i64, i64)>, CacheError> {
        let tenant = Self::tenant_of(key)?;
        let mut tx = self.authorize_tenant_tx(tenant).await?;
        let row: Option<(Vec<u8>, i64, i64)> = sqlx::query_as(
            "SELECT value, generation, expiry_ms FROM thesix_authority WHERE key = $1 AND tenant_id = $2",
        )
        .bind(key.0)
        .bind(tenant)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| {
            self.fail();
            CacheError::TierUnavailable
        })?;
        let Some((bytes, generation, expiry)) = row else {
            tx.commit().await.map_err(|_| CacheError::TierUnavailable)?;
            self.succeed();
            return Ok(None);
        };
        if expiry != NO_EXPIRY && now_millis() >= expiry {
            let _ = sqlx::query("DELETE FROM thesix_authority WHERE key = $1 AND tenant_id = $2")
                .bind(key.0)
                .bind(tenant)
                .execute(&mut *tx)
                .await;
            tx.commit().await.map_err(|_| CacheError::TierUnavailable)?;
            self.succeed();
            return Ok(None);
        }
        let value = V::decode_bytes(&bytes)?;
        tx.commit().await.map_err(|_| CacheError::TierUnavailable)?;
        self.succeed();
        Ok(Some((value, generation, expiry)))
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
}

#[async_trait::async_trait]
impl<V: ByteValue> CacheTier<V> for L6PostgresBackend<V> {
    fn name(&self) -> String {
        "L6-postgres-authority".into()
    }

    fn backend(&self) -> BackendKind {
        BackendKind::Postgres
    }

    fn capability(&self) -> crate::capability::TierCapability {
        // Persistent and shared by design, Delegated not Verified: no test
        // in this crate has ever dropped this store and read a value back.
        // AUTHORITATIVE is deliberately absent — the manager stamps that
        // onto the configured authority rung, and a tier cannot know whether
        // it is the system of record.
        crate::capability::TierCapability::new(
            BackendKind::Postgres,
            crate::capability::CapabilityFlags::PERSISTENT
                | crate::capability::CapabilityFlags::SHARED,
            crate::capability::OperationalState::from_failures(self.health().consecutive_failures),
            crate::capability::DurabilityClass::Delegated,
        )
    }

    async fn get(&self, key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        Ok(self.read_row(key).await?.map(|(value, _, _)| value))
    }

    /// Plain trait write: an unconditional upsert that bumps the generation.
    ///
    /// This is **not** the owning-repository path — that is
    /// `write_authoritative`, which compares-and-swaps. This method exists
    /// because the trait requires it, and because a test or a migration may
    /// legitimately seed the authority store; the manager never calls it
    /// for a blind put (its `set` refuses the authority rung outright).
    async fn set(
        &self,
        key: &KeyRef<'_>,
        value: V,
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let payload = value.encode_bytes()?;
        let expiry = ttl.map_or(NO_EXPIRY, |t| {
            now_millis()
                .saturating_add(i64::try_from(t.as_millis()).unwrap_or(i64::MAX))
                .max(1)
        });
        let tenant = Self::tenant_of(key)?;
        let mut tx = self.authorize_tenant_tx(tenant).await?;
        sqlx::query(
            "INSERT INTO thesix_authority (key, tenant_id, value, generation, expiry_ms) \
             VALUES ($1, $2, $3, 1, $4) ON CONFLICT (key) DO UPDATE SET \
             tenant_id = EXCLUDED.tenant_id, value = EXCLUDED.value, \
             generation = thesix_authority.generation + 1, \
             expiry_ms = EXCLUDED.expiry_ms, updated_at = now()",
        )
        .bind(key.0)
        .bind(tenant)
        .bind(payload)
        .bind(expiry)
        .execute(&mut *tx)
        .await
        .map_err(|_| {
            self.fail();
            CacheError::TierUnavailable
        })?;
        tx.commit().await.map_err(|_| CacheError::TierUnavailable)?;
        self.succeed();
        Ok(())
    }

    async fn remove(&self, key: &KeyRef<'_>) -> Result<(), CacheError> {
        let tenant = Self::tenant_of(key)?;
        let mut tx = self.authorize_tenant_tx(tenant).await?;
        sqlx::query("DELETE FROM thesix_authority WHERE key = $1 AND tenant_id = $2")
            .bind(key.0)
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .map_err(|_| {
                self.fail();
                CacheError::TierUnavailable
            })?;
        tx.commit().await.map_err(|_| CacheError::TierUnavailable)?;
        self.succeed();
        Ok(())
    }

    async fn contains(&self, key: &KeyRef<'_>) -> Result<bool, CacheError> {
        Ok(self.read_row(key).await?.is_some())
    }

    fn health(&self) -> TierHealth {
        self.health
            .lock()
            .map_or_else(|_| TierHealth::poisoned(), |h| h.clone())
    }

    fn tier_id(&self) -> TierId {
        TierId::L6
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tenant derivation the RLS scoping rests on: framed keys split
    /// at the separator; unframed and empty-tenant keys are refused.
    /// mitred: T1190, CWE-89
    #[test]
    fn tenant_of_splits_a_framed_key_at_the_separator() {
        let mut buf = [0u8; 64];
        let n = crate::key::frame_tenant_key("tenant-a", b"shared-key", &mut buf).expect("frame");
        assert_eq!(
            L6PostgresBackend::<Vec<u8>>::tenant_of(&KeyRef(&buf[..n])),
            Ok("tenant-a")
        );
    }

    #[test]
    fn tenant_of_refuses_an_unframed_key() {
        assert_eq!(
            L6PostgresBackend::<Vec<u8>>::tenant_of(&KeyRef(b"legacy-key")),
            Err(CacheError::ConfigurationError)
        );
        assert_eq!(
            L6PostgresBackend::<Vec<u8>>::tenant_of(&KeyRef(b"\xff\x00k")),
            Err(CacheError::ConfigurationError)
        );
    }

    #[test]
    fn tenant_of_cannot_alias_two_tenants() {
        // The derivation is a pure function of the framed bytes, so the
        // same application key under two tenants derives two labels — and
        // the full framed bytes (the row identity) still differ.
        let mut a = [0u8; 64];
        let mut b = [0u8; 64];
        let na = crate::key::frame_tenant_key("ab", b"c", &mut a).expect("frame a");
        let nb = crate::key::frame_tenant_key("a", b"bc", &mut b).expect("frame b");
        assert_ne!(
            L6PostgresBackend::<Vec<u8>>::tenant_of(&KeyRef(&a[..na])),
            L6PostgresBackend::<Vec<u8>>::tenant_of(&KeyRef(&b[..nb]))
        );
        assert_ne!(&a[..na], &b[..nb]);
    }

    #[test]
    fn failopen_tenant_of_refuses_an_empty_tenant_frame() {
        // `\0key`: framed, but the tenant is empty — the legacy ''
        // namespace every tenantless caller would share.
        assert_eq!(
            L6PostgresBackend::<Vec<u8>>::tenant_of(&KeyRef(b"\x00k")),
            Err(CacheError::ConfigurationError)
        );
    }
}
