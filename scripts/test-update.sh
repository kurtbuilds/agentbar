#!/usr/bin/env bash
# End-to-end check of silent in-app updates, on this Mac, without GitHub:
#   1. packages an "old" (0.0.1, build 1) and a "new" (0.0.2, build 2) release-style build,
#      both with updates on, ad-hoc signed;
#   2. signs the new zip with the Sparkle key and serves an appcast for it on localhost;
#   3. launches the old build and waits for it to replace itself with the new one and relaunch.
#
# The builds use their own bundle identifier, mock data and a scratch data folder, so they
# never touch the real AgentBar, its database, settings or login item.
#
# Signs with the Sparkle private key in the login Keychain, or SPARKLE_KEY_FILE if set.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
bundle_id=com.kurtbuilds.AgentBar.updatetest
# Resolved (/var → /private/var): the relaunched app's process path is the real one.
work="$(cd "$(mktemp -d "${TMPDIR:-/tmp}/agentbar-update-test.XXXXXX")" && pwd -P)"
port=8765
server=""

cleanup() {
  # Mock data only, nothing to save: no graceful quit needed.
  pkill -KILL -f "$work/old/AgentBar.app/Contents/MacOS/AgentBar" 2>/dev/null || true
  [[ -n "$server" ]] && kill "$server" 2>/dev/null || true
  defaults delete "$bundle_id" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

scripts/package-app.sh --version 0.0.1 --build 1 --updates --bundle-id "$bundle_id" --out "$work/build-old" >/dev/null
scripts/package-app.sh --version 0.0.2 --build 2 --updates --bundle-id "$bundle_id" --out "$work/build-new" >/dev/null
mkdir -p "$work/old" "$work/feed" "$work/data"
ditto "$work/build-old/AgentBar.app" "$work/old/AgentBar.app"
cp "$work/build-new/AgentBar-0.0.2.zip" "$work/feed/"

sign_update=app/build/SourcePackages/artifacts/sparkle/Sparkle/bin/sign_update
key_args=()
[[ -n "${SPARKLE_KEY_FILE:-}" ]] && key_args=(--ed-key-file "$SPARKLE_KEY_FILE")
signature="$("$sign_update" ${key_args[@]+"${key_args[@]}"} "$work/feed/AgentBar-0.0.2.zip")"
scripts/write-appcast.sh --version 0.0.2 --build 2 --signature "$signature" \
  --url "http://127.0.0.1:$port/AgentBar-0.0.2.zip" > "$work/feed/appcast.xml"

python3 -m http.server "$port" --bind 127.0.0.1 --directory "$work/feed" >"$work/server.log" 2>&1 &
server=$!

# The test builds' own defaults: local feed, check at once, mock data in a scratch folder.
defaults write "$bundle_id" SUFeedURL "http://127.0.0.1:$port/appcast.xml"
defaults write "$bundle_id" SULastCheckTime -date "2000-01-01 00:00:00 +0000"
defaults write "$bundle_id" AgentBarDataDir "$work/data"
defaults write "$bundle_id" AgentBarMock normal

echo "==> Launching 0.0.1; waiting for it to update itself to 0.0.2"
open -n "$work/old/AgentBar.app"
plist="$work/old/AgentBar.app/Contents/Info.plist"
for _ in $(seq 1 90); do
  sleep 2
  current="$(defaults read "$plist" CFBundleShortVersionString 2>/dev/null || true)"
  if [[ "$current" == "0.0.2" ]] && pgrep -f "$work/old/AgentBar.app/Contents/MacOS/AgentBar" >/dev/null; then
    echo "PASS: updated to 0.0.2 and relaunched"
    exit 0
  fi
done
echo "FAIL: still at ${current:-?} after 3 minutes" >&2
echo "--- feed requests" >&2
cat "$work/server.log" >&2
echo "--- Sparkle log" >&2
log show --last 4m --style compact --predicate 'subsystem == "org.sparkle-project.Sparkle" OR process == "Autoupdate" OR process == "Updater"' 2>/dev/null | tail -30 >&2
exit 1
