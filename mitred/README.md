# mitred PoC gates — theSix scope

This directory is the **adopted mitred PoC gate** for this repo: the
threat-graph regression gates from the multi-repo mitred proof of concept
(2026-12-10, 9/9 passing there) vendored down to theSix-only scope, wired
as the `mitred` gate in `theSix.toml` and run in CI. The Rust mitred will
replace this PoC gate with the native implementation; until then, this is
the gate that fails the build.

## What runs in CI (real, not aspirational)

`cargo xtask run mitred` → `mitred/run-mitred.sh`:

1. **Validate the attack surface** (`src/validate_surface.py`): every
   ATT&CK / CAPEC / CWE id in `surface.yaml` must exist in the vendored
   pinned data (`data/normalized/`: ATT&CK 20.1, CAPEC 3.9, CWE 5.0,
   D3FEND 1.6.0); every named test must exist in the cited file.
   **Fails the build** on an unknown id, a missing test file, or a test
   name that is not in the file.
2. **Dependency graph** (`src/deps.py`): fan-in / fan-out from the Rust
   AST, hubs, and cycles (Tarjan).
3. **AST hypergraph + clusters** (`src/clusters.py`): deterministic label
   propagation; risky clusters (size ≥ 5) flagged `entry-without-authz`,
   `db-without-authz`, `ffi-unsafe`, `untested-entry`, `cross-tenant-flow`.
4. **Regression gates** (`src/gates.py`, compared against
   `gates/baseline.json`): **G1** no surface entry without a mapping;
   **G2** no *new* DB element without RLS/authz mapping (the recorded set
   may only shrink); **G3** technique test coverage may not drop below
   baseline; **G4** no new hub, no new critical node, no dependency cycle,
   no fan-in/fan-out growth past baseline; **G5** no *new* risky cluster;
   **G6** CWE ids validated (enforced by stage 1).

G3's inputs come from `surface.json` (validated test names), not from the
PoC's full build stage — see `src/run-mitred.py`. The gate needs no live
service: no HelixDB, no Postgres, no network beyond the first
`ast-extract` build.

## What is still manual (not in CI)

- **The full multi-repo PoC run** (`~/workspace/metis/threat-graph/run.py`):
  the Oxigraph graph (20,896 quads), the live HelixDB subgraph, Navigator /
  CWE / component heatmaps, and D3FEND countermeasure derivation. Those
  need the 84 MB MITRE datasets and the theDAF + daf-ts checkouts, which do
  not exist in this repo's CI. Run it locally when the surface changes
  across repos.
- **Scanner gates** (SQLMap / OWASP ZAP / Nuclei / IDOR scripts under
  `~/workspace/metis/security-gates/`): they scan the daf-http test
  server. theSix has no HTTP listener, so there is nothing for them to
  scan here — they belong to theDAF's gate, not this repo's. The
  supply-chain entry in `surface.yaml` is covered here by the `deny` gate
  instead (see below).
- **Live-service tests**: `test_l5_helix_live_roundtrip` and
  `test_l6_postgres_live_authority_roundtrip` are env-gated
  (`THESIX_HELIX_URL` / `THESIX_PG_URL`) and skip without a service.
  "Covered" in `surface.yaml` means a named test exists for the entry,
  not that it runs in the default CI pass.

## Baseline policy

`gates/baseline.json` is the regression floor and is committed. It records
the known-bad present, honestly: 5 unmapped DB elements (including
`db-thesix-authority` — no `tenant_id`, no RLS), 1 critical hub
(`theSix::src::crate` — the crate-root re-export hub, structural; see
`src/lib.rs`), 0 cycles, and the risky clusters found on 2026-12-10. A
gate fails only on *new* badness or *growth* past the baseline; shrinking
the unmapped set or covering a technique is the intended direction.
Re-record the baseline only when a change deliberately moves the floor
(e.g. a hub is split, RLS lands), with the reason in the commit message —
never to make a red gate green.

## Files

| Path | What it is |
|---|---|
| `surface.yaml` | theSix-scoped attack surface (7 entries, 5 DB elements) |
| `config.yaml` | theSix-scoped config (repos, dataset pins, thresholds) |
| `data/normalized/` | Pinned MITRE id lists (vendored from the PoC; 2.6 MB) |
| `src/validate_surface.py`, `deps.py`, `clusters.py`, `gates.py` | PoC generic core, verbatim except the data path in `validate_surface.py` |
| `src/run-mitred.py` | theSix-scoped runner + build-stats adapter |
| `tools/ast-extract/` | Vendored Rust AST extractor (syn); excluded from the workspace in `Cargo.toml` |
| `gates/baseline.json` | Committed regression floor |
| `graph/`, `reports/`, `gates/last-run.json` | Generated per run (gitignored) |
| `run-mitred.sh` | Entry point (`cargo xtask run mitred`) |

## Threat-graph follow-ups (from the 2026-12-10 coordinator change list)

Folded into this PR where small and safe; the rest are follow-up issues
listed in the PR description:

- ✅ Test→threat annotation convention (`/// mitred: T…, CWE-…`) — applied
  to 23 tests; documented in `AGENTS.md`.
- ✅ Store-side authz rationale — written into `l5_helix.rs`,
  `l5_oxigraph.rs`, `l6_postgres.rs` module docs; Redis/Sled rationale in
  `surface.yaml` DB findings.
- ✅ `theSix::src::crate` hub — recorded as structural in `src/lib.rs`;
  the gate fails on growth, not existence.
- ❌ L6 RLS (`tenant_id` + policy on `thesix_authority`) — needs the tenant
  plumbed to the backend; follow-up.
- ❌ Tests for the uncovered entries (`sql-postgres`, `redis-plaintext`,
  `xtask-cli`, `supply-chain`) — follow-up; `supply-chain` is covered by
  the `deny` gate in the meantime.
- ❌ FFI trust-boundary note (cluster-006) — daf-ffi, belongs to theDAF.
