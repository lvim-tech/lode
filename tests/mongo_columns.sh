#!/bin/sh
# tests/mongo_columns.sh — a MongoDB result's columns come from a sample, not one document.
#
# The columns used to be the fields of the first document, so in a collection with
# mixed shapes most fields had no column at all. Against a real mongod in a --rm
# container: mixed documents, paging across the end of the sample, the field beyond
# the sample, and `schema.columns`. Skips when docker, jq or the image is missing.
#
#   scripts/build && tests/mongo_columns.sh
set -e

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${LODE_DAEMON:-$ROOT/build/loded}
[ -x "$BIN" ] || { echo "mongo_columns: no loded binary — run scripts/build first" >&2; exit 1; }
if [ -z "$LODE_DAEMON" ] && [ "$ROOT/src/drivers/mongodb.rs" -nt "$BIN" ]; then
    echo "mongo_columns: $BIN is older than src/drivers/mongodb.rs — run scripts/build first" >&2
    exit 1
fi
command -v jq >/dev/null || { echo "mongo_columns: skipped — jq is required"; exit 0; }
command -v docker >/dev/null || { echo "mongo_columns: skipped — needs docker"; exit 0; }
IMAGE=${LODE_TEST_MONGO_IMAGE:-mongo:8.0}
docker image inspect "$IMAGE" >/dev/null 2>&1 || { echo "mongo_columns: skipped — no $IMAGE image locally"; exit 0; }

WORK=$(mktemp -d)
ENGINE_PID=""
BOX="lode-mongo-columns-$$"
cleanup() {
    [ -n "$ENGINE_PID" ] && kill "$ENGINE_PID" 2>/dev/null || true
    docker rm -f "$BOX" >/dev/null 2>&1 || true
    rm -rf "$WORK" 2>/dev/null || true
    return 0
}
trap cleanup EXIT

docker run -d --rm --name "$BOX" -p 127.0.0.1::27017 "$IMAGE" >/dev/null 2>&1 || {
    echo "mongo_columns: skipped — the container would not start"
    exit 0
}
DB_PORT=$(docker port "$BOX" 27017/tcp | head -1 | sed 's/.*://')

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
    i=0
    while [ "$i" -lt 300 ]; do
        line=$(jq -c --slurp "map(select($1)) | last // empty" "$OUT" 2>/dev/null || true)
        if [ -n "$line" ] && [ "$line" != "null" ]; then
            printf '%s\n' "$line"
            return 0
        fi
        sleep 0.1
        i=$((i + 1))
    done
    printf '{"ok":false,"error":"TIMED OUT waiting for %s"}\n' "$1"
}
check() {
    if [ "$2" = "$3" ]; then
        printf 'ok   %-44s %s\n' "$1" "$2"
    else
        printf 'FAIL %-44s got %s, want %s\n' "$1" "$2" "$3"
        FAILED=1
    fi
}

NEXT=10
# run STATEMENT → the call id, once the statement is over.
run() {
    NEXT=$((NEXT + 1))
    stmt=$(printf '%s' "$1" | jq -Rs .)
    send "{\"id\":$NEXT,\"method\":\"query.execute\",\"params\":{\"conn_id\":$CONN,\"statement\":$stmt,\"confirm\":true}}"
    call=$(await ".id == $NEXT" | jq -r '.result.call_id')
    await ".method == \"query.state\" and .params.call_id == $call and .params.status != \"running\"" >/dev/null
    printf '%s' "$call"
}
page() {
    NEXT=$((NEXT + 1))
    send "{\"id\":$NEXT,\"method\":\"query.page\",\"params\":{\"call_id\":$1,\"from\":$2,\"n\":$3}}"
    await ".id == $NEXT"
}

send "{\"id\":2,\"method\":\"conn.connect\",\"params\":{\"driver\":\"mongodb\",\"params\":{\"host\":\"127.0.0.1\",\"port\":\"$DB_PORT\",\"database\":\"probe\"},\"auth\":{\"kind\":\"none\"},\"tls\":{\"mode\":\"disable\"}}}"
i=0
CONN=""
while [ "$i" -lt 10 ] && [ -z "$CONN" ]; do
    CONN=$(await '.id == 2' | jq -r '.result.conn_id // empty')
    [ -n "$CONN" ] && break
    sleep 2
    : >"$OUT"
    send "{\"id\":2,\"method\":\"conn.connect\",\"params\":{\"driver\":\"mongodb\",\"params\":{\"host\":\"127.0.0.1\",\"port\":\"$DB_PORT\",\"database\":\"probe\"},\"auth\":{\"kind\":\"none\"},\"tls\":{\"mode\":\"disable\"}}}"
    i=$((i + 1))
done
check "connected" "$([ -n "$CONN" ] && echo true || echo false)" "true"
[ -n "$CONN" ] || { echo "mongo_columns: FAIL"; exit 1; }

# Mixed shapes, then a plain tail long enough to page past the sample. Document 150
# has a field nothing before it has, past the end of the sample.
DOCS=$(jq -cn '[
    {_id: 1, question: "open", answercorrectopen: "x"},
    {_id: 2, question: "multi", answersmultiple: [1, 2]},
    {_id: 3, type: "alt", question: "alt"}
] + [range(4; 251) | {_id: ., question: "q"} + (if . == 150 then {late: true} else {} end)]')
run "{\"insert\": \"mixed\", \"documents\": $DOCS}" >/dev/null

CALL=$(run '{"find": "mixed", "sort": {"_id": 1}}')
FIRST=$(page "$CALL" 0 50)
check "every sampled field has a column" \
    "$(printf '%s' "$FIRST" | jq -c '[.result.columns[].name]')" \
    '["_id","question","answercorrectopen","answersmultiple","type","_document"]'
check "a field past the sample has no column" \
    "$(printf '%s' "$FIRST" | jq -c '[.result.columns[].name] | index("late")')" "null"

ROWS=$WORK/rows
: >"$ROWS"
FROM=0
while [ "$FROM" -lt 250 ]; do
    page "$CALL" "$FROM" 50 | jq -c '.result.rows[][0]' >>"$ROWS"
    FROM=$((FROM + 50))
done
check "paging returns every document once, in order" \
    "$(jq -cs 'map(if type == "object" then (.[keys[0]] // .) else . end) | map(tonumber? // .)' "$ROWS" | cksum)" \
    "$(jq -cn '[range(1; 251)]' | cksum)"
LATE=$(page "$CALL" 149 1 | jq -c '.result.rows[0][-1]')
check "the field past the sample is in _document" \
    "$(printf '%s' "$LATE" | jq -r 'tostring | test("late")')" "true"

NEXT=$((NEXT + 1))
send "{\"id\":$NEXT,\"method\":\"schema.columns\",\"params\":{\"conn_id\":$CONN,\"object\":{\"name\":\"mixed\"}}}"
check "schema.columns samples too" \
    "$(await ".id == $NEXT" | jq -c '[.result.columns[].name]')" \
    '["_id","question","answercorrectopen","answersmultiple","type","_document"]'

EMPTY=$(page "$(run '{"find": "absent"}')" 0 50)
check "a collection with nothing in it has no rows" "$(printf '%s' "$EMPTY" | jq -c '.result.rows | length')" "0"

exec 3>&-
if [ "$FAILED" -eq 0 ]; then
    echo "mongo_columns: PASS"
else
    echo "mongo_columns: FAIL"
fi
exit $FAILED
