//! Fail-closed transport policy for the remote backends (L3 Redis, L5
//! HelixDB, L6 Postgres).
//!
//! Leo's ruling (2026-12-11): fail-closed boundaries wholesale. A boundary
//! that cannot be proven is closed, not left open with a note. Applied to
//! transport, that means:
//!
//! * A remote backend (anything not on loopback) is reachable only over
//!   proven TLS 1.3. A plaintext URL naming a non-loopback host is a
//!   [`crate::error::CacheError::ConfigurationError`] at construction time,
//!   before any socket is opened — never a connection that "might" be
//!   encrypted.
//! * A URL that demands TLS when the `tls` feature is not compiled in is
//!   also a `ConfigurationError`, not a silent plaintext connection.
//! * Loopback (`localhost`, `127.0.0.0/8`, `::1`) is the one plaintext
//!   boundary that stays open, and it is open deliberately: it is the
//!   local-development and test boundary, where the peer is the same
//!   machine and the threat is local-process access, not the network.
//!   Production deployments that need even loopback encrypted should run
//!   the backend with TLS and use the `https://` / `sslmode=verify-full`
//!   forms; nothing here stops them.
//!
//! The validators in this module are pure functions of `(url, tls_enabled)`
//! so both branches are unit-testable without rebuilding under different
//! feature sets; each backend wires `tls_enabled = cfg!(feature = "tls")`.
//!
//! # Closures recorded here
//!
//! * **L3 `rediss://` is CLOSED.** `redis` 0.24's `tls-rustls` feature is
//!   rustls 0.21 over ring: no TLS 1.3-only mode, no `X25519MLKEM768`.
//!   Shipping it would be shipping unproven TLS and calling it TLS. The
//!   unblocker is a `redis` 1.x upgrade (rustls 0.23 + aws-lc-rs), a
//!   major-version migration that is not this change. Until then,
//!   `rediss://` is refused and remote `redis://` is refused.
//! * **L6 TLS 1.3-only is enforced by the backend, not by sqlx.**
//!   sqlx 0.8.6 builds its rustls client with
//!   `with_safe_default_protocol_versions()` (TLS 1.2 + 1.3). This module's
//!   L6 validator therefore requires the caller to demand TLS, and
//!   [`L6PostgresBackend::connect`](crate::tier::backends::L6PostgresBackend::connect)
//!   additionally checks `pg_stat_ssl` after connecting and refuses the
//!   pool unless the live session is TLSv1.3. A server that only offers
//!   TLS 1.2 cannot serve this backend.

use crate::error::CacheError;

/// Whether `host` (no port, no brackets) is the loopback boundary:
/// `localhost`, `127.0.0.0/8`, or `::1`.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    if lower == "localhost" || lower == "localhost." || lower == "::1" {
        return true;
    }
    // Strict 127.0.0.0/8 dotted-quad only. `starts_with("127.")` accepted
    // DNS names like `127.evil.example`, which can resolve anywhere and
    // would have received plaintext under the loopback boundary.
    let mut parts = lower.split('.');
    let octets: Vec<&str> = parts.by_ref().collect();
    octets.len() == 4
        && octets[0] == "127"
        && octets.iter().all(|o| {
            !o.is_empty()
                && o.len() <= 3
                && o.bytes().all(|b| b.is_ascii_digit())
                && o.parse::<u8>().is_ok()
                && (o.len() == 1 || !o.starts_with('0'))
        })
}

/// Extract the host (no port, no userinfo, no brackets) from a URL with a
/// `scheme://authority/...` shape. Returns `None` when the URL has no
/// authority to parse — which callers treat as fail-closed, not as
/// "unknown, allow".
#[must_use]
pub fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    if let Some(bracketed) = authority.strip_prefix('[') {
        return bracketed.split(']').next().map(str::to_string);
    }
    Some(authority.split(':').next()?.to_string())
}

/// One `name=value` query parameter from a URL, if present.
#[must_use]
pub fn query_param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1.split('#').next()?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key == name { Some(value) } else { None }
    })
}

/// Characters no backend URL may contain. A backslash is a path
/// separator to the WHATWG parser reqwest uses for `http://`, but not
/// to `url_host` above: `http://evil.example\@127.0.0.1/` read as
/// loopback here and as `evil.example` there, which would have sent
/// plaintext (and the API key) to a remote host under the loopback
/// boundary. ASCII controls/space are likewise stripped or reinterpreted
/// by WHATWG parsing. No legitimate backend URL needs any of them, so
/// refuse the shape rather than model every parser's quirks.
fn refuse_parser_lookalikes(url: &str) -> Result<(), CacheError> {
    if url.bytes().any(|b| b == b'\\' || b <= b' ' || b == 0x7f) {
        return Err(CacheError::ConfigurationError);
    }
    // A percent-encoded host decodes differently per parser (WHATWG
    // decodes it for special schemes, sqlx treats a leading `%2F` as a
    // unix-socket path). The host must be spelled literally.
    if let Some(host) = url_host(url)
        && host.contains('%')
    {
        return Err(CacheError::ConfigurationError);
    }
    Ok(())
}

/// Percent-decode one query key/value the way sqlx's `query_pairs`
/// does, so the validator and the driver read the same parameter.
/// `+` is a space under form encoding. Invalid escapes or non-UTF8
/// refuse rather than guess.
fn form_decode(raw: &str) -> Result<String, CacheError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = raw
                    .get(i + 1..i + 3)
                    .ok_or(CacheError::ConfigurationError)?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| CacheError::ConfigurationError)?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| CacheError::ConfigurationError)
}

/// Validate an L3 Redis URL.
///
/// * `rediss://` — always `ConfigurationError` (closure: no proven TLS
///   stack for `redis` 0.24; see the module docs).
/// * `redis://` to a non-loopback host — `ConfigurationError`.
/// * `redis://` to loopback — allowed (local-dev boundary).
/// * Anything else, or an unparsable host — `ConfigurationError`.
pub fn validate_redis_url(url: &str) -> Result<(), CacheError> {
    refuse_parser_lookalikes(url)?;
    if url.starts_with("rediss://") {
        return Err(CacheError::ConfigurationError);
    }
    if !url.starts_with("redis://") {
        return Err(CacheError::ConfigurationError);
    }
    match url_host(url) {
        Some(host) if is_loopback_host(&host) => Ok(()),
        _ => Err(CacheError::ConfigurationError),
    }
}

/// Validate an L5 `HelixDB` base URL. Returns `true` when the URL is
/// `https://` (TLS transport), `false` for loopback `http://`.
///
/// * `https://` without the `tls` feature — `ConfigurationError` (the
///   client has no TLS stack; refusing beats failing opaquely at request
///   time or falling back to plaintext).
/// * `http://` to a non-loopback host — `ConfigurationError` (remote
///   plaintext closed).
/// * `http://` to loopback — allowed (local-dev boundary).
/// * Anything else, or an unparsable host — `ConfigurationError`.
pub fn validate_helix_url(url: &str, tls_enabled: bool) -> Result<bool, CacheError> {
    refuse_parser_lookalikes(url)?;
    if url.starts_with("https://") {
        if !tls_enabled {
            return Err(CacheError::ConfigurationError);
        }
        // TLS demanded but no host to connect to: fail closed here rather
        // than letting the client fail opaquely at request time.
        if !matches!(url_host(url), Some(host) if !host.is_empty()) {
            return Err(CacheError::ConfigurationError);
        }
        return Ok(true);
    }
    if !url.starts_with("http://") {
        return Err(CacheError::ConfigurationError);
    }
    match url_host(url) {
        Some(host) if is_loopback_host(&host) => Ok(false),
        _ => Err(CacheError::ConfigurationError),
    }
}

/// The `sslmode` values a Postgres URL may carry. Absent means `prefer`
/// (libpq default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgSslMode {
    /// Plaintext (or TLS only if the server insists — which this backend
    /// never allows for a remote host).
    Disable,
    /// Plaintext unless the server requires TLS.
    Prefer,
    /// TLS required, certificate not verified.
    Require,
    /// TLS required, server certificate verified against a CA.
    VerifyCa,
    /// TLS required, certificate verified and hostname checked.
    VerifyFull,
}

/// Validate an L6 Postgres URL. Returns `true` when the URL demands TLS
/// (`require` / `verify-ca` / `verify-full`), `false` otherwise.
///
/// * TLS demanded without the `tls` feature — `ConfigurationError`.
/// * Non-loopback host with `disable` / `prefer` (or no `sslmode`) —
///   `ConfigurationError` (remote plaintext closed).
/// * Loopback host with any `sslmode` — allowed; TLS enforcement for the
///   demanded-TLS case happens after connect (see `enforce_tls13` in
///   `l6_postgres.rs`).
/// * Unknown `sslmode`, or an unparsable host — `ConfigurationError`.
pub fn validate_pg_url(url: &str, tls_enabled: bool) -> Result<bool, CacheError> {
    refuse_parser_lookalikes(url)?;
    if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
        return Err(CacheError::ConfigurationError);
    }
    // Duplicate parameters and host overrides: sqlx applies query
    // parameters in order (last wins) and `?host=` overrides the
    // authority host entirely — either would let a loopback-looking URL
    // connect plaintext to a remote host. Keys and values are compared
    // after form-decoding, because sqlx percent-decodes them:
    // `?%68ost=evil` and `?sslmode=require&ssl-mode=disable` (the
    // `ssl-mode` alias sqlx also accepts) both bypassed a literal
    // comparison. Refuse host overrides and any second sslmode under
    // either spelling.
    let mut sslmode_value: Option<String> = None;
    if let Some(query) = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
    {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
            let key = form_decode(raw_key)?;
            if key == "host" || key == "hostaddr" {
                return Err(CacheError::ConfigurationError);
            }
            if key == "sslmode" || key == "ssl-mode" {
                if sslmode_value.is_some() {
                    return Err(CacheError::ConfigurationError);
                }
                sslmode_value = Some(form_decode(raw_value)?);
            }
        }
    }
    let mode = match sslmode_value.as_deref() {
        None => PgSslMode::Prefer,
        Some("disable") => PgSslMode::Disable,
        Some("prefer") => PgSslMode::Prefer,
        Some("require") => PgSslMode::Require,
        Some("verify-ca") => PgSslMode::VerifyCa,
        Some("verify-full") => PgSslMode::VerifyFull,
        Some(_) => return Err(CacheError::ConfigurationError),
    };
    let demands_tls = matches!(
        mode,
        PgSslMode::Require | PgSslMode::VerifyCa | PgSslMode::VerifyFull
    );
    if demands_tls && !tls_enabled {
        return Err(CacheError::ConfigurationError);
    }
    if !demands_tls {
        let loopback = matches!(url_host(url), Some(host) if is_loopback_host(&host));
        if !loopback {
            return Err(CacheError::ConfigurationError);
        }
    } else if !matches!(url_host(url), Some(host) if !host.is_empty()) {
        // TLS demanded but no host to connect to: fail closed here rather
        // than letting the driver fail opaquely at connect time.
        return Err(CacheError::ConfigurationError);
    }
    Ok(demands_tls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.9.9.9"));
        assert!(is_loopback_host("::1"));
        assert!(!is_loopback_host("example.com"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host("192.168.1.1"));
        assert!(!is_loopback_host("localhost.example.com"));
    }

    #[test]
    fn host_extraction() {
        assert_eq!(
            url_host("redis://127.0.0.1:6379/0").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            url_host("postgres://user:pass@db.internal:5432/thesix").as_deref(),
            Some("db.internal")
        );
        assert_eq!(url_host("https://[::1]:8080/x").as_deref(), Some("::1"));
        assert_eq!(url_host("http://localhost").as_deref(), Some("localhost"));
        assert_eq!(url_host("no-scheme-here"), None);
    }

    #[test]
    fn redis_validation() {
        // Loopback plaintext: the local-dev boundary.
        assert!(validate_redis_url("redis://127.0.0.1/").is_ok());
        assert!(validate_redis_url("redis://localhost:6379/").is_ok());
        // Remote plaintext: closed.
        assert!(validate_redis_url("redis://10.0.0.5/").is_err());
        assert!(validate_redis_url("redis://redis.internal/").is_err());
        // rediss://: closed everywhere (no proven TLS stack for redis 0.24).
        assert!(validate_redis_url("rediss://127.0.0.1/").is_err());
        assert!(validate_redis_url("rediss://redis.internal/").is_err());
        // Unknown scheme / unparsable: closed.
        assert!(validate_redis_url("tcp://127.0.0.1/").is_err());
        assert!(validate_redis_url("garbage").is_err());
    }

    #[test]
    fn helix_validation() {
        // Loopback plaintext: allowed. Remote plaintext: closed.
        assert_eq!(
            validate_helix_url("http://localhost:8080", false),
            Ok(false)
        );
        assert_eq!(validate_helix_url("http://127.0.0.1:8080", true), Ok(false));
        assert!(validate_helix_url("http://helix.internal:8080", true).is_err());
        // https without the tls feature: closed, not a silent fallback.
        assert!(validate_helix_url("https://helix.internal:443", false).is_err());
        // https with the feature: allowed, TLS transport.
        assert_eq!(
            validate_helix_url("https://helix.internal:443", true),
            Ok(true)
        );
        assert!(validate_helix_url("ftp://localhost", true).is_err());
    }

    #[test]
    fn pg_validation() {
        // Loopback plaintext: allowed (local-dev boundary).
        assert_eq!(
            validate_pg_url("postgres://u:p@127.0.0.1:5432/db", true),
            Ok(false)
        );
        assert_eq!(
            validate_pg_url("postgres://u:p@localhost/db?sslmode=disable", true),
            Ok(false)
        );
        // Remote plaintext: closed.
        assert!(validate_pg_url("postgres://u:p@db.internal/db", true).is_err());
        assert!(validate_pg_url("postgres://u:p@db.internal/db?sslmode=prefer", true).is_err());
        // TLS demanded without the feature: closed.
        assert!(validate_pg_url("postgres://u:p@127.0.0.1/db?sslmode=require", false).is_err());
        // TLS demanded with the feature: allowed (enforcement after connect).
        assert_eq!(
            validate_pg_url("postgres://u:p@127.0.0.1/db?sslmode=verify-full", true),
            Ok(true)
        );
        assert_eq!(
            validate_pg_url("postgres://u:p@db.internal/db?sslmode=verify-full", true),
            Ok(true)
        );
        // Unknown sslmode / unparsable host: closed.
        assert!(validate_pg_url("postgres://u:p@127.0.0.1/db?sslmode=bogus", true).is_err());
        assert!(validate_pg_url("not-a-url?sslmode=require", true).is_err());
    }
    #[test]
    fn failopen_loopback_lookalike_dns_names_are_not_loopback() {
        assert!(!is_loopback_host("127.evil.example"));
        assert!(!is_loopback_host("127.0.0.1.evil.example"));
        assert!(!is_loopback_host("127.999.0.1"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(validate_redis_url("redis://127.evil.example/").is_err());
        assert!(validate_helix_url("http://127.evil.example/", true).is_err());
    }

    #[test]
    fn failopen_pg_host_override_and_duplicate_sslmode_refused() {
        assert!(
            validate_pg_url(
                "postgres://u:p@127.0.0.1/db?host=db.internal&sslmode=disable",
                true
            )
            .is_err()
        );
        assert!(
            validate_pg_url(
                "postgres://u:p@db.internal/db?sslmode=require&sslmode=disable",
                true
            )
            .is_err()
        );
        assert!(validate_pg_url("mysql://u:p@127.0.0.1/db", true).is_err());
    }

    #[test]
    fn failopen_pg_encoded_and_alias_params_refused() {
        // sqlx percent-decodes query keys: %68ost is host.
        assert!(
            validate_pg_url(
                "postgres://u:p@127.0.0.1/db?%68ost=db.internal&sslmode=disable",
                true
            )
            .is_err()
        );
        // sqlx accepts the ssl-mode alias, last wins.
        assert!(
            validate_pg_url(
                "postgres://u:p@db.internal/db?sslmode=require&ssl-mode=disable",
                true
            )
            .is_err()
        );
        assert!(
            validate_pg_url(
                "postgres://u:p@db.internal/db?ssl-mode=disable&sslmode=require",
                true
            )
            .is_err()
        );
        // Encoded duplicate sslmode.
        assert!(
            validate_pg_url(
                "postgres://u:p@db.internal/db?sslmode=require&ssl%6dode=disable",
                true
            )
            .is_err()
        );
        // A single encoded sslmode value is read as sqlx reads it.
        assert_eq!(
            validate_pg_url("postgres://u:p@db.internal/db?sslmode=requir%65", true),
            Ok(true)
        );
        // Percent-encoded host (incl. sqlx socket form) refused.
        assert!(
            validate_pg_url("postgres://u:p@%31%32%37.0.0.1/db?sslmode=disable", true).is_err()
        );
    }

    #[test]
    fn failopen_backslash_authority_is_not_loopback() {
        // WHATWG: backslash separates the authority, host is evil.example.
        assert!(validate_helix_url(r"http://evil.example\@127.0.0.1/", true).is_err());
        assert!(validate_redis_url(r"redis://evil.example\@127.0.0.1/").is_err());
        assert!(validate_pg_url(r"postgres://u:p@evil.example\@127.0.0.1/db", true).is_err());
        assert!(validate_helix_url("http://127.0.0.1\t.evil.example/", true).is_err());
    }
}
