#!/bin/sh
# tests/tunnel_heals.sh — a forward must outlive the SSH session under it.
#
# This exists because it did not. A tunnelled MongoDB connection stopped
# answering and every statement came back as
#
#     Server selection timeout: No available servers … Address: 127.0.0.1:45551,
#     Error: Kind: I/O error: tls handshake eof
#
# while the daemon's own sockets said what had really happened: the local
# forward (fd 13, LISTEN 127.0.0.1:45551) was still bound and there was no TCP
# connection to the bastion at all. The SSH session had gone — an idle timeout,
# a NAT, a suspend — and the listener went on accepting every connection and
# dropping it the instant the bridge tried to open a channel on a session that
# was not there. `tls handshake eof` is the driver describing that drop. Nothing
# in it names the tunnel, and nothing the user did to the query could help.
#
# So: stand up a private sshd, a MongoDB in a container, and a real connection
# through the tunnel. Ask it something — then KILL the sshd's session child, the
# exact event that used to end the connection's useful life, and ask again. The
# second answer is the whole test.
#
#   scripts/build && tests/tunnel_heals.sh
#
# Everything is on 127.0.0.1, in a mktemp directory and a --rm container; it
# touches nothing in ~ and nothing in /etc, and it skips cleanly when sshd,
# docker or jq is missing.
set -e

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${LODE_DAEMON:-$ROOT/build/loded}
[ -x "$BIN" ] || BIN=$ROOT/target/release/loded
[ -x "$BIN" ] || BIN=$ROOT/target/debug/loded
if [ ! -x "$BIN" ]; then
    echo "tunnel_heals: no loded binary — run scripts/build first" >&2
    exit 1
fi
# A stale binary makes this test report on code that is not the code in the tree.
if [ "$ROOT/src/net.rs" -nt "$BIN" ]; then
    echo "tunnel_heals: $BIN is older than src/net.rs — run scripts/build first" >&2
    exit 1
fi
command -v jq >/dev/null || { echo "tunnel_heals: skipped — jq is required"; exit 0; }
command -v docker >/dev/null || { echo "tunnel_heals: skipped — needs docker for the database"; exit 0; }

SSHD=$(command -v sshd || echo /usr/sbin/sshd)
if [ ! -x "$SSHD" ] || ! command -v ssh-keygen >/dev/null; then
    echo "tunnel_heals: skipped — needs sshd and ssh-keygen"
    exit 0
fi

MONGO_IMAGE=${LODE_TEST_MONGO_IMAGE:-mongo:8.0}
if ! docker image inspect "$MONGO_IMAGE" >/dev/null 2>&1; then
    echo "tunnel_heals: skipped — no $MONGO_IMAGE image locally (nothing is pulled by a test)"
    exit 0
fi

WORK=$(mktemp -d)
SSHD_PID=""
ENGINE_PID=""
BOX="lode-tunnel-heals-$$"
# Every line ends in `|| true`: under `set -e` a kill of something already gone
# would end the trap early and become the script's exit status (see tunnel.sh).
cleanup() {
    [ -n "$SSHD_PID" ] && kill "$SSHD_PID" 2>/dev/null || true
    [ -n "$ENGINE_PID" ] && kill "$ENGINE_PID" 2>/dev/null || true
    docker rm -f "$BOX" >/dev/null 2>&1 || true
    return 0
}
trap cleanup EXIT

USER_NAME=$(id -un)
SSH_PORT=${LODE_TEST_SSH_PORT:-22223}

# ── the database, on a loopback port of its own ─────────────────────────────
docker run -d --rm --name "$BOX" -p 127.0.0.1::27017 "$MONGO_IMAGE" >/dev/null 2>&1 || {
    echo "tunnel_heals: skipped — the container would not start"
    exit 0
}
DB_PORT=$(docker port "$BOX" 27017/tcp | head -1 | sed 's/.*://')
[ -n "$DB_PORT" ] || { echo "tunnel_heals: skipped — no published port"; exit 0; }

wait_port() {
    i=0
    while [ "$i" -lt 150 ]; do
        if command -v ss >/dev/null && ss -ltn 2>/dev/null | grep -q "127.0.0.1:$1"; then return 0; fi
        sleep 0.2
        i=$((i + 1))
    done
    return 1
}
wait_port "$DB_PORT" || { echo "tunnel_heals: skipped — the database never came up"; exit 0; }
# Bound is not the same as ready: mongod accepts long before it answers.
sleep 2

# ── the bastion ─────────────────────────────────────────────────────────────
ssh-keygen -q -t ed25519 -N "" -f "$WORK/hostkey"
ssh-keygen -q -t ed25519 -N "" -f "$WORK/userkey"
cp "$WORK/userkey.pub" "$WORK/authorized_keys"
chmod 600 "$WORK/authorized_keys" "$WORK/hostkey" "$WORK/userkey"

cat >"$WORK/sshd_config" <<CFG
Port $SSH_PORT
ListenAddress 127.0.0.1
HostKey $WORK/hostkey
PidFile $WORK/sshd.pid
AuthorizedKeysFile $WORK/authorized_keys
StrictModes no
UsePAM no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
AllowTcpForwarding yes
PermitTTY no
X11Forwarding no
PrintMotd no
CFG

"$SSHD" -f "$WORK/sshd_config" -D -e >"$WORK/sshd.log" 2>&1 &
SSHD_PID=$!
wait_port "$SSH_PORT" || true
if ! kill -0 "$SSHD_PID" 2>/dev/null; then
    echo "tunnel_heals: skipped — the private sshd would not start:"
    sed 's/^/       /' "$WORK/sshd.log"
    exit 0
fi

# ── the engine ──────────────────────────────────────────────────────────────
IN=$WORK/in
OUT=$WORK/out
mkfifo "$IN"
: >"$OUT"
HOME=$WORK/home LODE_DATA_DIR=$WORK/data "$BIN" <"$IN" >"$OUT" 2>"$WORK/err" &
ENGINE_PID=$!
exec 3>"$IN"

FAILED=0
send() { printf '%s\n' "$1" >&3; }

await() {
    filter=$1
    i=0
    while [ "$i" -lt 300 ]; do
        line=$(jq -c --slurp "map(select($filter)) | last // empty" "$OUT" 2>/dev/null || true)
        if [ -n "$line" ] && [ "$line" != "null" ]; then
            printf '%s\n' "$line"
            return 0
        fi
        sleep 0.1
        i=$((i + 1))
    done
    printf '{"ok":false,"error":"TIMED OUT waiting for %s"}\n' "$filter"
    return 0
}

check() {
    if [ "$2" = "$3" ]; then
        printf 'ok   %-46s %s\n' "$1" "$2"
    else
        printf 'FAIL %-46s got %s, want %s\n' "$1" "$2" "$3"
        FAILED=1
    fi
}
report() { printf '     %-46s %s\n' "$1" "$2"; }

spec() {
    printf '%s' "{\"driver\":\"mongodb\",\"params\":{\"host\":\"127.0.0.1\",\"port\":\"$DB_PORT\",\"database\":\"admin\"},\"auth\":{\"kind\":\"none\"},\"tls\":{\"mode\":\"disable\"},\"tunnel\":{\"host\":\"127.0.0.1\",\"port\":$SSH_PORT,\"user\":\"$USER_NAME\",\"auth\":{\"kind\":\"key\",\"path\":\"$WORK/userkey\",\"passphrase\":\"\"}}}"
}

send '{"id":1,"method":"rpc.hello","params":{}}'
check "engine answers" "$(await '.id == 1' | jq -r '.result.engine')" "lode"
report "private sshd" "127.0.0.1:$SSH_PORT as $USER_NAME, key auth"
report "database" "$MONGO_IMAGE on 127.0.0.1:$DB_PORT"

# ── 1. a real connection through the tunnel ─────────────────────────────────
send "{\"id\":2,\"method\":\"conn.connect\",\"params\":$(spec)}"
CONN=$(await '.id == 2')
CONN_ID=$(printf '%s' "$CONN" | jq -r '.result.conn_id // empty')
check "connected through the tunnel" "$([ -n "$CONN_ID" ] && echo true || echo false)" "true"
[ -n "$CONN_ID" ] || {
    report "its error" "$(printf '%s' "$CONN" | jq -r '.error' | cut -c1-140)"
    echo "tunnel_heals: FAIL"
    exit 1
}

send "{\"id\":3,\"method\":\"conn.databases\",\"params\":{\"conn_id\":$CONN_ID}}"
FIRST=$(await '.id == 3')
check "it answers a question" "$(printf '%s' "$FIRST" | jq -r '.ok')" "true"

# ── 2. the SSH session dies under the connection ────────────────────────────
# sshd forks a child per session; killing the CHILD leaves the bastion itself
# listening, which is exactly the real shape — the far side is still there, the
# session is not. The listener on this side stays bound either way, and that is
# what used to make the connection useless until somebody reconnected by hand.
KILLED=0
for child in $(pgrep -P "$SSHD_PID" 2>/dev/null || true); do
    kill "$child" 2>/dev/null && KILLED=$((KILLED + 1)) || true
done
check "the session was killed" "$([ "$KILLED" -gt 0 ] && echo true || echo false)" "true"
report "sshd children killed" "$KILLED (the bastion itself is still listening)"
sleep 1

# ── 3. the answer that is the whole point ───────────────────────────────────
# The driver re-dials the SAME local port; the bridge finds the session closed,
# re-authenticates, and opens the channel on the new one. Before this, the port
# accepted and dropped every connection and the query failed forever.
send "{\"id\":4,\"method\":\"conn.databases\",\"params\":{\"conn_id\":$CONN_ID}}"
AGAIN=$(await '.id == 4')
check "it answers AFTER the session died" "$(printf '%s' "$AGAIN" | jq -r '.ok')" "true"
report "its error, if it did not" "$(printf '%s' "$AGAIN" | jq -r '.error // "(none)"' | tr '\n' ' ' | cut -c1-140)"

send "{\"id\":5,\"method\":\"conn.disconnect\",\"params\":{\"conn_id\":$CONN_ID}}"
await '.id == 5' >/dev/null

exec 3>&-
sleep 0.5

[ -s "$WORK/err" ] && { echo "--- engine stderr ---"; cat "$WORK/err"; }

if [ "$FAILED" -eq 0 ]; then
    echo "tunnel_heals: PASS"
else
    echo "tunnel_heals: FAIL"
fi
exit $FAILED
