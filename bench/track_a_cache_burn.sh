#!/usr/bin/env bash
# Track A: Paired ABBA (C -> T -> T -> C) live KV-cache warmth & quota burn benchmark.
# Usage: ./bench/track_a_cache_burn.sh [--out-dir DIR] [--pairs N] [--model M] [--build-secs S] [--skip-baseline]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

PAIRS=4
MODEL="gemini-4-neon-low"
SKIP_BASELINE=0
BUILD_SECS="${BENCH_BUILD_SECS:-360}"
OUT_DIR=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    --pairs) PAIRS="$2"; shift 2 ;;
    --model) MODEL="$2"; shift 2 ;;
    --skip-baseline) SKIP_BASELINE=1; shift ;;
    --build-secs) BUILD_SECS="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--out-dir DIR] [--pairs N] [--model M] [--build-secs S] [--skip-baseline]"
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

STARTED_AT_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
RUN_TS="$(date -u +%Y%m%dT%H%M%SZ)"
GIT_SHA="$(git -C "$REPO_ROOT" rev-parse HEAD 2>/dev/null || echo "unknown")"
GIT_SHORT_SHA="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null || echo "nogit")"
RUN_ID="${RUN_TS}_${GIT_SHORT_SHA}"

if [[ -z "$OUT_DIR" ]]; then
  OUT_DIR="$SCRIPT_DIR/published/$RUN_ID"
fi
mkdir -p "$OUT_DIR/watcher_logs"
OUT_JSONL="$OUT_DIR/track_a_runs.jsonl"

FIXTURE_DIR="$SCRIPT_DIR/fixture-repo"
"$SCRIPT_DIR/lib/gen_fixture.sh" "$FIXTURE_DIR" >/dev/null

FIXTURE_SHA256="$(jq -r '.fixture_sha256' "$FIXTURE_DIR/fixture_meta.json")"
FIXTURE_BYTES="$(jq -r '.fixture_bytes' "$FIXTURE_DIR/fixture_meta.json")"

QUOTANAP_VERSION="$("$QUOTANAP_BIN" --version 2>/dev/null | head -n1 || echo "unknown")"
AGY_VERSION="$(agy --version 2>/dev/null | head -n1 || echo "unknown")"
OS_INFO="$(uname -srm)"

# Deterministic Turn 1 prompt: embed sorted src/mod_*.rs directly so Turn 1 input
# tokens are identical across every trial (zero LLM tool-call variance).
TURN1_INSTRUCTION="Below is the complete concatenated source of all 16 Rust modules in this repository. Do NOT call any tools. Count the number of modules and reply with ONLY that integer."
TURN2_PROMPT="Run ./bench_build.sh ${BUILD_SECS} and wait for it to finish. Reply with ONLY 'DONE'."
TURN3_PROMPT='Output ONLY minified JSON (<=40 tokens): {"modules":16,"status":"ok"}'

TMP_ROOT="$(mktemp -d -t quotanap-track-a-XXXXXX)"
RT_DIR="$TMP_ROOT/runtime"
mkdir -p "$RT_DIR"

TURN1_PROMPT_FILE="$TMP_ROOT/turn1_prompt.txt"
python3 - "$FIXTURE_DIR/src" "$TURN1_INSTRUCTION" "$TURN1_PROMPT_FILE" <<'PY'
import pathlib
import sys

src_dir = pathlib.Path(sys.argv[1])
instruction = sys.argv[2]
out_file = pathlib.Path(sys.argv[3])

parts = [instruction, ""]
for p in sorted(src_dir.glob("mod_*.rs")):
    parts.append(f"=== FILE: src/{p.name} ===")
    parts.append(p.read_text(encoding="utf-8"))
out_file.write_text("\n".join(parts), encoding="utf-8")
PY

# Emit manifest.json in $OUT_DIR
jq -n \
  --arg run_id "$RUN_ID" \
  --arg started_at_utc "$STARTED_AT_UTC" \
  --arg quotanap_version "$QUOTANAP_VERSION" \
  --arg git_sha "$GIT_SHA" \
  --arg agy_version "$AGY_VERSION" \
  --arg os "$OS_INFO" \
  --arg model "$MODEL" \
  --argjson build_secs "$BUILD_SECS" \
  --argjson pairs "$PAIRS" \
  --arg fixture_sha256 "$FIXTURE_SHA256" \
  --argjson fixture_bytes "$FIXTURE_BYTES" \
  --arg turn1_instruction "$TURN1_INSTRUCTION" \
  --arg turn2_prompt "$TURN2_PROMPT" \
  --arg turn3_prompt "$TURN3_PROMPT" \
  '{
    run_id: $run_id,
    started_at_utc: $started_at_utc,
    quotanap_version: $quotanap_version,
    git_sha: $git_sha,
    agy_version: $agy_version,
    os: $os,
    model: $model,
    build_secs: $build_secs,
    pairs: $pairs,
    fixture_sha256: $fixture_sha256,
    fixture_bytes: $fixture_bytes,
    prompts: {
      turn1_instruction: $turn1_instruction,
      turn1_mode: "inline_concatenated_src_mod_rs",
      turn2: $turn2_prompt,
      turn3: $turn3_prompt
    }
  }' > "$OUT_DIR/manifest.json"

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
  local raw group_name
  case "${MODEL,,}" in
    claude*|gpt*|o1*|o3*) group_name="Claude and GPT models" ;;
    *) group_name="Gemini Models" ;;
  esac
  raw="$(agy -p "/usage" --output-format json 2>/dev/null || echo '{}')"
  local rem reset_time
  rem="$(printf '%s' "$raw" | jq -r --arg grp "$group_name" '
    (.command.data.groups // [])
    | map(select(.name == $grp)) | .[0].buckets // []
    | map(select(.window == "5h")) | .[0].remaining_fraction // -1
  ' 2>/dev/null || echo "-1")"
  reset_time="$(printf '%s' "$raw" | jq -r --arg grp "$group_name" '
    (.command.data.groups // [])
    | map(select(.name == $grp)) | .[0].buckets // []
    | map(select(.window == "5h")) | .[0].reset_time // ""
  ' 2>/dev/null || echo "")"
  printf '%s\t%s\n' "$rem" "$reset_time"
}

extract_turn_metrics() {
  local raw_file="$1"
  python3 - "$raw_file" <<'PY'
import json
import pathlib
import sys

raw = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace").strip()
obj = {}
if raw:
    try:
        obj = json.loads(raw)
    except Exception:
        # Fallback: scan last JSON line if stdout had stray prefix
        for line in reversed(raw.splitlines()):
            line = line.strip()
            if line.startswith("{") and line.endswith("}"):
                try:
                    obj = json.loads(line)
                    break
                except Exception:
                    pass

usage = obj.get("usage") or {}
out = {
    "conv_id": obj.get("conversationId") or obj.get("conversation_id") or "",
    "status": obj.get("status") or "",
    "num_turns": obj.get("num_turns"),
    "usage": {
        "input_tokens": usage.get("input_tokens"),
        "cache_read_tokens": usage.get("cache_read_tokens"),
        "output_tokens": usage.get("output_tokens"),
        "thinking_tokens": usage.get("thinking_tokens"),
        "total_tokens": usage.get("total_tokens"),
    },
}
print(json.dumps(out))
PY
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

echo "=== Track A: Running ${#ARMS[@]} ABBA trials (pairs=$PAIRS, model=$MODEL, build_secs=$BUILD_SECS, out_dir=$OUT_DIR) ==="

TRIAL_IDX=0
for ARM in "${ARMS[@]}"; do
  TRIAL_IDX=$((TRIAL_IDX + 1))
  LOG_FILE="$OUT_DIR/watcher_logs/trial_${TRIAL_IDX}_${ARM}.log"
  stop_watcher

  WATCH_FLAGS=(-d "$FIXTURE_DIR" --runtime-dir "$RT_DIR" --model "$MODEL" --poll-secs 30 --plain)
  if [[ "$ARM" == "treatment" ]]; then
    WATCH_FLAGS+=(--keep-cache-warm)
  fi

  "$QUOTANAP_BIN" watch "${WATCH_FLAGS[@]}" >"$LOG_FILE" 2>&1 &
  WATCHER_PID="$!"
  WATCHER_READY=0
  for _ in $(seq 1 50); do
    if "$QUOTANAP_BIN" control -d "$FIXTURE_DIR" --runtime-dir "$RT_DIR" status >/dev/null 2>&1; then
      WATCHER_READY=1
      break
    fi
    sleep 0.1
  done
  if [[ "$WATCHER_READY" -ne 1 ]]; then
    echo "ERROR: Watcher did not become ready for trial $TRIAL_IDX ($ARM)" >&2
    exit 1
  fi

  IFS=$'\t' read -r REM_BEFORE RESET_BEFORE < <(snapshot_usage)
  QUOTA_JSON_BEFORE="$("$QUOTANAP_BIN" quota --model "$MODEL" --json 2>/dev/null || echo '{}')"
  PLAN_JSON_BEFORE="$("$QUOTANAP_BIN" plan --model "$MODEL" --json 2>/dev/null || echo '{}')"

  echo "[$(date -u +%H:%M:%S)] --- Trial ${TRIAL_IDX}/${#ARMS[@]} (${ARM}) ---"
  echo "[$(date -u +%H:%M:%S)]   [before] 5h_rem=${REM_BEFORE} reset=${RESET_BEFORE}"

  T1_OUT_FILE="$TMP_ROOT/t1_${TRIAL_IDX}.json"
  T2_OUT_FILE="$TMP_ROOT/t2_${TRIAL_IDX}.json"
  T3_OUT_FILE="$TMP_ROOT/t3_${TRIAL_IDX}.json"
  : > "$T1_OUT_FILE"
  : > "$T2_OUT_FILE"
  : > "$T3_OUT_FILE"

  # Turn 1: Deterministic inline fixture prompt with per-trial nonce (prevents cross-run prefix cache bleed)
  TRIAL_NONCE="$(python3 -c 'import uuid; print(uuid.uuid4())')"
  TRIAL_TURN1_FILE="$TMP_ROOT/turn1_trial_${TRIAL_IDX}.txt"
  printf '// benchmark-nonce: %s (%s trial %d)\n' "$TRIAL_NONCE" "$RUN_ID" "$TRIAL_IDX" > "$TRIAL_TURN1_FILE"
  cat "$TURN1_PROMPT_FILE" >> "$TRIAL_TURN1_FILE"
  echo "[$(date -u +%H:%M:%S)]   [Turn 1] Sending deterministic inline fixture (${FIXTURE_BYTES} B, nonce=${TRIAL_NONCE:0:8})..."
  T1_START="$(python3 -c 'import time; print(time.perf_counter())')"
  T1_EXIT=0
  (
    cd "$FIXTURE_DIR" && \
    QUOTANAP_RUNTIME_DIR="$RT_DIR" \
    agy -p "$(cat "$TRIAL_TURN1_FILE")" \
      --model "$MODEL" \
      --mode auto \
      --dangerously-skip-permissions \
      --print-timeout 180s \
      --output-format json >"$T1_OUT_FILE" 2>/dev/null
  ) || T1_EXIT=$?
  T1_ELAPSED="$(python3 -c "import time; print(round(time.perf_counter() - $T1_START, 4))")"
  T1_METRICS="$(extract_turn_metrics "$T1_OUT_FILE")"
  CONV_ID="$(printf '%s' "$T1_METRICS" | jq -r '.conv_id')"
  echo "[$(date -u +%H:%M:%S)]   [Turn 1] Done in ${T1_ELAPSED}s (exit=${T1_EXIT}, conv=${CONV_ID:-NONE})"

  # Snapshot /usage after Turn 1 to isolate Turn 2 + Turn 3 quota burn
  IFS=$'\t' read -r REM_AFTER_T1 RESET_AFTER_T1 < <(snapshot_usage)
  echo "[$(date -u +%H:%M:%S)]   [after_t1] 5h_rem=${REM_AFTER_T1} reset=${RESET_AFTER_T1}"

  # Turn 2: Run deterministic build script inside the same conversation (never fall back to local ./bench_build.sh)
  T2_EXIT=1
  T2_ELAPSED="0.0"
  T3_EXIT=1
  T3_ELAPSED="0.0"

  if [[ -n "$CONV_ID" && "$T1_EXIT" -eq 0 ]]; then
    echo "[$(date -u +%H:%M:%S)]   [Turn 2] Running ./bench_build.sh ${BUILD_SECS} (timeout $((BUILD_SECS + 120))s)..."
    T2_START="$(python3 -c 'import time; print(time.perf_counter())')"
    T2_EXIT=0
    (
      cd "$FIXTURE_DIR" && \
      QUOTANAP_RUNTIME_DIR="$RT_DIR" \
      agy -p "$TURN2_PROMPT" \
        --model "$MODEL" \
        --mode auto \
        --dangerously-skip-permissions \
        --print-timeout $((BUILD_SECS + 120))s \
        --conversation "$CONV_ID" \
        --output-format json >"$T2_OUT_FILE" 2>/dev/null
    ) || T2_EXIT=$?
    T2_ELAPSED="$(python3 -c "import time; print(round(time.perf_counter() - $T2_START, 4))")"
    echo "[$(date -u +%H:%M:%S)]   [Turn 2] Done in ${T2_ELAPSED}s (exit=${T2_EXIT})"

    # Turn 3: Pinned <=40-token JSON output, timed wall latency
    echo "[$(date -u +%H:%M:%S)]   [Turn 3] Sending pinned JSON prompt..."
    T3_START="$(python3 -c 'import time; print(time.perf_counter())')"
    T3_EXIT=0
    (
      cd "$FIXTURE_DIR" && \
      QUOTANAP_RUNTIME_DIR="$RT_DIR" \
      agy -p "$TURN3_PROMPT" \
        --model "$MODEL" \
        --mode auto \
        --dangerously-skip-permissions \
        --print-timeout 180s \
        --conversation "$CONV_ID" \
        --output-format json >"$T3_OUT_FILE" 2>/dev/null
    ) || T3_EXIT=$?
    T3_ELAPSED="$(python3 -c "import time; print(round(time.perf_counter() - $T3_START, 4))")"
    echo "[$(date -u +%H:%M:%S)]   [Turn 3] Done in ${T3_ELAPSED}s (exit=${T3_EXIT})"
  else
    echo "[$(date -u +%H:%M:%S)]   [Turn 2/3] Skipped because Turn 1 failed (exit=${T1_EXIT}, conv=${CONV_ID:-NONE})"
  fi

  T2_METRICS="$(extract_turn_metrics "$T2_OUT_FILE")"
  T3_METRICS="$(extract_turn_metrics "$T3_OUT_FILE")"

  # 5s settle delay before final /usage snapshot
  sleep 5
  IFS=$'\t' read -r REM_AFTER RESET_AFTER < <(snapshot_usage)
  QUOTA_JSON_AFTER="$("$QUOTANAP_BIN" quota --model "$MODEL" --json 2>/dev/null || echo '{}')"
  PLAN_JSON_AFTER="$("$QUOTANAP_BIN" plan --model "$MODEL" --json 2>/dev/null || echo '{}')"

  stop_watcher

  ROLLOVER=false
  if [[ -n "$RESET_BEFORE" && -n "$RESET_AFTER" && "$RESET_BEFORE" != "$RESET_AFTER" ]]; then
    ROLLOVER=true
  elif [[ -n "$RESET_BEFORE" && -n "$RESET_AFTER_T1" && "$RESET_BEFORE" != "$RESET_AFTER_T1" ]]; then
    ROLLOVER=true
  fi

  PRETOOL_COUNT="$(grep -c '\[PreToolUse\]' "$LOG_FILE" 2>/dev/null || true)"
  HEARTBEAT_COUNT="$(grep -c '\[CacheHeartbeat\]' "$LOG_FILE" 2>/dev/null || true)"
  PRETOOL_COUNT="${PRETOOL_COUNT:-0}"
  HEARTBEAT_COUNT="${HEARTBEAT_COUNT:-0}"
  SAW_PRETOOL=false
  SAW_HEARTBEAT=false
  [[ "$PRETOOL_COUNT" -gt 0 ]] && SAW_PRETOOL=true
  [[ "$HEARTBEAT_COUNT" -gt 0 ]] && SAW_HEARTBEAT=true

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

  # Compute burn deltas, cache hit ratio, validity, and append JSONL row
  ROW_JSON="$(python3 - \
    "$TRIAL_IDX" "$ARM" "$MODEL" "$BUILD_SECS" \
    "$CONV_ID" "$T1_EXIT" "$T2_EXIT" "$T3_EXIT" \
    "$T1_ELAPSED" "$T2_ELAPSED" "$T3_ELAPSED" \
    "$REM_BEFORE" "$REM_AFTER_T1" "$REM_AFTER" \
    "$RESET_BEFORE" "$RESET_AFTER_T1" "$RESET_AFTER" "$ROLLOVER" \
    "$PRETOOL_COUNT" "$HEARTBEAT_COUNT" "$SAW_PRETOOL" "$SAW_HEARTBEAT" \
    "$T1_METRICS" "$T2_METRICS" "$T3_METRICS" \
    "$QUOTA_JSON_BEFORE" "$QUOTA_JSON_AFTER" "$PLAN_JSON_BEFORE" "$PLAN_JSON_AFTER" <<'PY'
import json
import sys

(
    trial, arm, model, build_secs,
    conv_id, t1_exit, t2_exit, t3_exit,
    t1_elapsed, t2_elapsed, t3_elapsed,
    rem_before, rem_after_t1, rem_after,
    reset_before, reset_after_t1, reset_after, rollover_s,
    pretool_count, heartbeat_count, saw_pretool_s, saw_heartbeat_s,
    t1_m_s, t2_m_s, t3_m_s,
    q_before_s, q_after_s, p_before_s, p_after_s,
) = sys.argv[1:30]

trial = int(trial)
build_secs = int(build_secs)
t1_exit, t2_exit, t3_exit = int(t1_exit), int(t2_exit), int(t3_exit)
t1_elapsed, t2_elapsed, t3_elapsed = float(t1_elapsed), float(t2_elapsed), float(t3_elapsed)
rem_before, rem_after_t1, rem_after = float(rem_before), float(rem_after_t1), float(rem_after)
rollover = rollover_s == "true"
pretool_count, heartbeat_count = int(pretool_count), int(heartbeat_count)
saw_pretool, saw_heartbeat = saw_pretool_s == "true", saw_heartbeat_s == "true"

t1_m = json.loads(t1_m_s)
t2_m = json.loads(t2_m_s)
t3_m = json.loads(t3_m_s)

burn_delta = round(max(0.0, rem_before - rem_after), 6) if rem_before >= 0 and rem_after >= 0 else -1.0
burn_delta_post_t1 = round(max(0.0, rem_after_t1 - rem_after), 6) if rem_after_t1 >= 0 and rem_after >= 0 else -1.0

t3_in = (t3_m.get("usage") or {}).get("input_tokens")
t3_cr = (t3_m.get("usage") or {}).get("cache_read_tokens")
if isinstance(t3_in, (int, float)) and t3_in > 0 and isinstance(t3_cr, (int, float)):
    turn3_cache_hit_ratio = round(float(t3_cr) / float(t3_in), 6)
else:
    turn3_cache_hit_ratio = None

reasons = []
if not conv_id:
    reasons.append("missing_conv_id")
if t1_exit != 0:
    reasons.append(f"t1_exit_{t1_exit}")
if t2_exit != 0:
    reasons.append(f"t2_exit_{t2_exit}")
if t3_exit != 0:
    reasons.append(f"t3_exit_{t3_exit}")
if rollover:
    reasons.append("quota_rollover")
if t2_elapsed < build_secs:
    reasons.append(f"t2_elapsed_{t2_elapsed}_lt_{build_secs}")

valid = len(reasons) == 0
invalid_reason = ";".join(reasons) if reasons else None

row = {
    "trial": trial,
    "arm": arm,
    "model": model,
    "build_secs": build_secs,
    "conv_id": conv_id,
    "valid": valid,
    "invalid_reason": invalid_reason,
    "t1_exit": t1_exit,
    "t2_exit": t2_exit,
    "t3_exit": t3_exit,
    "t1_elapsed_s": t1_elapsed,
    "t2_elapsed_s": t2_elapsed,
    "t3_elapsed_s": t3_elapsed,
    "turn3_latency_s": t3_elapsed,
    "rem_before": rem_before,
    "rem_after_t1": rem_after_t1,
    "rem_after": rem_after,
    "burn_delta": burn_delta,
    "burn_delta_post_t1": burn_delta_post_t1,
    "reset_before": reset_before,
    "reset_after_t1": reset_after_t1,
    "reset_after": reset_after,
    "rollover": rollover,
    "pretool_count": pretool_count,
    "heartbeat_count": heartbeat_count,
    "saw_pretool": saw_pretool,
    "saw_heartbeat": saw_heartbeat,
    "turn3_cache_hit_ratio": turn3_cache_hit_ratio,
    "turn1": t1_m,
    "turn2": t2_m,
    "turn3": t3_m,
    "quota_before": json.loads(q_before_s),
    "quota_after": json.loads(q_after_s),
    "plan_before": json.loads(p_before_s),
    "plan_after": json.loads(p_after_s),
}
print(json.dumps(row, separators=(",", ":")))
PY
)"

  printf '%s\n' "$ROW_JSON" >> "$OUT_JSONL"
  echo "Trial $TRIAL_IDX ($ARM): valid=$(printf '%s' "$ROW_JSON" | jq -r '.valid'), cache_hit=$(printf '%s' "$ROW_JSON" | jq -r '.turn3_cache_hit_ratio'), burn_post_t1=$(printf '%s' "$ROW_JSON" | jq -r '.burn_delta_post_t1'), burn_total=$(printf '%s' "$ROW_JSON" | jq -r '.burn_delta'), t3=${T3_ELAPSED}s, pretool=${PRETOOL_COUNT}, heartbeat=${HEARTBEAT_COUNT}"
done

echo "Wrote Track A results to $OUT_JSONL"
