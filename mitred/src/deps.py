#!/usr/bin/env python3
"""mitred PoC — import/export dependency graph + fan-in/fan-out (GENERIC core).

Reads AST JSON (graph/ast/*.json), resolves internal imports, computes:
  fan_in  = distinct internal modules importing this module (blast radius)
  fan_out = distinct internal modules this module imports (coupling)
  hubs    = fan_in > max_fan_in, fan_out > max_fan_out, or both
  cycles  = strongly connected components of size > 1 (Tarjan)
Cross-references attack-path modules (from surface.yaml code refs +
keywords: auth, crypto, ffi, tier, backends, http, messaging, security, rls).
Writes graph/deps.json + reports/deps-report.md.
"""
import json
import os
import re
import sys
from pathlib import Path

try:
    import yaml
except ImportError:
    yaml = None

ROOT = Path(sys.argv[sys.argv.index("--root") + 1]) if "--root" in sys.argv else Path(__file__).resolve().parents[2]

ATTACK_KEYWORDS = ("auth", "crypto", "ffi", "tier", "backend", "http", "messag",
                   "security", "rls", "agent", "subject", "authoriz", "session")


def load_config():
    return yaml.safe_load((ROOT / "config.yaml").read_text())


def _crate_of(module_id):
    """Crate key for a module id: 'crates::daf-core' or 'src' (theSix root)."""
    parts = module_id.split("::")
    if parts[0] == "crates" and len(parts) > 1:
        return "::".join(parts[:2])
    return "src"


def _crate_names(modules):
    """Map crate import name (daf_core / thesix) -> module-id prefix."""
    names = {}
    for m in modules:
        ck = _crate_of(m)
        if ck.startswith("crates::"):
            cname = ck.split("::", 1)[1]  # daf-core
            names[cname.replace("-", "_")] = ck
            names[cname] = ck
        elif ck == "src":
            names["thesix"] = "src"
            names["crate"] = "src"
    return names


def resolve_rust(use_path, module_id, modules, crate_names):
    """Resolve a Rust `use` path to an internal module id, or None (external)."""
    if not use_path or use_path == "*":
        return None
    cur_crate = _crate_of(module_id)
    cur_parts = module_id.split("::")

    def find_in_crate(crate_prefix, target):
        # target like a::b -> module crate_prefix::...::a::b (any src depth)
        if not target:
            return crate_prefix + "::src::crate" if crate_prefix.startswith("crates::") else "src::crate"
        cands = [m for m in modules
                 if m.startswith(crate_prefix + "::") and (m.endswith("::" + target) or m == crate_prefix + "::" + target)]
        if cands:
            return sorted(cands, key=len)[0]
        # prefix: use of a parent module (use crate::generic imports generic::*)
        cands = [m for m in modules
                 if m.startswith(crate_prefix + "::") and ("::" + target + "::") in ("::" + m + "::")]
        return sorted(cands, key=len)[0] if cands else None

    if use_path == "crate":
        return find_in_crate(cur_crate, "")
    if use_path.startswith("crate::"):
        return find_in_crate(cur_crate, use_path[len("crate::"):])
    if use_path.startswith("super::"):
        parent = "::".join(cur_parts[:-1])
        return find_in_crate(cur_crate, use_path[len("super::"):]) or parent
    if use_path.startswith("self::"):
        return find_in_crate(cur_crate, use_path[len("self::"):]) or module_id
    if use_path in ("super", "self"):
        return "::".join(cur_parts[:-1]) or module_id
    # <crate_name>::rest  (workspace inter-crate, e.g. daf_core::generic)
    head, _, rest = use_path.partition("::")
    if head in crate_names:
        return find_in_crate(crate_names[head], rest)
    return None  # external crate (serde, axum, tokio, ...)


def resolve_python(use_path, modules):
    if not use_path:
        return None
    dotted = use_path.replace("/", ".")
    cands = [m for m in modules
             if m.replace("::", ".") == dotted
             or m.replace("::", ".").endswith("." + dotted)
             or m.replace("::", ".").startswith(dotted + ".")]
    if cands:
        return sorted(cands, key=len)[0]
    return None


def resolve_ts(use_path, module_id, modules, module_files):
    if not use_path.startswith("."):
        return None  # package import (external)
    # resolve relative path against the importing module's file
    base = module_files[module_id]
    target = os.path.normpath(os.path.join(os.path.dirname(base), use_path)).replace(os.sep, "/")
    for m, f in module_files.items():
        f_norm = re.sub(r"\.(ts|tsx|js|jsx)$", "", f)
        if f_norm == target or f_norm == target + "/index":
            return m
    return None


def tarjan(nodes, edges):
    index, stack, onstack, idx_of, low, result = {}, [], set(), {}, {}, []
    counter = [0]

    def strong(v):
        idx_of[v] = low[v] = counter[0]
        counter[0] += 1
        stack.append(v)
        onstack.add(v)
        for w in edges.get(v, []):
            if w not in idx_of:
                strong(w)
                low[v] = min(low[v], low[w])
            elif w in onstack:
                low[v] = min(low[v], idx_of[w])
        if low[v] == idx_of[v]:
            comp = []
            while True:
                w = stack.pop()
                onstack.discard(w)
                comp.append(w)
                if w == v:
                    break
            if len(comp) > 1:
                result.append(sorted(comp))

    sys.setrecursionlimit(10000)
    for v in sorted(nodes):
        if v not in idx_of:
            strong(v)
    return result


def main():
    cfg = load_config()
    max_in = cfg["gates"]["max_fan_in"]
    max_out = cfg["gates"]["max_fan_out"]
    ast_dir = ROOT / "graph" / "ast"
    bundles = []
    for f in sorted(ast_dir.glob("*.json")):
        bundles.append(json.loads(f.read_text()))

    modules = {}       # id -> {repo, file, lang}
    module_files = {}  # id -> file path (repo-relative, for TS resolution)
    uses = []          # (repo, from_module_unprefixed, raw_path, lang)
    unprefixed = {}    # full id -> unprefixed module id
    for b in bundles:
        for m in b["modules"]:
            mid = f"{b['repo']}::{m['id']}"
            unprefixed[mid] = m["id"]
            lang = "python" if m["file"].endswith(".py") else ("typescript" if m["file"].endswith((".ts", ".tsx")) else "rust")
            modules[mid] = {"repo": b["repo"], "file": m["file"], "lang": lang}
            module_files[mid] = m["file"]
            for u in m["uses"]:
                uses.append((b["repo"], m["id"], u["path"], lang))

    # `mod x;` declarations are real internal edges too (parent -> child module)
    for b in bundles:
        for m in b["modules"]:
            parent = m["id"]
            base = parent[:-len("::crate")] if parent.endswith("::crate") else parent
            for child in m.get("mods", []):
                uses.append((b["repo"], parent, "mod::" + base + "::" + child, "__mod__"))

    # resolution happens on unprefixed ids within one repo, then re-prefixed
    repo_mods = {}
    for mid in modules:
        repo_mods.setdefault(modules[mid]["repo"], set()).add(unprefixed[mid])
    edges = {m: set() for m in modules}
    unresolved = 0
    for repo, frm_u, raw, lang in uses:
        frm = f"{repo}::{frm_u}"
        rmods = repo_mods[repo]
        to = None
        if lang == "__mod__":
            # raw is "mod::<full child module id>"; resolve directly
            child = raw[len("mod::"):]
            to = child if child in rmods else None
        elif lang == "rust":
            to = resolve_rust(raw, frm_u, rmods, _crate_names(rmods))
        elif lang == "python":
            to = resolve_python(raw, rmods)
        elif lang == "typescript":
            ts_files = {unprefixed[k]: v for k, v in module_files.items() if k.startswith(repo + "::")}
            to = resolve_ts(raw, frm_u, rmods, ts_files)
        if to:
            to_full = f"{repo}::{to}"
            if to_full != frm and to_full in edges:
                edges[frm].add(to_full)
            elif to_full not in edges:
                unresolved += 1
        else:
            unresolved += 1

    fan_in = {m: 0 for m in modules}
    for frm, tos in edges.items():
        for t in tos:
            fan_in[t] += 1
    fan_out = {m: len(tos) for m, tos in edges.items()}

    # attack-path modules: surface code refs + keywords
    surface = yaml.safe_load((ROOT / "surface.yaml").read_text())
    attack_files = set()
    for e in surface["entries"]:
        code = e.get("code", "")
        for part in code.split(";"):
            attack_files.add(part.strip().split(":")[0])
    for d in surface.get("db_elements", []):
        attack_files.add(d["element"].split("(")[-1].rstrip(")") if "(" in d["element"] else "")

    def on_attack_path(mid):
        info = modules[mid]
        f = info["file"].lower()
        if any(k in f for k in ATTACK_KEYWORDS):
            return True
        return any(info["file"] in af for af in attack_files if af)

    cycles = tarjan(set(modules), edges)
    in_cycle = {m for c in cycles for m in c}

    nodes = []
    for mid in sorted(modules):
        fi, fo = fan_in[mid], fan_out[mid]
        is_hub = fi > max_in or fo > max_out
        nodes.append({
            "id": mid, "repo": modules[mid]["repo"], "file": modules[mid]["file"],
            "lang": modules[mid]["lang"], "fan_in": fi, "fan_out": fo,
            "is_hub": is_hub, "hub_kind": ("both" if fi > max_in and fo > max_out
                                           else "fan-in" if fi > max_in
                                           else "fan-out" if fo > max_out else None),
            "in_cycle": mid in in_cycle, "on_attack_path": on_attack_path(mid),
            "critical": is_hub and on_attack_path(mid),
        })
    nodes.sort(key=lambda n: (n["fan_in"] + n["fan_out"]), reverse=True)
    stats = {
        "modules": len(nodes),
        "edges": sum(len(v) for v in edges.values()),
        "total_import_statements": len(uses),
        "unresolved_imports": unresolved,
        "hubs": [n["id"] for n in nodes if n["is_hub"]],
        "hub_count": sum(1 for n in nodes if n["is_hub"]),
        "critical_nodes": [n["id"] for n in nodes if n["critical"]],
        "cycles": cycles,
        "cycle_count": len(cycles),
        "max_fan_in": max((n["fan_in"] for n in nodes), default=0),
        "max_fan_out": max((n["fan_out"] for n in nodes), default=0),
        "top_fan_in": [(n["id"], n["fan_in"]) for n in sorted(nodes, key=lambda x: -x["fan_in"])[:10]],
        "top_fan_out": [(n["id"], n["fan_out"]) for n in sorted(nodes, key=lambda x: -x["fan_out"])[:10]],
    }
    out = ROOT / "graph"
    (out / "deps.json").write_text(json.dumps({"nodes": nodes, "stats": stats}, indent=1, sort_keys=True))
    lines = ["# Dependency graph — fan-in / fan-out (baseline)\n",
             f"Modules: {stats['modules']}, internal edges: {stats['edges']}, "
             f"unresolved (external/relative-miss) imports: {stats['unresolved_imports']}\n",
             f"Hubs (fan-in > {max_in} or fan-out > {max_out}): {stats['hub_count']}\n",
             f"Critical nodes (hub AND on an attack path): {len(stats['critical_nodes'])}\n",
             f"Dependency cycles: {stats['cycle_count']}\n",
             "\n## Top fan-in (blast radius)\n"]
    for mid, v in stats["top_fan_in"]:
        lines.append(f"- {mid}: {v}")
    lines.append("\n## Top fan-out (coupling)\n")
    for mid, v in stats["top_fan_out"]:
        lines.append(f"- {mid}: {v}")
    lines.append("\n## Hubs\n")
    for n in nodes:
        if n["is_hub"]:
            lines.append(f"- {n['id']} fan-in={n['fan_in']} fan-out={n['fan_out']} kind={n['hub_kind']} attack_path={n['on_attack_path']} {'CRITICAL' if n['critical'] else ''}")
    lines.append("\n## Cycles\n")
    for c in cycles:
        lines.append(f"- {' -> '.join(c)} -> {c[0]}")
    (ROOT / "reports").mkdir(exist_ok=True)
    (ROOT / "reports" / "deps-report.md").write_text("\n".join(lines) + "\n")
    print(json.dumps(stats, indent=1, sort_keys=True))


if __name__ == "__main__":
    main()
