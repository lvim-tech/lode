#!/bin/sh
# tests/budget.sh — a result too big to hold is cut, and SAYS it was cut.
#
# With LODE_MAX_RESULT_MB=1 the engine must stop reading a result well before
# it is whole, keep what fits, report no total (the length of what was read is
# not the size of the result), and say why in `truncated`. A result that fits
# must come back whole and say nothing.
#
#   scripts/build && tests/budget.sh
set -e

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${LODE_DAEMON:-$ROOT/build/loded}
[ -x "$BIN" ] || BIN=$ROOT/target/debug/loded
if [ ! -x "$BIN" ]; then
    echo "budget: no loded binary — run scripts/build first" >&2
    exit 1
fi
command -v python3 >/dev/null || {
    echo "budget: python3 is required" >&2
    exit 1
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

LODE_MAX_RESULT_MB=1 \
    LODE_DATA_DIR=$WORK/data \
    LVIM_KEYRING_SOCK=$WORK/agent.sock \
    LVIM_KEYRING_VAULT=$WORK/keyring.vault \
    python3 -I - "$ROOT/tests" "$BIN" "$WORK" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
from engine import Engine

e = Engine(sys.argv[2])
work = sys.argv[3]
hello = e.result("rpc.hello", {})
kinds = {d["kind"] for d in hello.get("drivers", [])}

# Each engine's own way of making many wide rows without a table.
BIG = {
    "sqlite": "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 200000) "
              "SELECT x, printf('%.200c', 'x') AS pad FROM c",
    "duckdb": "SELECT range AS x, repeat('x', 200) AS pad FROM range(200000)",
}
for kind, big in BIG.items():
    if kind not in kinds:
        print("  skip %s: not in this build" % kind)
        continue
    conn = e.result("conn.connect", {"driver": kind, "params": {"file": "%s/b.%s" % (work, kind)}})["conn_id"]

    call = e.execute(conn, big)
    e.state(call, 60)
    page = e.result("query.page", {"call_id": call, "from": 0, "n": 10})
    e.check(page.get("truncated") is not None, "%s: a result past the budget says it was cut" % kind)
    e.check(page.get("total") is None, "%s: and claims no total" % kind)
    far = e.result("query.page", {"call_id": call, "from": 199_990, "n": 10})
    e.check(len(far["rows"]) == 0 and far["has_more"] is False,
            "%s: it holds fewer rows than the result has" % kind)

    small = e.execute(conn, "SELECT 1 AS one")
    e.state(small)
    page = e.result("query.page", {"call_id": small, "from": 0, "n": 10})
    e.check(page.get("truncated") is None and page.get("total") == 1,
            "%s: a result that fits is whole and says nothing" % kind)
    e.result("conn.disconnect", {"conn_id": conn})

e.finish("budget")
PY
