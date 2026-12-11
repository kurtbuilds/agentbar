#!/usr/bin/env bash
# End-to-end check of "push on quit" (SPEC §4.1) in the real Debug app.
#
# Everything happens in a fresh scratch folder: the app runs with
# `-AgentBarDataDir <scratch>/data` (database + stand-in iCloud Drive) and
# HOME=<scratch>/home, where the source logs are copies of `fixtures/`. No real
# data, logs or iCloud Drive folder is read or written. Each instance is quit
# with SIGTERM to its own PID, which the app handles like the Quit menu item.
#
#   0. First launch shows onboarding (a sheet): SIGTERM still quits at once.
#   1. Rows ingested after the launch push are pending at quit: quitting pushes
#      them (new month snapshot, machine.json, archive.last_push_ms) and exits.
#   2. Archive folder read-only: the quit push fails, the app still exits
#      promptly and records archive.last_error; the month stays dirty.
#   3. Archive push stuck (archive.json is a FIFO nobody writes): the app exits
#      at the 10 s cap.
#
# Usage: scripts/e2e-quit-push.sh   (after `just build`; `just e2e-quit` does both)
# Set KEEP=1 to keep the scratch folder.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
app_bundle=${AGENTBAR_APP:-$repo/app/build/Build/Products/Debug/AgentBar.app}
app=$app_bundle/Contents/MacOS/AgentBar
[[ -x $app ]] || { echo "no app at $app_bundle (run \`just build\`)" >&2; exit 1; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/agentbar-e2e-quit.XXXXXX")
home=$scratch/home
data=$scratch/data
db=$data/agentbar.sqlite
archive="$data/iCloud Drive/AgentBar"
log=$scratch/app.log
pid=

cleanup() {
    status=$?
    if [[ -n $pid ]] && kill -0 "$pid" 2>/dev/null; then kill -KILL "$pid" 2>/dev/null || true; fi
    [[ -d $archive ]] && chmod -R u+w "$archive" 2>/dev/null
    if [[ -p $archive/archive.json ]]; then rm -f "$archive/archive.json"; fi
    if [[ $status -eq 0 && -z ${KEEP:-} ]]; then rm -rf "$scratch"; else echo "scratch: $scratch"; fi
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; echo "--- app log ---" >&2; tail -20 "$log" >&2; exit 1; }
ok() { echo "ok: $*"; }
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }
q() { sqlite3 -cmd ".timeout 5000" "$db" "$1"; }
setting() { q "SELECT value FROM setting WHERE key = '$1'"; }

# wait_for <seconds> <description> <command...>: poll until the command succeeds.
wait_for() {
    local limit=$1 what=$2
    shift 2
    local deadline=$((SECONDS + limit))
    until "$@" 2>/dev/null; do
        ((SECONDS < deadline)) || fail "timed out waiting for $what"
        sleep 0.25
    done
}

launch() {
    HOME=$home "$app" -AgentBarDataDir "$data" -ApplePersistenceIgnoreState YES >>"$log" 2>&1 &
    pid=$!
}

# quit_app: SIGTERM, then wait; sets `elapsed` (seconds) and `exit_status`.
quit_app() {
    local start end
    start=$(now_ms)
    kill -TERM "$pid"
    # The app ends itself (default SIGTERM action) 5 s after the 10 s push cap at the latest.
    set +e
    wait "$pid"
    exit_status=$?
    set -e
    end=$(now_ms)
    pid=
    elapsed=$(python3 -c "print(round(($end - $start) / 1000, 2))")
}

lt() { python3 -c "import sys; sys.exit(0 if $1 < $2 else 1)"; }

# Appends one assistant message dated now to a fixture session; prints its month (UTC).
add_event() {
    local n=$1 ts
    ts=$(date -u +%Y-%m-%dT%H:%M:%S.000Z)
    printf '%s\n' "{\"type\":\"assistant\",\"uuid\":\"e2e-$n\",\"timestamp\":\"$ts\",\"sessionId\":\"00000000-0000-4000-8000-00000000000a\",\"cwd\":\"/synthetic/project\",\"requestId\":\"req_e2e_$n\",\"message\":{\"id\":\"msg_e2e_$n\",\"model\":\"claude-opus-4-5-20251101\",\"usage\":{\"input_tokens\":7,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":11}}}" \
        >>"$home/.claude/projects/-synthetic-project/session-a.jsonl"
    date -u +%Y-%m
}

has_setting() { [[ -n $(setting "$1") ]]; }
dirty() { [[ -n $(q "SELECT 1 FROM archive_dirty_month WHERE month = '$1'") ]]; }
pushed_after() { local v; v=$(setting archive.last_push_ms); [[ -n $v && $v -gt $1 ]]; }

mkdir -p "$home" "$data"
cp -R "$repo/fixtures/claude" "$home/.claude"
cp -R "$repo/fixtures/codex" "$home/.codex"
cp -R "$repo/fixtures/antigravity" "$home/.gemini"
echo "scratch: $scratch"

# --- 0. Onboarding sheet open ------------------------------------------------
launch
wait_for 20 "the database" has_setting machine_id
sleep 2 # let the onboarding sheet come up
quit_app
((exit_status == 0)) || fail "quit during onboarding: exit status $exit_status after ${elapsed}s"
lt "$elapsed" 3 || fail "quit during onboarding took ${elapsed}s"
ok "quit during onboarding in ${elapsed}s"

# Finish onboarding the way the sheet would (all detected sources stay enabled; the
# destination defaults to the stand-in iCloud Drive).
q "INSERT OR REPLACE INTO setting (key, value) VALUES ('onboarding_completed_ms', '$(now_ms)')"

# --- 1. Pending rows are pushed at quit ----------------------------------------
launch
wait_for 30 "the launch push" pushed_after 0
machine=$(setting machine_id)
machine_dir="$archive/machines/$machine"
[[ -f $machine_dir/events-2026-11.sqlite ]] || fail "launch push wrote no fixture snapshot"
launch_push=$(setting archive.last_push_ms)
month=$(add_event 1)
wait_for 30 "the new row to be ingested (month $month dirty)" dirty "$month"
[[ ! -e $machine_dir/events-$month.sqlite ]] || fail "events-$month.sqlite exists before quit"
quit_app
((exit_status == 0)) || fail "quit with pending rows: exit status $exit_status"
lt "$elapsed" 10 || fail "quit with pending rows took ${elapsed}s"
pushed_after "$launch_push" || fail "archive.last_push_ms not updated at quit"
quit_push=$(setting archive.last_push_ms)
! dirty "$month" || fail "month $month still dirty after the quit push"
snapshot=$machine_dir/events-$month.sqlite
[[ -f $snapshot ]] || fail "no $snapshot after quit"
[[ $(sqlite3 "$snapshot" "SELECT count(*) FROM usage_event") -ge 1 ]] || fail "empty $snapshot"
manifest_push=$(plutil -extract last_push_ms raw -o - "$machine_dir/machine.json")
# machine.json has the push's start time; the setting its end.
[[ $manifest_push -gt $launch_push && $manifest_push -le $quit_push ]] ||
    fail "machine.json last_push_ms $manifest_push is not this push ($launch_push, $quit_push]"
ok "quit pushed month $month in ${elapsed}s (last_push_ms $launch_push -> $quit_push, machine.json $manifest_push)"

# --- 2. Push fails (read-only archive) ----------------------------------------
launch
wait_for 30 "the launch push" pushed_after "$quit_push"
chmod -R a-w "$archive"
before_error=$(now_ms)
month=$(add_event 2)
wait_for 30 "the new row to be ingested (month $month dirty)" dirty "$month"
quit_app
chmod -R u+w "$archive"
((exit_status == 0)) || fail "quit with a read-only archive: exit status $exit_status"
lt "$elapsed" 10 || fail "quit with a read-only archive took ${elapsed}s"
error_ms=$(setting archive.last_error_ms)
[[ -n $error_ms && $error_ms -ge $before_error ]] || fail "no archive.last_error recorded at quit"
dirty "$month" || fail "month $month not left dirty after a failed push"
ok "read-only archive: quit in ${elapsed}s, recorded \"$(setting archive.last_error)\""

# --- 3. Push stuck: the 10 s cap -----------------------------------------------
before_launch=$(setting archive.last_push_ms)
launch
# The launch push succeeds again (it also pushes the month left dirty above).
wait_for 30 "the launch push" pushed_after "$before_launch"
! dirty "$month" || fail "month $month still dirty after the launch push"
stuck_from=$(setting archive.last_push_ms)
mv "$archive/archive.json" "$archive/archive.json.saved"
mkfifo "$archive/archive.json" # a push blocks opening it
month=$(add_event 3)
wait_for 30 "the new row to be ingested (month $month dirty)" dirty "$month"
quit_app
rm -f "$archive/archive.json"
mv "$archive/archive.json.saved" "$archive/archive.json"
((exit_status == 0)) || fail "quit with a stuck push: exit status $exit_status after ${elapsed}s"
lt 9.5 "$elapsed" || fail "quit with a stuck push took only ${elapsed}s (push not stuck?)"
lt "$elapsed" 12 || fail "quit with a stuck push took ${elapsed}s (cap is 10 s)"
[[ $(setting archive.last_push_ms) == "$stuck_from" ]] || fail "the stuck push finished?"
ok "stuck push: quit at the cap in ${elapsed}s"

echo "PASS"
