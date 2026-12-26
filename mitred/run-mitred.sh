#!/bin/bash
# mitred PoC gate (theSix-scoped) — the entry point the `mitred` xtask gate runs.
#
#   1. Ensure PyYAML (validate_surface/deps/gates need it).
#   2. Build the vendored AST extractor (mitred/tools/ast-extract) if needed.
#   3. Extract theSix's Rust AST into mitred/graph/ast/.
#   4. Run the Python gate stages (mitred/src/run-mitred.py).
#
# Exit codes follow the repo's convention: 1 = a gate failed (fix the code),
# 3 = could not verify (a tool is missing — never mistaken for a pass).
# The gate is deterministic and needs no live service: no HelixDB, no
# Postgres, no network beyond the first ast-extract build (crates.io).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(dirname "$ROOT")"
export PATH="$HOME/.cargo/bin:$PATH"

if ! python3 -c "import yaml" 2>/dev/null; then
    echo "mitred: PyYAML missing — installing into user site..." >&2
    python3 -m pip install --user --break-system-packages pyyaml \
        || { echo "mitred: cannot install PyYAML" >&2; exit 3; }
fi

BIN="$ROOT/tools/ast-extract/target/release/ast-extract"
if [ ! -x "$BIN" ]; then
    echo "mitred: building ast-extract..." >&2
    (cd "$ROOT/tools/ast-extract" && cargo build --release --locked) \
        || { echo "mitred: ast-extract build failed" >&2; exit 3; }
fi

mkdir -p "$ROOT/graph/ast"
"$BIN" "$REPO" theSix > "$ROOT/graph/ast/theSix-rs.json"

python3 "$ROOT/src/run-mitred.py" --root "$ROOT" "$@"
