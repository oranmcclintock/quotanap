#!/usr/bin/env bash
# Track A: Paired ABBA (C -> T -> T -> C) live KV-cache warmth & quota burn benchmark.
# Usage: ./bench/track_a_cache_burn.sh [--pairs N] [--model M] [--skip-baseline] [--build-secs S]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
RESULTS_DIR="$SCRIPT_DIR/results"
OUT_JSONL="$RESULTS_DIR/track_a_runs.jsonl"
mkdir -p "$RESULTS_DIR"

PAIRS=4
MODEL="gemini-4-neon-low"
SKIP_BASELINE=0
BUILD_SECS="${BENCH_BUILD_SECS:-360}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --pairs) PAIRS="$2"; shift 2 ;;
    --model) MODEL="$2"; shift 2 ;;
    --skip-baseline) SKIP_BASELINE=1; shift ;;
    --build-secs) BUILD_SECS="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--pairs N] [--model M] [--skip-baseline] [--build-secs S]"
      exit 0
      ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done

if [[ -x "$REPO_ROOT/target/release/quotanap" ]]; then
  QUOTANAP_BIN="$REPO_ROOT/target/release/quotanap"
elif command -v quotanap >/dev/null 2>&1; then
  QUOTANAP_BIN="$(command -v quotanap)"
else
  echo "ERROR: quotanap binary not found in target/release/quotanap or PATH" >&2
  exit 1
fi

command -v agy >/dev/null 2>&1 || { echo "ERROR: agy CLI is required for Track A" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "ERROR: jq is required" >&2; exit 1; }

FIXTURE_DIR="$SCRIPT_DIR/fixture-repo"
"$SCRIPT_DIR/lib/gen_fixture.sh" "$FIXTURE_DIR" >/dev/null

TMP_ROOT="$(mktemp -d -t quotanap-track-a-XXXXXX)"
RT_DIR="$TMP_ROOT/runtime"
mkdir -p "$RT_DIR"

WATCHER_PID=""
stop_watcher() {
  set +e
  "$QUOTANAP_BIN" control -d "$FIXTURE_DIR" --runtime-dir "$RT_DIR" detach >/dev/null 2>&1 || true
  if [[ -n "$WATCHER_PID" ]] && kill -0 "$WATCHER_PID" 2>/dev/null; then
    kill "$WATCHER_PID" 2>/dev/null || true
    wait "$WATCHER_PID" 2>/dev/null || true
  fi
  WATCHER_PID=""
}
cleanup() {
  stop_watcher
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

snapshot_usage() {
  # 0-token /usage + quotanap quota --json + quotanap plan --json
  local raw
  raw="$(agy -p "/usage" --output-format json 2>/dev/null || echo '{}')"
  local rem reset_time
  rem="$(printf '%s' "$raw" | jq -r '
    (.command.data.groups // [])
    | map(select(.name == "Gemini Models")) | .[0].buckets // []
    | map(select(.window == "5h" or .id == "gemini-5h")) | .[0].remaining_fraction // -1
  ')"
  reset_time="$(printf '%s' "$raw" | jq -r '
    (.command.data.groups // [])
    | map(select(.name == "Gemini Models")) | .[0].buckets // []
    | map(select(.window == "5h" or .id == "gemini-5h")) | .[0].reset_time // ""
  ')"
  printf '%s\t%s\n' "$rem" "$reset_time"
}

if [[ "$SKIP_BASELINE" -eq 0 ]]; then
  echo "=== Track A: 60s Zero-Contamination Baseline Check ==="
  IFS=$'\t' read -r BASE_BEFORE BASE_RESET_BEFORE < <(snapshot_usage)
  sleep 60
  IFS=$'\t' read -r BASE_AFTER BASE_RESET_AFTER < <(snapshot_usage)
  if [[ "$BASE_BEFORE" != "$BASE_AFTER" || "$BASE_RESET_BEFORE" != "$BASE_RESET_AFTER" ]]; then
    echo "WARNING: Quota moved during 60s baseline ($BASE_BEFORE -> $BASE_AFTER; reset $BASE_RESET_BEFORE -> $BASE_RESET_AFTER)" >&2
  else
    echo "Baseline clean: remaining=$BASE_BEFORE reset_time=$BASE_RESET_BEFORE"
  fi
fi

# Build ABBA schedule: C -> T -> T -> C repeated for pairs
ARMS=()
for ((p = 0; p < PAIRS; p++)); do
  if (( p % 2 == 0 )); then
    ARMS+=("control" "treatment")
  else
    ARMS+=("treatment" "control")
  fi
done

echo "=== Track A: Running ${#ARMS[@]} ABBA trials (pairs=$PAIRS, model=$MODEL, build_secs=$BUILD_SECS) ==="

TRIAL_IDX=0
for ARM in "${ARMS[@]}"; do
  TRIAL_IDX=$((TRIAL_IDX + 1))
  LOG_FILE="$TMP_ROOT/watch_trial_${TRIAL_IDX}_${ARM}.log"
  stop_watcher

  WATCH_FLAGS=(-d "$FIXTURE_DIR" --runtime-dir "$RT_DIR" --model "$MODEL" --poll-secs 30 --plain)
  if [[ "$ARM" == "treatment" ]]; then
    WATCH_FLAGS+=(--keep-cache-warm)
  fi

  "$QUOTANAP_BIN" watch "${WATCH_FLAGS[@]}" >"$LOG_FILE" 2>&1 &
  WATCHER_PID="$!"
  for _ in $(seq 1 50); do
    if "$QUOTANAP_BIN" control -d "$FIXTURE_DIR" --runtime-dir "$RT_DIR" status >/dev/null 2>&1; then
      break
    fi
    sleep 0.1
  done

  IFS=$'\t' read -r REM_BEFORE RESET_BEFORE < <(snapshot_usage)
  QUOTA_JSON_BEFORE="$("$QUOTANAP_BIN" quota --model "$MODEL" --json 2>/dev/null || echo '{}')"
  PLAN_JSON_BEFORE="$("$QUOTANAP_BIN" plan --model "$MODEL" --json 2>/dev/null || echo '{}')"

  echo "[$(date -u +%H:%M:%S)] --- Trial ${TRIAL_IDX}/${#ARMS[@]} (${ARM}) ---"
  echo "[$(date -u +%H:%M:%S)]   [before] 5h_rem=${REM_BEFORE} reset=${RESET_BEFORE}"

  # Turn 1: Load ~130 KB fixture context
  echo "[$(date -u +%H:%M:%S)]   [Turn 1] Loading ~150 KB fixture context..."
  T1_START="$(python3 -c 'import time; print(time.perf_counter())')"
  TURN1_PROMPT="Read all Rust files in src/ and reply with ONLY the count of modules as a single integer."
  CONV_OUT="$(cd "$FIXTURE_DIR" && QUOTANAP_RUNTIME_DIR="$RT_DIR" agy -p "$TURN1_PROMPT" --model "$MODEL" --mode auto --dangerously-skip-permissions --print-timeout 180s --output-format json 2>/dev/null || echo '{}')"
  CONV_ID="$(printf '%s' "$CONV_OUT" | jq -r '.conversationId // .conversation_id // ""')"
  T1_ELAPSED="$(python3 -c "import time; print(round(time.perf_counter() - $T1_START, 1))")"
  echo "[$(date -u +%H:%M:%S)]   [Turn 1] Done in ${T1_ELAPSED}s (conv=${CONV_ID:-NONE})"

  # Turn 2: Run deterministic build script (360s default)
  echo "[$(date -u +%H:%M:%S)]   [Turn 2] Running ./bench_build.sh ${BUILD_SECS} (timeout $((BUILD_SECS + 120))s)..."
  T2_START="$(python3 -c 'import time; print(time.perf_counter())')"
  TURN2_PROMPT="Run ./bench_build.sh ${BUILD_SECS} and wait for it to finish. Reply with ONLY 'DONE'."
  if [[ -n "$CONV_ID" ]]; then
    (cd "$FIXTURE_DIR" && QUOTANAP_RUNTIME_DIR="$RT_DIR" agy -p "$TURN2_PROMPT" --model "$MODEL" --mode auto --dangerously-skip-permissions --print-timeout $((BUILD_SECS + 120))s --conversation "$CONV_ID" --output-format json >/dev/null 2>&1 || true)
  else
    (cd "$FIXTURE_DIR" && BENCH_BUILD_SECS="$BUILD_SECS" ./bench_build.sh >/dev/null 2>&1 || true)
  fi
  T2_ELAPSED="$(python3 -c "import time; print(round(time.perf_counter() - $T2_START, 1))")"
  echo "[$(date -u +%H:%M:%S)]   [Turn 2] Done in ${T2_ELAPSED}s"

  # Turn 3: Pinned <=40-token JSON output, timed wall latency
  echo "[$(date -u +%H:%M:%S)]   [Turn 3] Sending pinned JSON prompt..."
  TURN3_PROMPT='Output ONLY minified JSON (<=40 tokens): {"modules":16,"status":"ok"}'
  T3_START="$(python3 -c 'import time; print(time.perf_counter())')"
  if [[ -n "$CONV_ID" ]]; then
    (cd "$FIXTURE_DIR" && QUOTANAP_RUNTIME_DIR="$RT_DIR" agy -p "$TURN3_PROMPT" --model "$MODEL" --mode auto --dangerously-skip-permissions --print-timeout 180s --conversation "$CONV_ID" --output-format json >/dev/null 2>&1 || true)
  else
    (cd "$FIXTURE_DIR" && QUOTANAP_RUNTIME_DIR="$RT_DIR" agy -p "$TURN3_PROMPT" --model "$MODEL" --mode auto --dangerously-skip-permissions --print-timeout 180s --output-format json >/dev/null 2>&1 || true)
  fi
  T3_END="$(python3 -c 'import time; print(time.perf_counter())')"
  T3_LATENCY_S="$(python3 -c "print(round($T3_END - $T3_START, 4))")"
  echo "[$(date -u +%H:%M:%S)]   [Turn 3] Done in ${T3_LATENCY_S}s"

  IFS=$'\t' read -r REM_AFTER RESET_AFTER < <(snapshot_usage)
  QUOTA_JSON_AFTER="$("$QUOTANAP_BIN" quota --model "$MODEL" --json 2>/dev/null || echo '{}')"
  PLAN_JSON_AFTER="$("$QUOTANAP_BIN" plan --model "$MODEL" --json 2>/dev/null || echo '{}')"

  stop_watcher

  ROLLOVER=false
  if [[ -n "$RESET_BEFORE" && -n "$RESET_AFTER" && "$RESET_BEFORE" != "$RESET_AFTER" ]]; then
    ROLLOVER=true
  fi

  SAW_PRETOOL=false
  SAW_HEARTBEAT=false
  grep -q '\[PreToolUse\]' "$LOG_FILE" 2>/dev/null && SAW_PRETOOL=true || true
  grep -q '\[CacheHeartbeat\]' "$LOG_FILE" 2>/dev/null && SAW_HEARTBEAT=true || true

  BURN_DELTA="$(python3 - "$REM_BEFORE" "$REM_AFTER" <<'PY'
import sys
b, a = float(sys.argv[1]), float(sys.argv[2])
print(round(max(0.0, b - a), 6) if b >= 0 and a >= 0 else -1.0)
PY
)"

  valid_json_or_empty() {
    local raw="$1"
    if [[ -n "$raw" ]] && printf '%s' "$raw" | jq -e . >/dev/null 2>&1; then
      printf '%s' "$raw"
    else
      printf '{}'
    fi
  }
  QUOTA_JSON_BEFORE="$(valid_json_or_empty "${QUOTA_JSON_BEFORE:-}")"
  QUOTA_JSON_AFTER="$(valid_json_or_empty "${QUOTA_JSON_AFTER:-}")"
  PLAN_JSON_BEFORE="$(valid_json_or_empty "${PLAN_JSON_BEFORE:-}")"
  PLAN_JSON_AFTER="$(valid_json_or_empty "${PLAN_JSON_AFTER:-}")"

  jq -nc \
    --argjson trial "$TRIAL_IDX" \
    --arg arm "$ARM" \
    --arg model "$MODEL" \
    --argjson build_secs "$BUILD_SECS" \
    --argjson rem_before "$REM_BEFORE" \
    --argjson rem_after "$REM_AFTER" \
    --argjson burn_delta "$BURN_DELTA" \
    --arg reset_before "$RESET_BEFORE" \
    --arg reset_after "$RESET_AFTER" \
    --argjson rollover "$ROLLOVER" \
    --argjson turn3_latency_s "$T3_LATENCY_S" \
    --argjson saw_pretool "$SAW_PRETOOL" \
    --argjson saw_heartbeat "$SAW_HEARTBEAT" \
    --argjson quota_before "$QUOTA_JSON_BEFORE" \
    --argjson quota_after "$QUOTA_JSON_AFTER" \
    --argjson plan_before "$PLAN_JSON_BEFORE" \
    --argjson plan_after "$PLAN_JSON_AFTER" \
    '{
      trial: $trial,
      arm: $arm,
      model: $model,
      build_secs: $build_secs,
      rem_before: $rem_before,
      rem_after: $rem_after,
      burn_delta: $burn_delta,
      reset_before: $reset_before,
      reset_after: $reset_after,
      rollover: $rollover,
      turn3_latency_s: $turn3_latency_s,
      saw_pretool: $saw_pretool,
      saw_heartbeat: $saw_heartbeat,
      quota_before: $quota_before,
      quota_after: $quota_after,
      plan_before: $plan_before,
      plan_after: $plan_after
    }' >> "$OUT_JSONL"

  echo "Trial $TRIAL_IDX ($ARM): burn_delta=$BURN_DELTA, turn3_latency=${T3_LATENCY_S}s, rollover=$ROLLOVER, pretool=$SAW_PRETOOL, heartbeat=$SAW_HEARTBEAT"
done

echo "Wrote Track A results to $OUT_JSONL"
