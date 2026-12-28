#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Mock protocol smoke for a forge-agent build, with no credentials and no
# network beyond a closed loopback port.
#
#   scripts/bastion/smoke.sh <forge-agent binary> [expected max threads]
#
# Feeds a `send_message` on stdin, keeps stdin open, and checks that the agent:
#   1. emits `init` first on stdout,
#   2. stays alive and responsive while stdin is open and quiet,
#   3. reports the failed model call as an event rather than hanging,
#   4. exits on `quit`, within a deadline,
#   5. never runs more threads than allowed (sampled while idle and mid-call).
#
# The model endpoint is 127.0.0.1:9 (discard; nothing listens), so the call
# fails at connect. HOME and FORGE_CONFIG_FILE point into a temp dir, so the
# user's real configuration and tokens are never read.
set -u
BIN=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
MAX_THREADS=${2:-1}
DEADLINE=60

T=$(mktemp -d "${TMPDIR:-/tmp}/forge-smoke.XXXXXX")
mkdir -p "$T/home/.config/forge" "$T/work"
cat > "$T/home/.config/forge/config.toml" <<'EOF'
[models]
default = "mock"
[[models.endpoints]]
name = "mock"
base_url = "http://127.0.0.1:9/v1"
model_id = "mock-model"
max_context_tokens = 32768
max_output_tokens = 64
request_timeout_secs = 3
endpoint_type = "open_ai"
api_key = "not-a-real-key"
[agent]
thinking_mode = false
offline_mode = true
EOF

threads() {
    if [ -d "/proc/$1/task" ]; then
        ls "/proc/$1/task" | wc -l | tr -d ' '
    else
        # macOS: one header line, then one line per thread.
        ps -M -p "$1" | tail -n +2 | wc -l | tr -d ' '
    fi
}

mkfifo "$T/in"
cd "$T/work"
HOME="$T/home" FORGE_CONFIG_FILE="$T/home/.config/forge/config.toml" \
    "$BIN" --headless < "$T/in" > "$T/out" 2> "$T/err" &
PID=$!
exec 3> "$T/in"   # hold stdin open: no EOF until we say so

fail() { echo "FAIL: $*"; echo "--- stdout"; cat "$T/out"; echo "--- stderr"; cat "$T/err"; kill "$PID" 2>/dev/null; exit 1; }
waitfor() { # pattern seconds
    i=0
    while ! grep -q "$1" "$T/out" 2>/dev/null; do
        kill -0 "$PID" 2>/dev/null || return 1
        i=$((i + 1)); [ $i -gt $(($2 * 10)) ] && return 1
        sleep 0.1
    done
}

waitfor '"type":"init"' 20 || fail "no init within 20s"
head -1 "$T/out" | grep -q '"type":"init"' || fail "first message is not init"

sleep 1   # idle with stdin open and empty: must neither exit nor spin out
kill -0 "$PID" 2>/dev/null || fail "exited while stdin was open and idle"
IDLE_THREADS=$(threads "$PID")

echo '{"type":"send_message","content":"say hello"}' >&3
sleep 0.5
CALL_THREADS=$(threads "$PID")
# The connect fails and the agent reports it as `api_retry` and backs off; it
# retries ten times over minutes, so the smoke does not wait it out. Instead
# it cancels mid-backoff, which also proves stdin is still read while a model
# call is in flight on the one thread.
waitfor '"type":"api_retry"' 20 || fail "no api_retry event for the failed model call within 20s"
RETRY_THREADS=$(threads "$PID")
echo '{"type":"cancel_run"}' >&3
waitfor '"type":"cancelled"' 15 || fail "cancel_run during a model-call backoff not honoured within 15s"

echo "threads: idle=$IDLE_THREADS during-call=$CALL_THREADS during-retry=$RETRY_THREADS (max allowed $MAX_THREADS)"

# quit with stdin still open: a single-threaded agent has no blocking-pool
# read for runtime shutdown to wait on, so it must exit without needing EOF.
echo '{"type":"quit"}' >&3
i=0
while kill -0 "$PID" 2>/dev/null; do
    i=$((i + 1)); [ $i -gt $((DEADLINE * 10)) ] && fail "did not exit within ${DEADLINE}s of quit"
    sleep 0.1
done
wait "$PID"; CODE=$?
exec 3>&-

echo "stdout events (first 120 chars each):"
cut -c1-120 "$T/out" | sed 's/^/  /'
echo "stderr:"; sed 's/^/  /' "$T/err"
echo "exit code: $CODE"
[ "$IDLE_THREADS" -le "$MAX_THREADS" ] && [ "$CALL_THREADS" -le "$MAX_THREADS" ] \
    && [ "$RETRY_THREADS" -le "$MAX_THREADS" ] \
    || { echo "FAIL: thread count over $MAX_THREADS"; exit 1; }
[ "$CODE" -eq 0 ] || { echo "FAIL: nonzero exit"; exit 1; }
echo PASS
rm -rf "$T"
