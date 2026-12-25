#!/usr/bin/env bash
# Track B: Hook latency benchmark (200 runs, 20 warmup) against mock_agy.sh (Green 0.80).
# Exports hyperfine-compatible JSON to bench/results/track_b_latency.json.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
MOCK_AGY="$SCRIPT_DIR/lib/mock_agy.sh"
RESULTS_DIR="$SCRIPT_DIR/results"
OUT_JSON="$RESULTS_DIR/track_b_latency.json"
mkdir -p "$RESULTS_DIR"

if [[ -x "$REPO_ROOT/target/release/quotanap" ]]; then
  QUOTANAP_BIN="$REPO_ROOT/target/release/quotanap"
elif command -v quotanap >/dev/null 2>&1; then
  QUOTANAP_BIN="$(command -v quotanap)"
else
  echo "ERROR: quotanap binary not found in target/release/quotanap or PATH" >&2
  exit 1
fi

TMP_ROOT="$(mktemp -d -t quotanap-track-b-XXXXXX)"
EMPTY_RT_DIR="$TMP_ROOT/rt-empty"
WATCHED_RT_DIR="$TMP_ROOT/rt-watched"
REPO_DIR="$TMP_ROOT/repo"
mkdir -p "$EMPTY_RT_DIR" "$WATCHED_RT_DIR" "$REPO_DIR"

WATCHER_PID=""
cleanup() {
  set +e
  "$QUOTANAP_BIN" control -d "$REPO_DIR" --runtime-dir "$WATCHED_RT_DIR" detach >/dev/null 2>&1 || true
  if [[ -n "$WATCHER_PID" ]] && kill -0 "$WATCHER_PID" 2>/dev/null; then
    kill "$WATCHER_PID" 2>/dev/null || true
    wait "$WATCHER_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

sed "s|__REPO_DIR__|$REPO_DIR|g" "$SCRIPT_DIR/payloads/pre_invocation.json" > "$TMP_ROOT/pre_invocation.json"
sed "s|__REPO_DIR__|$REPO_DIR|g" "$SCRIPT_DIR/payloads/pre_tool_run_cmd.json" > "$TMP_ROOT/pre_tool_run_cmd.json"
sed "s|__REPO_DIR__|$REPO_DIR|g" "$SCRIPT_DIR/payloads/stop_idle.json" > "$TMP_ROOT/stop_idle.json"

# Start Green watcher
MOCK_REMAINING=0.80 "$QUOTANAP_BIN" watch \
  -d "$REPO_DIR" \
  --runtime-dir "$WATCHED_RT_DIR" \
  --agy-bin "$MOCK_AGY" \
  --poll-secs 60 \
  --keep-cache-warm \
  --plain >"$TMP_ROOT/watcher.log" 2>&1 &
WATCHER_PID="$!"

for _ in $(seq 1 50); do
  if "$QUOTANAP_BIN" control -d "$REPO_DIR" --runtime-dir "$WATCHED_RT_DIR" status >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done

CMD_1="$QUOTANAP_BIN hook --event pre-invocation --runtime-dir '$EMPTY_RT_DIR' --agy-bin '$MOCK_AGY' < '$TMP_ROOT/pre_invocation.json' >/dev/null"
CMD_2="$QUOTANAP_BIN hook --event pre-invocation --runtime-dir '$WATCHED_RT_DIR' --agy-bin '$MOCK_AGY' --keep-cache-warm < '$TMP_ROOT/pre_invocation.json' >/dev/null"
CMD_3="$QUOTANAP_BIN hook --event pre-tool-use --runtime-dir '$WATCHED_RT_DIR' --agy-bin '$MOCK_AGY' --keep-cache-warm < '$TMP_ROOT/pre_tool_run_cmd.json' >/dev/null"
CMD_4="$QUOTANAP_BIN hook --event stop --runtime-dir '$WATCHED_RT_DIR' --agy-bin '$MOCK_AGY' --keep-cache-warm < '$TMP_ROOT/stop_idle.json' >/dev/null"
CMD_5="python3 -c 'import sys,json; json.load(sys.stdin); print(\"{}\")' < '$TMP_ROOT/pre_invocation.json' >/dev/null"

echo "=== Track B: Hook Latency Benchmark ==="

if command -v hyperfine >/dev/null 2>&1; then
  MOCK_REMAINING=0.80 hyperfine \
    --warmup 20 \
    --runs 200 \
    --export-json "$OUT_JSON" \
    --command-name "1_unwatched_pre_invocation" "$CMD_1" \
    --command-name "2_watched_green_pre_invocation" "$CMD_2" \
    --command-name "3_pre_tool_use_run_command" "$CMD_3" \
    --command-name "4_stop_guardrail_check" "$CMD_4" \
    --command-name "5_python_json_baseline" "$CMD_5"
else
  echo "hyperfine not found; using Python 200-run timing fallback..."
  MOCK_REMAINING=0.80 python3 - "$OUT_JSON" \
    "1_unwatched_pre_invocation" "$CMD_1" \
    "2_watched_green_pre_invocation" "$CMD_2" \
    "3_pre_tool_use_run_command" "$CMD_3" \
    "4_stop_guardrail_check" "$CMD_4" \
    "5_python_json_baseline" "$CMD_5" <<'PY'
import json
import subprocess
import sys
import time

out_path = sys.argv[1]
pairs = sys.argv[2:]
results = []

for i in range(0, len(pairs), 2):
    name, cmd = pairs[i], pairs[i + 1]
    for _ in range(20):
        subprocess.run(cmd, shell=True, check=True)
    times = []
    for _ in range(200):
        t0 = time.perf_counter()
        subprocess.run(cmd, shell=True, check=True)
        times.append(time.perf_counter() - t0)
    results.append({
        "command": name,
        "times": times,
    })

with open(out_path, "w", encoding="utf-8") as f:
    json.dump({"results": results}, f, indent=2)
PY
fi

echo "Wrote Track B results to $OUT_JSON"
