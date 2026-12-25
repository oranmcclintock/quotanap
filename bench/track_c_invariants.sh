#!/usr/bin/env bash
# Track C: Zero-network deterministic invariant verification for quotanap hooks.
# Proves:
#   (1) 0-token CompactAdvisory on >500 KB transcript
#   (2) 0-token ModelSwitch advisory on mid-thread model change
#   (3) Stop heartbeat cap at 3 (calls 1..3 -> continue w/ DurationSeconds=180, call 4 -> {})
#   (4) Stop yields strictly {} in Red zone (MOCK_REMAINING=0.04)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
MOCK_AGY="$SCRIPT_DIR/lib/mock_agy.sh"

if [[ -x "$REPO_ROOT/target/release/quotanap" ]]; then
  QUOTANAP_BIN="$REPO_ROOT/target/release/quotanap"
elif command -v quotanap >/dev/null 2>&1; then
  QUOTANAP_BIN="$(command -v quotanap)"
else
  echo "ERROR: quotanap binary not found in target/release/quotanap or PATH" >&2
  exit 1
fi

command -v jq >/dev/null 2>&1 || { echo "ERROR: jq is required" >&2; exit 1; }

TMP_ROOT="$(mktemp -d -t quotanap-track-c-XXXXXX)"
RT_GREEN="$TMP_ROOT/rt-green"
RT_RED="$TMP_ROOT/rt-red"
REPO_GREEN="$TMP_ROOT/repo-green"
REPO_RED="$TMP_ROOT/repo-red"
mkdir -p "$RT_GREEN" "$RT_RED" "$REPO_GREEN" "$REPO_RED"

WATCHER_PIDS=()

cleanup() {
  set +e
  "$QUOTANAP_BIN" control -d "$REPO_GREEN" --runtime-dir "$RT_GREEN" detach >/dev/null 2>&1 || true
  "$QUOTANAP_BIN" control -d "$REPO_RED" --runtime-dir "$RT_RED" detach >/dev/null 2>&1 || true
  for pid in "${WATCHER_PIDS[@]:-}"; do
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

wait_for_watcher() {
  local repo="$1"
  local rt="$2"
  for _ in $(seq 1 50); do
    if "$QUOTANAP_BIN" control -d "$repo" --runtime-dir "$rt" status >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "ERROR: watcher for $repo did not become ready in time" >&2
  return 1
}

echo "=== Track C: Deterministic Invariants ($QUOTANAP_BIN) ==="

# Start Green watcher (--keep-cache-warm)
MOCK_REMAINING=0.80 "$QUOTANAP_BIN" watch \
  -d "$REPO_GREEN" \
  --runtime-dir "$RT_GREEN" \
  --agy-bin "$MOCK_AGY" \
  --poll-secs 60 \
  --keep-cache-warm \
  --plain >"$TMP_ROOT/watcher-green.log" 2>&1 &
WATCHER_PIDS+=("$!")
wait_for_watcher "$REPO_GREEN" "$RT_GREEN"

# ---------------------------------------------------------------------------
# Invariant 1: 0-token CompactAdvisory (600 KB dummy transcript)
# ---------------------------------------------------------------------------
DUMMY_TRANSCRIPT="$TMP_ROOT/dummy_transcript.jsonl"
dd if=/dev/zero bs=1024 count=600 2>/dev/null | tr '\0' 'a' > "$DUMMY_TRANSCRIPT"

PAYLOAD_COMPACT="$(jq -n \
  --arg cwd "$REPO_GREEN" \
  --arg tp "$DUMMY_TRANSCRIPT" \
  '{
    conversationId: "inv-compact-1",
    cwd: $cwd,
    workspacePaths: [$cwd],
    modelName: "gemini-4-neon-medium",
    hookEventName: "PreInvocation",
    invocationNum: 0,
    transcriptPath: $tp
  }')"

OUT_COMPACT="$(printf '%s' "$PAYLOAD_COMPACT" | "$QUOTANAP_BIN" hook \
  --event pre-invocation \
  --runtime-dir "$RT_GREEN" \
  --agy-bin "$MOCK_AGY" \
  --keep-cache-warm)"

printf '%s\n' "$OUT_COMPACT" | jq -e '
  (.injectSteps[0].systemMessage.systemMessage == "") and
  ((.injectSteps[0].systemMessage.metadata.user_markdown // "") | contains("/compact"))
' >/dev/null || {
  echo "FAIL [1] CompactAdvisory assertion failed. Output:" >&2
  echo "$OUT_COMPACT" >&2
  exit 1
}
echo "PASS [1] 0-token CompactAdvisory (systemMessage == \"\", user_markdown contains /compact)"

# ---------------------------------------------------------------------------
# Invariant 2: 0-token ModelSwitch mid-thread
# ---------------------------------------------------------------------------
PAYLOAD_SW1="$(jq -n --arg cwd "$REPO_GREEN" '{
  conversationId: "inv-switch-1",
  cwd: $cwd,
  workspacePaths: [$cwd],
  modelName: "gemini-4-neon-medium",
  hookEventName: "PreInvocation",
  invocationNum: 0
}')"
printf '%s' "$PAYLOAD_SW1" | "$QUOTANAP_BIN" hook \
  --event pre-invocation \
  --runtime-dir "$RT_GREEN" \
  --agy-bin "$MOCK_AGY" \
  --keep-cache-warm >/dev/null

PAYLOAD_SW2="$(jq -n --arg cwd "$REPO_GREEN" '{
  conversationId: "inv-switch-1",
  cwd: $cwd,
  workspacePaths: [$cwd],
  modelName: "gemini-4-hydrogen-high",
  hookEventName: "PreInvocation",
  invocationNum: 1
}')"
OUT_SWITCH="$(printf '%s' "$PAYLOAD_SW2" | "$QUOTANAP_BIN" hook \
  --event pre-invocation \
  --runtime-dir "$RT_GREEN" \
  --agy-bin "$MOCK_AGY" \
  --keep-cache-warm)"

printf '%s\n' "$OUT_SWITCH" | jq -e '
  (.injectSteps[0].systemMessage.systemMessage == "") and
  ((.injectSteps[0].systemMessage.metadata.user_markdown // "") | contains("Model switched mid-thread"))
' >/dev/null || {
  echo "FAIL [2] ModelSwitch assertion failed. Output:" >&2
  echo "$OUT_SWITCH" >&2
  exit 1
}
echo "PASS [2] 0-token ModelSwitch (systemMessage == \"\", user_markdown contains Model switched mid-thread)"

# ---------------------------------------------------------------------------
# Invariant 3: Stop heartbeat cap at 3
# ---------------------------------------------------------------------------
PAYLOAD_PRETOOL="$(sed "s|__REPO_DIR__|$REPO_GREEN|g" "$SCRIPT_DIR/payloads/pre_tool_run_cmd.json" \
  | jq '.conversationId = "inv-hb-1"')"

OUT_PRETOOL="$(printf '%s' "$PAYLOAD_PRETOOL" | "$QUOTANAP_BIN" hook \
  --event pre-tool-use \
  --runtime-dir "$RT_GREEN" \
  --agy-bin "$MOCK_AGY" \
  --keep-cache-warm)"

printf '%s\n' "$OUT_PRETOOL" | jq -e '
  (.decision == "allow") and (.overwrite.NotificationTimeoutSeconds == 180)
' >/dev/null || {
  echo "FAIL [3] PreToolUse did not return allow with overwrite.NotificationTimeoutSeconds == 180. Output:" >&2
  echo "$OUT_PRETOOL" >&2
  exit 1
}

PAYLOAD_STOP="$(sed "s|__REPO_DIR__|$REPO_GREEN|g" "$SCRIPT_DIR/payloads/stop_idle.json" \
  | jq '.conversationId = "inv-hb-1"')"

for i in 1 2 3; do
  OUT_STOP="$(printf '%s' "$PAYLOAD_STOP" | "$QUOTANAP_BIN" hook \
    --event stop \
    --runtime-dir "$RT_GREEN" \
    --agy-bin "$MOCK_AGY" \
    --keep-cache-warm)"
  printf '%s\n' "$OUT_STOP" | jq -e '
    (.decision == "continue") and
    ((.reason // .systemMessage // "" | tostring) | contains("DurationSeconds=180"))
  ' >/dev/null || {
    echo "FAIL [3] Stop heartbeat #$i did not return continue with DurationSeconds=180. Output:" >&2
    echo "$OUT_STOP" >&2
    exit 1
  }
done

OUT_STOP_4="$(printf '%s' "$PAYLOAD_STOP" | "$QUOTANAP_BIN" hook \
  --event stop \
  --runtime-dir "$RT_GREEN" \
  --agy-bin "$MOCK_AGY" \
  --keep-cache-warm)"
printf '%s\n' "$OUT_STOP_4" | jq -e '. == {}' >/dev/null || {
  echo "FAIL [3] Stop heartbeat #4 did not return {}. Output:" >&2
  echo "$OUT_STOP_4" >&2
  exit 1
}
echo "PASS [3] Stop heartbeat cap at 3 (#1-#3 continue w/ DurationSeconds=180, #4 == {})"

# ---------------------------------------------------------------------------
# Invariant 4: Stop yields strictly {} in Red zone (MOCK_REMAINING=0.04)
# ---------------------------------------------------------------------------
MOCK_REMAINING=0.04 "$QUOTANAP_BIN" watch \
  -d "$REPO_RED" \
  --runtime-dir "$RT_RED" \
  --agy-bin "$MOCK_AGY" \
  --poll-secs 60 \
  --keep-cache-warm \
  --plain >"$TMP_ROOT/watcher-red.log" 2>&1 &
WATCHER_PIDS+=("$!")
wait_for_watcher "$REPO_RED" "$RT_RED"
RED_READY=0
for _ in $(seq 1 40); do
  if "$QUOTANAP_BIN" control -d "$REPO_RED" --runtime-dir "$RT_RED" status 2>/dev/null | jq -e '.zone == "RED"' >/dev/null 2>&1; then
    RED_READY=1
    break
  fi
  sleep 0.1
done
if [[ "$RED_READY" -ne 1 ]]; then
  echo "FAIL [4] Red watcher did not reach .zone == \"RED\" within 4s" >&2
  cat "$TMP_ROOT/watcher-red.log" >&2 || true
  exit 1
fi

PAYLOAD_PRETOOL_RED="$(sed "s|__REPO_DIR__|$REPO_RED|g" "$SCRIPT_DIR/payloads/pre_tool_run_cmd.json" \
  | jq '.conversationId = "inv-red-1"')"
printf '%s' "$PAYLOAD_PRETOOL_RED" | MOCK_REMAINING=0.04 "$QUOTANAP_BIN" hook \
  --event pre-tool-use \
  --runtime-dir "$RT_RED" \
  --agy-bin "$MOCK_AGY" \
  --keep-cache-warm >/dev/null

PAYLOAD_STOP_RED="$(sed "s|__REPO_DIR__|$REPO_RED|g" "$SCRIPT_DIR/payloads/stop_idle.json" \
  | jq '.conversationId = "inv-red-1"')"
OUT_STOP_RED="$(printf '%s' "$PAYLOAD_STOP_RED" | MOCK_REMAINING=0.04 "$QUOTANAP_BIN" hook \
  --event stop \
  --runtime-dir "$RT_RED" \
  --agy-bin "$MOCK_AGY" \
  --keep-cache-warm)"

printf '%s\n' "$OUT_STOP_RED" | jq -e '. == {}' >/dev/null || {
  echo "FAIL [4] Stop in Red zone did not return {}. Output:" >&2
  echo "$OUT_STOP_RED" >&2
  exit 1
}
echo "PASS [4] Stop yields strictly {} in Red zone (MOCK_REMAINING=0.04)"

echo "=== Track C: ALL 4 INVARIANTS PASSED ==="
