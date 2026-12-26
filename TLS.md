# TLS 1.3 for the remote backends — `thesix`

Closes team-analysis finding **F-02** (no TLS) for the backend hops.
Feature `tls`. Exact pins, verified against the crates.io sparse index
2026-12-11: rustls 0.23.48, aws-lc-rs 1.19.0, webpki-roots 1.0.12,
rustls-pemfile 2.2.0. rustls is built without its `tls12` feature.

The policy is fail-closed (Leo's ruling, 2026-12-11): a boundary that
cannot be proven is closed, not left open with a note. The pure
validators live in `src/tier/backends/tls_policy.rs` and are unit-tested
there without any server.

## The rule

- A **remote** backend (anything not on loopback) is reachable only over
  proven TLS 1.3. A plaintext URL naming a non-loopback host is a
  `ConfigurationError` at construction time, before any socket opens.
- A URL demanding TLS when the `tls` feature is not compiled in is a
  `ConfigurationError`, never a silent plaintext connection.
- **Loopback** (`localhost`, `127.0.0.0/8`, `::1`) plaintext is the one
  boundary that stays open, deliberately: it is the local-development
  and test boundary, where the peer is the same machine. Production
  deployments that want even loopback encrypted use the `https://` /
  `sslmode=verify-full` forms; nothing here stops them.

## L5 HelixDB (`helix` + `tls`)

- `https://` URLs are served by a preconfigured rustls client: TLS 1.3
  only, aws-lc-rs provider, hybrid `X25519MLKEM768`, Mozilla roots plus
  operator roots added with `L5HelixBackend::with_root_cert_pem`.
  reqwest's stock `rustls-tls` feature is ring-based and is NOT used.
- `http://` to a non-loopback host is refused at construction.
- Proof: `tests/tls_tests.rs::test_l5_helix_tls13_roundtrip` runs the
  client against an in-test rustls server emulating the Cypher endpoint
  and asserts, server-side, that every handshake negotiated TLS 1.3
  with `X25519MLKEM768`, plus a real set/get round-trip over it;
  `test_l5_helix_https_to_plaintext_fails_closed` proves `https://` to a
  plaintext server fails the handshake instead of reading plaintext.
- **Not yet proven live:** no TLS-capable HelixDB exists in this
  environment (the local container serves plaintext `http://` only and
  Podman is not installed here), so the `https://` path is proven
  against the in-test server, not against a real HelixDB. A live
  HelixDB TLS endpoint (Helix Cloud, or a TLS-terminating proxy with
  its CA added via `with_root_cert_pem`) is the remaining verification
  step.

## L6 Postgres (`postgres` + `tls`)

- sqlx is built with `tls-rustls-aws-lc-rs` (rustls 0.23 over aws-lc-rs —
  the only sqlx TLS stack that can offer `X25519MLKEM768`; the default
  `tls-rustls` is ring and is NOT used).
- `sslmode=require` / `verify-ca` / `verify-full` negotiates TLS;
  without `tls` such a URL is refused. Use `verify-full` in production
  (it verifies the certificate and hostname against the CA given by
  `sslrootcert`); `require` encrypts without verifying the peer.
- **TLS 1.3-only is enforced by this backend, not by sqlx:** sqlx 0.8.6
  builds its rustls client with `with_safe_default_protocol_versions()`
  (TLS 1.2 + 1.3). After connecting with TLS demanded, `connect` checks
  `pg_stat_ssl` for the live session and refuses the pool unless it is
  TLSv1.3. Operators should additionally set
  `ssl_min_protocol_version = 'TLSv1.3'` server-side.
- Proof: `tests/tls_tests.rs::test_l6_postgres_tls13_live_roundtrip`
  (gated behind `THESIX_PG_TLS_URL`), against a local Postgres 16.16
  cluster with SSL on and `ssl_min_protocol_version = 'TLSv1.3'`.
  Cross-checked with `openssl s_client -tls1_2` (handshake failure) and
  `psql ... sslmode=verify-full` showing `TLSv1.3 /
  TLS_AES_256_GCM_SHA384` in `pg_stat_ssl`.

### TLS test cluster (this environment)

A dev-only cluster exists at `/var/lib/postgresql/tls-test` (data dir
and certs owned by the `postgres` user), listening on `127.0.0.1:55433`,
database `thesix_tls`, trust auth on loopback, certificates valid 7 days
from 2026-12-11. Start/stop with
`pg_ctl -D /var/lib/postgresql/tls-test/data -l /var/log/postgresql/tls-test.log {start,stop}`
as the `postgres` user. The live test URL:

```sh
export THESIX_PG_TLS_URL='postgres://postgres@127.0.0.1:55433/thesix_tls?sslmode=verify-full&sslrootcert=/var/lib/postgresql/tls-test/certs/ca.pem'
cargo test --features postgres,tls --test tls_tests test_l6_postgres_tls13_live_roundtrip
```

The cluster is test scaffolding, not a production database: trust auth,
self-signed CA, 7-day certs. Recreate it with `initdb` + the openssl
commands in the repo history if it is ever wiped (the VM has been wiped
before).

## L3 Redis — CLOSED for remote use

`rediss://` is refused outright, and `redis://` to a non-loopback host
is refused. Reason: `redis` 0.24's `tls-rustls` feature is rustls 0.21
over ring — it cannot do TLS 1.3-only and cannot offer
`X25519MLKEM768`. Enabling it would be shipping unproven TLS under a
TLS label. The unblocker is a `redis` 1.x upgrade (rustls 0.23 +
aws-lc-rs), a major-version migration that is not this change. Loopback
`redis://` stays allowed as the local-dev boundary. There is no Redis
server in this environment at all, so no live Redis test exists either
way; the refusals are proven by `tests/backends.rs` (no server needed)
and the `tls_policy` unit tests.

## What is NOT covered

- **mTLS / client certificates** for any backend.
- **Encryption at rest** (separate work).
- **daf-messaging / FFI / daf-ts**: out of scope for this change.
- **L6 client-side TLS 1.2**: prevented by the `pg_stat_ssl` check, not
  by the sqlx client config — see above. If sqlx ever exposes version
  selection, prefer enforcing it there too.
