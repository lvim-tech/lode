#!/bin/sh
# tests/panels.sh — the numbers every panel is laid out from.
#
# "The settings panel is empty" is not a number, and neither end of this work
# can see the window: it opens on a workspace tag that is not displayed, and a
# full-screen grab catches somebody else's terminal. So the drawing is checked
# through what it is drawn FROM.
#
# Three separate bugs this week were invisible drawings that reached the user
# broken. This is the standing answer to that.
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${LODE_GUI:-$ROOT/build/lode}
FAIL=0

[ -x "$BIN" ] || { echo "panels: no client binary at $BIN — run scripts/build-gui first"; exit 2; }
NEWER=$(find "$ROOT/crates/lode-ui/src" -newer "$BIN" -print -quit 2>/dev/null)
[ -z "$NEWER" ] || { echo "panels: STALE — $BIN is older than $NEWER"; exit 2; }

OUT=$(timeout 60 "$BIN" --check-panels 2>&1)
CODE=$?
[ "$CODE" -eq 0 ] || { echo "panels: --check-panels exited $CODE"; FAIL=1; }

# 1. Every width and height positive. A zero width draws a border and nothing
#    else, which is exactly what an empty panel with an edge looks like.
if ! printf '%s' "$OUT" | grep -q "geometry: every width and height is positive"; then
    echo "panels: a width or a height is not positive:"
    printf '%s\n' "$OUT" | grep -i "geometry"
    FAIL=1
fi

# 2. The settings window has its categories, it has as many as it says it
#    has, and ONE of them is the page it opens on. A window with no
#    categories is broken; a window whose list has nothing chosen in it looks
#    like one that failed to load.
#
#    This used to count five collapsible GROUPS in a settings panel. There is
#    no settings panel any more — the gear opens a window with a list beside
#    the detail — so it had been failing on a line the client stopped
#    printing, which is a check that tells you nothing twice a day. The
#    count is not pinned: a category added is ordinary, and a test that has
#    to be edited for it is a test people learn to edit without reading.
LINE=$(printf '%s' "$OUT" | sed -n 's/^settings categories: //p')
N=${LINE%% *}
NAMES=$(printf '%s' "$LINE" | sed -n 's/^[0-9]* (\(.*\))$/\1/p')
case "$N" in
    ''|*[!0-9]*) echo "panels: no settings categories line at all"; FAIL=1 ;;
    0) echo "panels: the settings window has no categories"; FAIL=1 ;;
esac
# As many names as it counted: a count and a list that disagree mean one of
# them is derived from something other than the window.
LISTED=$(printf '%s' "$NAMES" | tr '·' '\n' | grep -c '[^ ]')
if [ -n "$NAMES" ] && [ "$LISTED" != "$N" ]; then
    echo "panels: says $N categories and lists $LISTED"
    FAIL=1
fi
OPEN=$(printf '%s' "$NAMES" | tr -cd '*' | wc -c)
if [ "$OPEN" != "1" ]; then
    echo "panels: $OPEN categories marked as the one it opens on, want exactly 1"
    FAIL=1
fi

if [ "$FAIL" -eq 0 ]; then
    printf '%s\n' "$OUT" | grep -E "^(panel_w|line_h|settings categories)"
    echo "panels: PASS"
    exit 0
fi
echo "panels: FAIL"
exit 1
