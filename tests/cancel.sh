#!/bin/sh
# tests/cancel.sh — a cancel stops what it says it stopped.
#
# Three promises, each against a real SQLite file (no network, no server):
#
#   1. A RUNNING statement on an embedded engine is interrupted. SQLite had no
#      cancel at all; a recursive CTE over a big range held the connection to
#      its end while the call read "cancelled".
#   2. A statement cancelled while it WAITED for the connection never runs. It
#      used to wait its turn, run in full — a CREATE TABLE included — and only
#      then report "cancelled".
#   3. A disconnect stops what is running on the connection and answers within
#      seconds, instead of leaving the statement running on a link the person
#      had closed.
#
# The conversation is driven from python3 (stdlib only) because three of these
# need to send while an answer is still outstanding, which a fifo and `jq`
# make into a guessing game.
#
#   scripts/build && tests/cancel.sh
set -e

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${LODE_DAEMON:-$ROOT/build/loded}
[ -x "$BIN" ] || BIN=$ROOT/target/debug/loded
if [ ! -x "$BIN" ]; then
    echo "cancel: no loded binary — run scripts/build first" >&2
    exit 1
fi
command -v python3 >/dev/null || {
    echo "cancel: python3 is required" >&2
    exit 1
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

LODE_DATA_DIR=$WORK/data \
    LVIM_KEYRING_SOCK=$WORK/agent.sock \
    LVIM_KEYRING_VAULT=$WORK/keyring.vault \
    python3 -I - "$ROOT/tests" "$BIN" "$WORK/cancel.sqlite" <<'PY'
import sys, time
sys.path.insert(0, sys.argv[1])
from engine import Engine, scalar

e = Engine(sys.argv[2])
db = sys.argv[3]

# A statement that runs for minutes unless something stops it.
SLOW = ("WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 2000000000) "
        "SELECT count(*) FROM c")

e.result("rpc.hello", {})
conn = e.result("conn.connect", {"driver": "sqlite", "params": {"file": db}})["conn_id"]

# 1. interrupt a running statement
call = e.execute(conn, SLOW)
time.sleep(0.3)
t0 = time.time()
e.result("query.cancel", {"call_id": call})
st = e.state(call, 5)
took = time.time() - t0
e.check(st is not None and st["params"]["state"] == "cancelled" and took < 3,
        "a running SQLite statement is interrupted (%.2fs)" % took)

# 2. a statement cancelled in the queue never runs
slow = e.execute(conn, SLOW)
queued = e.execute(conn, "CREATE TABLE made_while_queued(x)")
e.result("query.cancel", {"call_id": queued})
e.result("query.cancel", {"call_id": slow})
st = e.state(queued, 5)
e.check(st is not None and st["params"]["state"] == "cancelled", "the queued statement reports cancelled")
e.state(slow, 5)
look = e.execute(conn, "SELECT count(*) FROM sqlite_master WHERE name = 'made_while_queued'")
e.state(look)
rows = e.result("query.page", {"call_id": look, "from": 0, "n": 10}).get("rows") or [[None]]
e.check(scalar(rows[0][0]) == "0", "the queued CREATE TABLE never reached the database")

# 3. disconnect stops what is running
running = e.execute(conn, SLOW)
time.sleep(0.3)
t0 = time.time()
r = e.reply(e.send("conn.disconnect", {"conn_id": conn}), 10)
took = time.time() - t0
e.check(r is not None and "error" not in r and took < 4,
        "disconnect answers while a statement runs (%.2fs)" % took)
st = e.state(running, 5)
e.check(st is not None and st["params"]["state"] == "cancelled",
        "the running statement is cancelled by the disconnect")

failed = e.close("cancel")

# 4. a statement timeout stops a statement that runs past it
t = Engine(sys.argv[2], {"LODE_STATEMENT_TIMEOUT": "1"})
t.result("rpc.hello", {})
tc = t.result("conn.connect", {"driver": "sqlite", "params": {"file": db}})["conn_id"]
t0 = time.time()
long = t.execute(tc, SLOW)
st = t.state(long, 6)
took = time.time() - t0
t.check(st is not None and st["params"]["state"] == "failed"
        and "LODE_STATEMENT_TIMEOUT" in (st["params"].get("error") or "") and took < 4,
        "LODE_STATEMENT_TIMEOUT stops a long statement (%.2fs)" % took)
quick = t.execute(tc, "SELECT 1")
st = t.state(quick, 5)
t.check(st is not None and st["params"]["state"] == "done", "the connection is usable after the timeout")
failed += t.close("cancel: timeout")
sys.exit(1 if failed else 0)
PY
