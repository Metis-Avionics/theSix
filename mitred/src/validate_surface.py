#!/usr/bin/env python3
"""mitred PoC — validate + enrich the attack surface (GENERIC core).

- Every ATT&CK / CAPEC / CWE id in surface.yaml must exist in the
  normalized MITRE data (fail loudly otherwise — never invent mappings).
- Every named test must exist in the repo file it cites (grep the file).
- Derives D3FEND coverage per technique from the ingested D3FEND OWL map.
- Writes graph/surface.json + graph/surface-stats.json (counts, not assertions).

Usage: python3 src/threatgraph/validate_surface.py [--root DIR]
"""
import json
import re
import sys
from pathlib import Path

try:
    import yaml
except ImportError:
    yaml = None

ROOT = Path(sys.argv[sys.argv.index("--root") + 1]) if "--root" in sys.argv else Path(__file__).resolve().parents[2]
METIS = ROOT.parent  # ~/workspace/metis


def load_surface():
    text = (ROOT / "surface.yaml").read_text()
    if yaml is None:
        raise SystemExit("PyYAML required: pip install pyyaml")
    return yaml.safe_load(text)


def main():
    # theSix adaptation: the pinned MITRE id lists are vendored reference
    # input under mitred/data/normalized/ (ATT&CK 20.1 / CAPEC 3.9 / CWE 5.0 /
    # D3FEND 1.6.0, extracted from the mitred PoC's normalized data), not a
    # generated artifact under graph/. Everything else is the PoC generic core.
    norm = ROOT / "data" / "normalized"
    attack = json.loads((norm / "attack.json").read_text())
    capec = json.loads((norm / "capec.json").read_text())
    cwe = json.loads((norm / "cwe.json").read_text())
    d3fend = json.loads((norm / "d3fend.json").read_text())
    tech_ids = {t["id"] for t in attack["techniques"]}
    capec_ids = {p["id"] for p in capec["patterns"]}
    cwe_ids = {w["id"] for w in cwe["weaknesses"]}
    d3f_by_tech = {}
    for m in d3fend["attack_map"]:
        d3f_by_tech.setdefault(m["technique"], []).append(m["d3fend"])
    mitig_by_tech = {}
    for e in attack["mitigates"]:
        mitig_by_tech.setdefault(e["technique"], []).append(e["mitigation_stix"])

    surface = load_surface()
    errors, warnings = [], []
    enriched = []
    for e in surface["entries"]:
        for tid in e.get("attack", []):
            if tid not in tech_ids:
                errors.append(f"{e['id']}: ATT&CK {tid} not in ATT&CK 20.1 data")
        for cid in e.get("capec", []):
            if cid not in capec_ids:
                errors.append(f"{e['id']}: {cid} not in CAPEC data")
        for wid in e.get("cwe", []):
            if wid not in cwe_ids:
                errors.append(f"{e['id']}: {wid} not in CWE 5.0 data")
        tests_ok = []
        for t in e.get("tests", []):
            path = METIS / t["file"]
            if not path.exists():
                errors.append(f"{e['id']}: test file missing: {t['file']}")
                continue
            if t["name"] not in path.read_text(errors="ignore"):
                errors.append(f"{e['id']}: test {t['name']} not found in {t['file']}")
            else:
                tests_ok.append(t["name"])
        d3f = sorted({d for tid in e.get("attack", []) for d in d3f_by_tech.get(tid, [])})
        enriched.append({
            **e,
            "tests_verified": tests_ok,
            "d3fend_countermeasures": d3f,
            "attack_mitigations": sorted({m for tid in e.get("attack", []) for m in mitig_by_tech.get(tid, [])}),
            "covered_by_test": bool(tests_ok),
            "has_mapping": bool(e.get("attack") or e.get("capec") or e.get("cwe")),
        })
    for db in surface.get("db_elements", []):
        if not db.get("rls_mapped"):
            warnings.append(f"DB element without RLS/authz mapping: {db['id']} — {db['element']}")

    stats = {
        "entries": len(enriched),
        "entries_with_mapping": sum(1 for e in enriched if e["has_mapping"]),
        "entries_unmapped": [e["id"] for e in enriched if not e["has_mapping"]],
        "entries_covered_by_test": sum(1 for e in enriched if e["covered_by_test"]),
        "entries_uncovered_by_test": [e["id"] for e in enriched if not e["covered_by_test"]],
        "total_techniques_in_surface": len({t for e in enriched for t in e.get("attack", [])}),
        "surface_techniques_with_d3fend": len({t for e in enriched for t in e.get("attack", []) if d3f_by_tech.get(t)}),
        "total_tests_verified": sum(len(e["tests_verified"]) for e in enriched),
        "db_elements": len(surface.get("db_elements", [])),
        "db_elements_unmapped": [d["id"] for d in surface.get("db_elements", []) if not d.get("rls_mapped")],
    }
    out = ROOT / "graph"
    (out / "surface.json").write_text(json.dumps({"entries": enriched, "db_elements": surface.get("db_elements", []), "stats": stats}, indent=1, sort_keys=True))
    (out / "surface-stats.json").write_text(json.dumps(stats, indent=1, sort_keys=True))
    print(json.dumps(stats, indent=1, sort_keys=True))
    for w in warnings:
        print("WARN:", w)
    if errors:
        print("ERRORS:")
        for er in errors:
            print("  -", er)
        sys.exit(1)


if __name__ == "__main__":
    main()
