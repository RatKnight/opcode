#!/usr/bin/env bash
# Weekly: tell the user when the original opcode project has new commits that
# are not in this fork. It only reads; nothing is merged, built or installed.
set -euo pipefail

UPSTREAM_URL="https://github.com/winfunc/opcode.git"
STATE_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/opcode-rat"
SRC="$STATE_DIR/src"
SEEN_FILE="$STATE_DIR/upstream-notified"
FAIL_COUNT_FILE="$STATE_DIR/upstream-failures"
export GIT_TERMINAL_PROMPT=0

alert() {
  notify-send --app-name=opcode "$1" "$2" 2>/dev/null || true
  echo "$1 — $2"
}

[ -d "$SRC/.git" ] || { echo "Updater has not run yet; nothing to compare."; exit 0; }

if ! git -C "$SRC" fetch --quiet --no-tags "$UPSTREAM_URL" "+main:refs/upstream-watch/main"; then
  n=$(( $(cat "$FAIL_COUNT_FILE" 2>/dev/null || echo 0) + 1 ))
  echo "$n" > "$FAIL_COUNT_FILE"
  if [ "$n" -ge 3 ]; then
    alert "opcode can't check the original project" \
      "$n checks in a row failed. See whether $UPSTREAM_URL still exists and your connection works, then run: ~/.local/bin/opcode-upstream-check.sh"
  fi
  exit 0
fi
rm -f "$FAIL_COUNT_FILE"

head=$(git -C "$SRC" rev-parse refs/upstream-watch/main)
count=$(git -C "$SRC" rev-list --count "refs/remotes/origin/rat..$head")
if [ "$count" -eq 0 ]; then
  echo "No new upstream commits."
elif [ "$head" = "$(cat "$SEEN_FILE" 2>/dev/null || true)" ]; then
  echo "$count upstream commit(s) pending; already notified."
else
  alert "Original opcode has $count new commit(s)" \
    "Nothing was changed. To get them, open a Claude chat in ~/src/opcode and ask: review the new upstream commits and merge the safe ones into rat."
  echo "$head" > "$SEEN_FILE"
fi
