#!/usr/bin/env bash
# opcode (RatKnight fork) — build from the fork's `rat` branch and install for
# this user. Run by opcode-update.timer; safe to run by hand.
#
# Only commits on RatKnight/opcode `rat` are ever built. Upstream changes reach
# this machine only after someone merges them into `rat`.
#
#   opcode-update.sh            update if `rat` has new commits
#   opcode-update.sh --force    rebuild and reinstall the current commit
set -euo pipefail

REPO_URL="https://github.com/RatKnight/opcode.git"
BRANCH="rat"
BOX="opcode-build"
STATE_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/opcode-rat"
SRC="$STATE_DIR/src"
BIN_DIR="$HOME/.local/bin"
APP_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
ICON_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/128x128/apps"
INSTALLED_FILE="$STATE_DIR/installed-commit"
FAIL_COUNT_FILE="$STATE_DIR/fetch-failures"
LOG="$STATE_DIR/update.log"
BUN="${BUN:-/home/linuxbrew/.linuxbrew/bin/bun}"

mkdir -p "$STATE_DIR" "$BIN_DIR" "$APP_DIR" "$ICON_DIR"
exec > >(tee -a "$LOG") 2>&1
echo "=== $(date -Is) opcode update check ==="

alert() {
  # $1 = title, $2 = body (must say how to fix it)
  notify-send --urgency=critical --app-name=opcode "$1" "$2" 2>/dev/null || true
  echo "ALERT: $1 — $2"
}

# --- fetch ---------------------------------------------------------------
if [ ! -d "$SRC/.git" ]; then
  git clone --quiet --branch "$BRANCH" "$REPO_URL" "$SRC"
fi
if ! git -C "$SRC" fetch --quiet origin "$BRANCH"; then
  # Network blips are normal: only alert after 3 failures in a row.
  n=$(( $(cat "$FAIL_COUNT_FILE" 2>/dev/null || echo 0) + 1 ))
  echo "$n" > "$FAIL_COUNT_FILE"
  if [ "$n" -ge 3 ]; then
    alert "opcode can't check for updates" \
      "Fetching $REPO_URL failed $n times in a row. Check your internet connection, then run: ~/.local/bin/opcode-update.sh   (log: $LOG)"
  fi
  exit 0
fi
rm -f "$FAIL_COUNT_FILE"

target=$(git -C "$SRC" rev-parse "origin/$BRANCH")
installed=$(cat "$INSTALLED_FILE" 2>/dev/null || true)
if [ "${1:-}" != "--force" ] && [ "$target" = "$installed" ]; then
  echo "Up to date at ${target:0:8}"
  exit 0
fi
echo "Building ${target:0:8} (installed: ${installed:0:8})"
git -C "$SRC" checkout --quiet --force --detach "$target"
git -C "$SRC" clean -fdxq -e node_modules -e src-tauri/target

# --- build -----------------------------------------------------------------
fail() {
  alert "opcode update failed (${target:0:8})" \
    "$1 The installed version still works. To retry: ~/.local/bin/opcode-update.sh --force   Details: $LOG"
  exit 1
}

if ! distrobox list 2>/dev/null | grep -q " $BOX "; then
  fail "The '$BOX' build container is missing. Recreate it (see packaging/linux/README.md in the repo)."
fi

cd "$SRC"
# Lockfile must match package.json; install scripts stay blocked (bun default).
"$BUN" install --frozen-lockfile || fail "JavaScript dependencies didn't install (bun install)."
"$BUN" run build || fail "The frontend build failed (bun run build)."
distrobox enter "$BOX" -- bash -c "cd '$SRC/src-tauri' && cargo test --lib --locked --quiet" \
  || fail "The Rust tests failed, so the update was not installed."
distrobox enter "$BOX" -- bash -c "cd '$SRC/src-tauri' && OPCODE_COMMIT='$target' cargo build --release --locked --bin opcode --features custom-protocol" \
  || fail "The Rust build failed (cargo build)."

# --- install (atomic replace) ---------------------------------------------------
install -m 0755 "$SRC/src-tauri/target/release/opcode" "$BIN_DIR/.opcode.new"
mv -f "$BIN_DIR/.opcode.new" "$BIN_DIR/opcode"
install -m 0644 "$SRC/src-tauri/icons/128x128.png" "$ICON_DIR/opcode-rat.png"
install -m 0644 "$SRC/packaging/linux/opcode-rat.desktop" "$APP_DIR/opcode-rat.desktop"
sed -i "s|@BIN@|$BIN_DIR/opcode|" "$APP_DIR/opcode-rat.desktop"
install -m 0755 "$SRC/packaging/linux/opcode-update.sh" "$BIN_DIR/opcode-update.sh"
install -m 0755 "$SRC/packaging/linux/opcode-upstream-check.sh" "$BIN_DIR/opcode-upstream-check.sh"
update-desktop-database "$APP_DIR" 2>/dev/null || true

echo "$target" > "$INSTALLED_FILE"
echo "Installed ${target:0:8}"
if [ -n "$installed" ]; then
  notify-send --app-name=opcode "opcode updated" \
    "Installed ${target:0:8}: $(git -C "$SRC" log -1 --format=%s "$target"). Restart opcode to use it." 2>/dev/null || true
fi
