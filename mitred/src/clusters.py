#!/usr/bin/env python3
"""mitred PoC — AST hypergraph + cluster analysis (GENERIC core).

Hypergraph: each function is a hyperedge connecting itself with its
callers, its callees, its authz markers and its DB-query markers.
Communities are found by deterministic label propagation on the
undirected function-call graph (documented algorithm, fixed iteration
order, ties broken by smallest label — reproducible).

Risk flags per cluster:
  entry-without-authz — an entry-point fn (pub handler / extern C / CLI /
    auth-path fn) in a cluster with no authz marker anywhere in it
  db-without-authz    — DB access in a cluster with no authz marker
  ffi-unsafe          — FFI or unsafe markers present
  untested-entry      — entry cluster with no test fn in it
  cross-tenant-flow   — tenant/subject + cache/db in the same cluster

Writes graph/clusters.json + reports/clusters-report.md.
"""
import json
import sys
from collections import Counter, defaultdict
from pathlib import Path

try:
    import yaml
except ImportError:
    yaml = None

ROOT = Path(sys.argv[sys.argv.index("--root") + 1]) if "--root" in sys.argv else Path(__file__).resolve().parents[2]

ATTACK_KEYWORDS = ("auth", "crypto", "ffi", "tier", "backend", "http", "messag",
                   "security", "rls", "agent", "subject", "authoriz", "session")


def resolve_callee(callee, fn, by_name, by_suffix):
    """Best-effort callee -> function id. Returns id or None."""
    if "::" in callee and not callee.startswith("."):
        # full path: module::name
        if callee in by_suffix:
            return callee
        # suffix match on the full path
        for fid in by_suffix:
            if fid.endswith("::" + callee) or fid.endswith(callee):
                return fid
        return None
    if callee.startswith("."):
        name = callee[1:]
        # method: match any function with that name in the same module first
        same_mod = [f for f in by_name.get(name, []) if f.rsplit("::", 1)[0] == fn["module"]]
        if same_mod:
            return same_mod[0]
        if name in by_name:
            return by_name[name][0]
        return None
    # bare name: same module, else global
    same_mod = [f for f in by_name.get(callee, []) if f.rsplit("::", 1)[0] == fn["module"]]
    if same_mod:
        return same_mod[0]
    if callee in by_name:
        return by_name[callee][0]
    return None


def label_propagation(nodes, neighbors, max_iter=30):
    labels = {n: n for n in nodes}
    for _ in range(max_iter):
        changed = False
        for n in sorted(nodes):
            if not neighbors[n]:
                continue
            counts = Counter(labels[m] for m in neighbors[n])
            top = counts.most_common()
            best_count = top[0][1]
            best = min(l for l, c in top if c == best_count)
            if labels[n] != best:
                labels[n] = best
                changed = True
        if not changed:
            break
    clusters = defaultdict(list)
    for n, lab in labels.items():
        clusters[lab].append(n)
    return [sorted(v) for v in clusters.values()]


def main():
    ast_dir = ROOT / "graph" / "ast"
    functions = []
    for f in sorted(ast_dir.glob("*.json")):
        functions.extend(json.loads(f.read_text())["functions"])
    by_name = defaultdict(list)
    by_suffix = set()
    for fn in functions:
        by_name[fn["name"]].append(fn["id"])
        by_suffix.add(fn["id"])
    for k in by_name:
        by_name[k].sort()

    neighbors = defaultdict(set)
    resolved = 0
    total_calls = 0
    for fn in functions:
        for callee in fn["calls"]:
            total_calls += 1
            tgt = resolve_callee(callee, fn, by_name, by_suffix)
            if tgt and tgt != fn["id"]:
                resolved += 1
                neighbors[fn["id"]].add(tgt)
                neighbors[tgt].add(fn["id"])
    for fn in functions:
        neighbors.setdefault(fn["id"], set())
    nodes = sorted(neighbors)
    clusters = label_propagation(nodes, neighbors)
    clusters.sort(key=len, reverse=True)

    def is_entry(fn):
        m = fn["module"].lower()
        return (fn["is_pub"] and any(k in m for k in ATTACK_KEYWORDS)) or "ffi" in m or "handler" in fn["name"]

    fn_by_id = {f["id"]: f for f in functions}
    out_clusters = []
    for i, members in enumerate(clusters):
        fns = [fn_by_id[m] for m in members if m in fn_by_id]
        if not fns:
            continue
        markers = Counter()
        for f in fns:
            markers.update(f["markers"])
            # a function IS an authz/db control if its own name says so
            # (verify_session, authorize_object, query_handler, ...)
            nm = f["name"].lower()
            if any(k in nm for k in ("authoriz", "validate", "verify", "subject", "session")):
                markers["authz"] += 1
            if any(k in nm for k in ("query", "fetch", "execute", "cypher", "sparql", "sql")):
                markers["db"] += 1
        entries = [f for f in fns if is_entry(f)]
        has_test = any(f["is_test"] for f in fns)
        mods = sorted({f["module"] for f in fns})
        flags = []
        if len(fns) > 200:
            flags.append("giant-component")
        if entries and "authz" not in markers and "giant-component" not in flags:
            flags.append("entry-without-authz")
        if "db" in markers and "authz" not in markers and "giant-component" not in flags:
            flags.append("db-without-authz")
        if ("ffi" in markers or "unsafe-block" in markers) and "giant-component" not in flags:
            flags.append("ffi-unsafe")
        if entries and not has_test and "giant-component" not in flags:
            flags.append("untested-entry")
        if any("tenant" in f["module"] or "subject" in f["module"] for f in fns) and "db" in markers:
            flags.append("cross-tenant-flow")
        out_clusters.append({
            "id": f"cluster-{i:03d}", "size": len(fns),
            "modules": mods, "functions": [f["id"] for f in fns][:40],
            "function_count": len(fns),
            "markers": dict(markers),
            "entry_functions": [f["id"] for f in entries][:10],
            "has_test": has_test, "risk_flags": flags,
        })
    risky = [c for c in out_clusters if c["risk_flags"]]
    stats = {
        "functions": len(functions),
        "call_edges_resolved": resolved,
        "call_statements": total_calls,
        "call_resolution_rate": round(resolved / max(total_calls, 1), 4),
        "clusters": len(out_clusters),
        "clusters_size_ge_5": sum(1 for c in out_clusters if c["size"] >= 5),
        "risky_clusters": len(risky),
        "risk_flag_counts": dict(Counter(f for c in risky for f in c["risk_flags"])),
        "largest_cluster": out_clusters[0]["size"] if out_clusters else 0,
    }
    (ROOT / "graph" / "clusters.json").write_text(
        json.dumps({"clusters": out_clusters, "stats": stats}, indent=1, sort_keys=True))
    lines = ["# AST hypergraph — cluster analysis (baseline)\n",
             f"Functions: {stats['functions']}, call statements: {stats['call_statements']}, "
             f"resolved: {stats['call_edges_resolved']} ({stats['call_resolution_rate']:.1%})\n",
             f"Clusters: {stats['clusters']} ({stats['clusters_size_ge_5']} with >= 5 functions), "
             f"risky: {stats['risky_clusters']}, largest: {stats['largest_cluster']}\n",
             f"Risk flags: {stats['risk_flag_counts']}\n",
             "\n## Risky clusters\n"]
    for c in risky:
        lines.append(f"\n### {c['id']} (size {c['size']}) — {', '.join(c['risk_flags'])}")
        lines.append(f"Modules: {', '.join(c['modules'][:8])}")
        lines.append(f"Entry fns: {', '.join(c['entry_functions'][:5]) or 'none'}")
        lines.append(f"Markers: {c['markers']}; has test in cluster: {c['has_test']}")
    (ROOT / "reports").mkdir(exist_ok=True)
    (ROOT / "reports" / "clusters-report.md").write_text("\n".join(lines) + "\n")
    print(json.dumps(stats, indent=1, sort_keys=True))


if __name__ == "__main__":
    main()
