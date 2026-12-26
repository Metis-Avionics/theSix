#!/usr/bin/env python3
"""theSix-scoped mitred PoC gate runner.

Stages (all from the vendored PoC generic core in mitred/src/):
  validate_surface -> deps -> clusters -> build-stats adapter -> gates.

The AST is extracted by run-mitred.sh before this runs. The build-stats
adapter is the one theSix-scoped piece: the PoC's build.py needs the full
MITRE graph (Oxigraph store + heatmaps), which does not run in this CI
gate. G3 (technique test coverage) is computed here from surface.json
instead — techniques in entries with at least one validated test — which
is the same definition build.py uses. G6 (CWE validation) is enforced by
validate_surface.py running first against the vendored pinned data.

Usage: python3 src/run-mitred.py --root DIR [--record-baseline]
Exit 1 on any failed gate, exactly like the PoC's gates.py.
"""
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(sys.argv[sys.argv.index("--root") + 1]) if "--root" in sys.argv else Path(__file__).resolve().parents[1]
PY = sys.executable


def run(cmd, what):
    print(f"\n=== {what} ===", flush=True)
    r = subprocess.run(cmd)
    if r.returncode != 0:
        print(f"FAILED: {what} (exit {r.returncode})")
        sys.exit(r.returncode)


def filter_self(ast_path):
    """Drop the gate's own vendored tooling from the AST.

    `mitred/tools/ast-extract` lives inside this repo, so a naive extract
    analyses the gate itself — and its syn visitor names (`visit_expr_unsafe`)
    flag an `ffi-unsafe` cluster that has nothing to do with theSix. The gate
    analyses theSix, not itself. (testkit/ and tests/ stay: they are theSix's.)
    """
    ast = json.loads(ast_path.read_text())
    ast["modules"] = [m for m in ast["modules"]
                      if not m["file"].startswith("mitred/")]
    keep = {m["id"] for m in ast["modules"]}
    ast["functions"] = [f for f in ast["functions"]
                        if f["module"] in keep]
    ast_path.write_text(json.dumps(ast, indent=1, sort_keys=True))


def main():
    record = "--record-baseline" in sys.argv
    src = ROOT / "src"
    filter_self(ROOT / "graph" / "ast" / "theSix-rs.json")
    run([PY, str(src / "validate_surface.py"), "--root", str(ROOT)],
        "validate attack surface")
    run([PY, str(src / "deps.py"), "--root", str(ROOT)],
        "dependency graph + fan-in/fan-out")
    run([PY, str(src / "clusters.py"), "--root", str(ROOT)],
        "AST hypergraph + clusters")
    # Build-stats adapter (see module docstring): G3 inputs from surface.json.
    surf = json.loads((ROOT / "graph" / "surface.json").read_text())
    techs, covered = set(), set()
    for e in surf["entries"]:
        for t in e.get("attack", []):
            techs.add(t)
            if e.get("covered_by_test"):
                covered.add(t)
    (ROOT / "graph" / "build-stats.json").write_text(json.dumps(
        {
            "heatmaps": {
                "techniques_in_surface": len(techs),
                "techniques_test_covered": len(covered),
            },
            "note": "CI-scoped build stats: coverage computed from "
                    "surface.json (validated test names). The full PoC build "
                    "stage (Oxigraph graph + heatmaps) runs in the multi-repo "
                    "PoC, not here.",
        },
        indent=1, sort_keys=True))
    print(f"techniques in surface: {len(techs)}, test-covered: {len(covered)}")
    gate_cmd = [PY, str(src / "gates.py"), "--root", str(ROOT)]
    if record:
        gate_cmd.append("--record-baseline")
    run(gate_cmd, "regression gates")
    print("\nmitred PoC gate complete. See mitred/gates/last-run.json.")


if __name__ == "__main__":
    main()
