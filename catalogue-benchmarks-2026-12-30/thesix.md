# theSix — tiers L0–L6

Scope: this harness (catalogue-bench, 2026-12-30, sandbox VM 4 vCPU /
8 GiB shared, contended) + cited scalability pack lane A
(`scalability-all-repos-2026-12-30/lane-a-thesix-thedaf`), same host
class. In-memory tiers only — no Redis/Postgres services run here.

## Measured in this harness (via the daf-six inlet)

| Operation | Measured | Scope |
|---|---|---|
| `SixCache::in_memory` construction | 111–275 µs (2 runs) | L0–L2 stub tiers, in-memory manager |
| DataAccess post via SixCache inlet | 30.1–30.4 µs/op | MemoryRepository behind; N=2000 |
| DataAccess query via SixCache inlet | 44.3–51.3 µs/op | cache-hot after post; N=2000 |
| DataAccess post via plain MemoryCache inlet (comparator) | 54.8–56.9 µs/op | daf-cache (deprecated) |
| DataAccess query via plain MemoryCache inlet | 145.8–146.6 µs/op | query is **2.9–3.3× faster through the Six inlet** in both runs |

## Cited (scalability pack lane A, standalone harness replicating the repo's Criterion bench)

| Operation | Measured | Scope |
|---|---|---|
| CacheManager set+get, stub tiers L0–L5 | ≈68k ops/s (14.7 µs/op), range 42k–123k | crate scope, stub tiers, no I/O |
| Cachelito acquire (L0, sharded Mutex) | ≈1.41M ops/s (0.71 µs/op) | crate scope |
| DefaultPolicy select | ≈90M ops/s (~11 ns/op) | crate scope |

## Per-tier status

| Tier | Status |
|---|---|
| L0 in-memory / L1 LRU / L2 Moka (stub tiers in this clone) | Measured via the rows above |
| L3 Redis | **OWED** — no Redis service in sandbox. Command (on Leo's Kali / CI host, from the theSix clone): `cargo bench -p thesix --bench cache_operations` with `THESIX_L3_URL=redis://127.0.0.1:6379` against a live Redis, plus the lane-A harness with the L3 backend enabled |
| L4 Sled | **OWED** — same bench with the sled-backed manager configuration; no run exists |
| L5 HelixDB/Oxigraph | **OWED** — no live L5 wiring proof exists anywhere in the estate (standing gap); no honest bench possible until wired |
| L6 Postgres authority | **OWED** — no Postgres service in sandbox. Command: lane-A harness / `cargo bench --bench cache_operations` with `THESIX_L6_URL=postgres://…` against Postgres 16 |
| Tier-promotion cost | **OWED** — promotion is exercised only inside the stub-tier set+get path above; a promotion-specific bench does not exist in-tree. Command to author against: criterion bench driving eviction-forced promotion L0→L4 with per-tier timing |

**Modelled first wall (cited, lane A):** L3 Redis — one synchronous
connection behind one Mutex; then the L1 whole-cache Mutex. Not
measured; labelled model there and here.
