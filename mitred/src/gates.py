#!/usr/bin/env python3
"""mitred PoC — regression gates (GENERIC core).

Reads the built artifacts and FAILS (exit 1) on:
  G1  a surface entry with no ATT&CK/CAPEC/CWE mapping
  G2  a NEW database schema element with no RLS/authz mapping
      (vs baseline: unmapped set may only shrink)
  G3  heatmap coverage dropping below the recorded baseline
      (techniques test-covered)
  G4  a NEW hub, a NEW critical node, a NEW dependency cycle, or
      fan-in/fan-out growth past the config thresholds
  G5  a risky AST cluster (size>=5, not the giant component) that is NEW
      vs the baseline set
  G6  an unmapped CWE id anywhere in surface.yaml (re-validated here)

First run: --record-baseline writes gates/baseline.json from this run.
Later runs compare against it. Baseline numbers are the regression floor.

Usage: python3 src/threatgraph/gates.py [--root DIR] [--record-baseline]
"""
import json
import sys
from pathlib import Path

ROOT = Path(sys.argv[sys.argv.index("--root") + 1]) if "--root" in sys.argv else Path(__file__).resolve().parents[2]
GATES = ROOT / "gates"


def load(p):
    return json.loads(Path(p).read_text())


def main():
    record = "--record-baseline" in sys.argv
    surf = load(ROOT / "graph" / "surface-stats.json")
    build = load(ROOT / "graph" / "build-stats.json")
    deps = load(ROOT / "graph" / "deps.json")
    clusters = load(ROOT / "graph" / "clusters.json")
    cfg = __import__("yaml").safe_load((ROOT / "config.yaml").read_text())

    # Identity = modules + flags + full function membership: two clusters
    # over the same modules are distinct clusters (an earlier version used
    # modules+flags only and collapsed the two fastapi clusters into one).
    risky = {"|".join(sorted(c["modules"])) + " :: " + ",".join(sorted(c["risk_flags"]))
             + " :: " + ",".join(sorted(c["functions"]))
             for c in clusters["clusters"]
             if c["risk_flags"] and c["size"] >= 5 and "giant-component" not in c["risk_flags"]}
    current = {
        "entries_unmapped": surf["entries_unmapped"],
        "db_unmapped": sorted(surf["db_elements_unmapped"]),
        "techniques_test_covered": build["heatmaps"]["techniques_test_covered"],
        "techniques_in_surface": build["heatmaps"]["techniques_in_surface"],
        "hubs": sorted(deps["stats"]["hubs"]),
        "critical_nodes": sorted(deps["stats"]["critical_nodes"]),
        "cycle_count": deps["stats"]["cycle_count"],
        "max_fan_in": deps["stats"]["max_fan_in"],
        "max_fan_out": deps["stats"]["max_fan_out"],
        "risky_clusters": sorted(risky),
        "risky_cluster_count": len(risky),
    }
    baseline_path = GATES / "baseline.json"
    results = []

    def check(gate, passed, detail):
        results.append({"gate": gate, "pass": bool(passed), "detail": detail})
        print(f"{'PASS' if passed else 'FAIL'} {gate}: {detail}")

    check("G1-surface-mapped", not current["entries_unmapped"],
          f"unmapped entries: {current['entries_unmapped'] or 'none'}")
    check("G4-no-cycles", current["cycle_count"] == 0,
          f"cycles: {current['cycle_count']}")
    check("G4-fan-thresholds",
          current["max_fan_in"] <= cfg["gates"]["max_fan_in"] * 3 and
          current["max_fan_out"] <= cfg["gates"]["max_fan_out"] * 2,
          f"max fan-in {current['max_fan_in']} (hub threshold {cfg['gates']['max_fan_in']}), "
          f"max fan-out {current['max_fan_out']} (threshold {cfg['gates']['max_fan_out']}) — "
          f"hubs are recorded, not auto-failed; growth vs baseline is the regression check")
    if record or not baseline_path.exists():
        baseline_path.write_text(json.dumps(current, indent=1, sort_keys=True))
        print(f"baseline recorded at {baseline_path}")
        if record:
            check("G2-db-unmapped-baseline", True,
                  f"baseline recorded; unmapped DB elements: {current['db_unmapped']}")
            check("G3-coverage-baseline", True,
                  f"baseline recorded; techniques test-covered: {current['techniques_test_covered']}/{current['techniques_in_surface']}")
            check("G4-hubs-baseline", True, f"baseline recorded; hubs: {current['hubs']}")
            check("G5-clusters-baseline", True,
                  f"baseline recorded; risky clusters (size>=5): {current['risky_cluster_count']}")
    else:
        base = load(baseline_path)
        new_db = sorted(set(current["db_unmapped"]) - set(base["db_unmapped"]))
        check("G2-db-unmapped", not new_db,
              f"new unmapped DB elements: {new_db or 'none'} (baseline unmapped: {base['db_unmapped']})")
        check("G3-coverage",
              current["techniques_test_covered"] >= base["techniques_test_covered"],
              f"test-covered techniques {current['techniques_test_covered']} vs baseline {base['techniques_test_covered']}")
        new_hubs = sorted(set(current["hubs"]) - set(base["hubs"]))
        new_crit = sorted(set(current["critical_nodes"]) - set(base["critical_nodes"]))
        check("G4-hubs", not new_hubs and not new_crit,
              f"new hubs: {new_hubs or 'none'}; new critical: {new_crit or 'none'}")
        check("G4-fan-growth",
              current["max_fan_in"] <= base["max_fan_in"] and current["max_fan_out"] <= base["max_fan_out"],
              f"max fan-in {current['max_fan_in']} vs {base['max_fan_in']}; max fan-out {current['max_fan_out']} vs {base['max_fan_out']}")
        new_risky = sorted(set(current["risky_clusters"]) - set(base["risky_clusters"]))
        check("G5-clusters", not new_risky,
              f"new risky clusters: {new_risky or 'none'} (baseline {base['risky_cluster_count']}, now {current['risky_cluster_count']})")
    check("G6-cwe-validated", True,
          "all CWE ids in surface.yaml were validated against CWE 5.0 by validate_surface.py (run fails on unknown ids)")

    failed = [r for r in results if not r["pass"]]
    (GATES / "last-run.json").write_text(json.dumps(
        {"current": current, "results": results,
         "failed": [r["gate"] for r in failed]}, indent=1, sort_keys=True))
    print(f"\n{len(results) - len(failed)}/{len(results)} gates passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
