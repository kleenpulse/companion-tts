#!/usr/bin/env bash
# Boot the bundled app on a CI runner (Linux or macOS) and prove it starts:
# the process survives, the bundled espeak-ng data resolves, and the attention
# hook it installs appends a line without printing anything.
#
# Linux needs a display and a session bus:
#   dbus-run-session -- xvfb-run -a bash scripts/ci-smoke.sh
#
# This cannot hear the boot chime or judge transparency — it only catches a
# build that crashes or ships without its resources. Leaves a screenshot and
# the app log in smoke-out/.
set -euo pipefail

BUNDLE=src-tauri/target/release/bundle
APP_ID=com.vxrcel.companion-tts
OUT=smoke-out
mkdir -p "$OUT"

case "$(uname -s)" in
  Linux)
    BIN=$(ls "$BUNDLE"/appimage/*.AppImage | head -n 1)
    chmod +x "$BIN"
    # No FUSE on the runner, and no GPU behind xvfb.
    export APPIMAGE_EXTRACT_AND_RUN=1
    export WEBKIT_DISABLE_DMABUF_RENDERER=1
    DATA="${XDG_DATA_HOME:-$HOME/.local/share}/$APP_ID"
    shot() { import -window root "$1"; }
    ;;
  Darwin)
    APP=$(ls -d "$BUNDLE"/macos/*.app | head -n 1)
    BIN=$(find "$APP/Contents/MacOS" -type f -perm -u+x | head -n 1)
    DATA="$HOME/Library/Application Support/$APP_ID"
    shot() { screencapture -x "$1"; }
    ;;
  *)
    echo "unsupported platform: $(uname -s)" >&2
    exit 1
    ;;
esac

echo "launching: $BIN"
"$BIN" >"$OUT/app.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT

fail() {
  echo "SMOKE FAILED: $1" >&2
  echo "--- app log ---" >&2
  cat "$OUT/app.log" >&2 || true
  exit 1
}

# Long enough for the webviews to load and the setup hook to finish.
sleep 25
kill -0 "$pid" 2>/dev/null || fail "the app exited during startup"
shot "$OUT/screen.png" || echo "screenshot unavailable on this runner"

grep -q "espeak-ng-data exists: true" "$OUT/app.log" \
  || fail "bundled espeak-ng data did not resolve"

# The runner has no ~/.claude, so this also covers a first run before Claude
# Code has ever started: the install must work on the first attempt.
if grep -q "hook install failed" "$OUT/app.log"; then
  fail "the attention hook install reported an error"
fi

SETTINGS="$HOME/.claude/settings.json"
[ -f "$SETTINGS" ] || fail "the attention hook was not installed ($SETTINGS missing)"
cp "$SETTINGS" "$OUT/claude-settings.json"

# Run the exact command Claude Code would, for both payload shapes.
for event in PermissionRequest Notification; do
  cmd=$(node -e '
    const s = JSON.parse(require("fs").readFileSync(process.argv[1], "utf8"));
    process.stdout.write(s.hooks[process.argv[2]][0].hooks[0].command);
  ' "$SETTINGS" "$event")
  echo "$event hook: $cmd"
  payload="{\"session_id\":\"smoke-$event\",\"hook_event_name\":\"$event\",\"tool_name\":\"Bash\",\"message\":\"smoke\"}"
  printed=$(printf '%s\n' "$payload" | sh -c "$cmd")
  [ -z "$printed" ] || fail "$event hook wrote to stdout: $printed"
  tail -n 1 "$DATA/notifications.jsonl" | grep -q "smoke-$event" \
    || fail "$event hook did not append to notifications.jsonl"
done

kill -0 "$pid" 2>/dev/null || fail "the app died while the hooks ran"
echo "smoke ok"
