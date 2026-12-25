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

WATCHER_READY=0
for _ in $(seq 1 50); do
  if "$QUOTANAP_BIN" control -d "$REPO_DIR" --runtime-dir "$WATCHED_RT_DIR" status >/dev/null 2>&1; then
    WATCHER_READY=1
    break
  fi
  sleep 0.1
done
if [[ "$WATCHER_READY" -ne 1 ]]; then
  echo "ERROR: Track B watcher did not become ready within 5s" >&2
  cat "$TMP_ROOT/watcher.log" >&2 || true
  exit 1
fi

QUOTANAP_VERSION="$("$QUOTANAP_BIN" --version 2>/dev/null | head -n1 || echo "unknown")"
OS_INFO="$(uname -srm)"
PYTHON_VERSION="$(python3 --version 2>&1 | head -n1 || echo "unknown")"

echo "=== Track B: Hook Latency Benchmark ==="

if command -v hyperfine >/dev/null 2>&1; then
  CMD_1="$QUOTANAP_BIN hook --event pre-invocation --runtime-dir '$EMPTY_RT_DIR' --agy-bin '$MOCK_AGY' < '$TMP_ROOT/pre_invocation.json' >/dev/null"
  CMD_2="$QUOTANAP_BIN hook --event pre-invocation --runtime-dir '$WATCHED_RT_DIR' --agy-bin '$MOCK_AGY' --keep-cache-warm < '$TMP_ROOT/pre_invocation.json' >/dev/null"
  CMD_3="$QUOTANAP_BIN hook --event pre-tool-use --runtime-dir '$WATCHED_RT_DIR' --agy-bin '$MOCK_AGY' --keep-cache-warm < '$TMP_ROOT/pre_tool_run_cmd.json' >/dev/null"
  CMD_4="$QUOTANAP_BIN hook --event stop --runtime-dir '$WATCHED_RT_DIR' --agy-bin '$MOCK_AGY' --keep-cache-warm < '$TMP_ROOT/stop_idle.json' >/dev/null"
  CMD_5="python3 -c 'import sys,json; json.load(sys.stdin); print(\"{}\")' < '$TMP_ROOT/pre_invocation.json' >/dev/null"

  MOCK_REMAINING=0.80 hyperfine \
    --warmup 20 \
    --runs 200 \
    --export-json "$OUT_JSON" \
    --command-name "1_unwatched_pre_invocation" "$CMD_1" \
    --command-name "2_watched_green_pre_invocation" "$CMD_2" \
    --command-name "3_pre_tool_use_run_command" "$CMD_3" \
    --command-name "4_stop_guardrail_check" "$CMD_4" \
    --command-name "5_python_json_baseline" "$CMD_5"

  python3 - "$OUT_JSON" "$OS_INFO" "$PYTHON_VERSION" "$QUOTANAP_VERSION" <<'PY'
import json
import sys

out_path, os_info, py_ver, qn_ver = sys.argv[1:5]
with open(out_path, "r", encoding="utf-8") as f:
    data = json.load(f)
data["metadata"] = {
    "runner": "hyperfine",
    "os": os_info,
    "python_version": py_ver,
    "quotanap_version": qn_ver,
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2)
PY
else
  echo "hyperfine not found; using Python 200-run timing fallback (shell=False)..."
  MOCK_REMAINING=0.80 python3 - \
    "$OUT_JSON" \
    "$QUOTANAP_BIN" \
    "$MOCK_AGY" \
    "$EMPTY_RT_DIR" \
    "$WATCHED_RT_DIR" \
    "$TMP_ROOT/pre_invocation.json" \
    "$TMP_ROOT/pre_tool_run_cmd.json" \
    "$TMP_ROOT/stop_idle.json" \
    "$OS_INFO" \
    "$PYTHON_VERSION" \
    "$QUOTANAP_VERSION" <<'PY'
import json
import subprocess
import sys
import time

(
    out_path,
    quotanap_bin,
    mock_agy,
    empty_rt,
    watched_rt,
    pre_inv_json,
    pre_tool_json,
    stop_json,
    os_info,
    py_ver,
    qn_ver,
) = sys.argv[1:12]

cases = [
    (
        "1_unwatched_pre_invocation",
        [quotanap_bin, "hook", "--event", "pre-invocation", "--runtime-dir", empty_rt, "--agy-bin", mock_agy],
        pre_inv_json,
    ),
    (
        "2_watched_green_pre_invocation",
        [quotanap_bin, "hook", "--event", "pre-invocation", "--runtime-dir", watched_rt, "--agy-bin", mock_agy, "--keep-cache-warm"],
        pre_inv_json,
    ),
    (
        "3_pre_tool_use_run_command",
        [quotanap_bin, "hook", "--event", "pre-tool-use", "--runtime-dir", watched_rt, "--agy-bin", mock_agy, "--keep-cache-warm"],
        pre_tool_json,
    ),
    (
        "4_stop_guardrail_check",
        [quotanap_bin, "hook", "--event", "stop", "--runtime-dir", watched_rt, "--agy-bin", mock_agy, "--keep-cache-warm"],
        stop_json,
    ),
    (
        "5_python_json_baseline",
        ["python3", "-c", 'import sys,json; json.load(sys.stdin); print("{}")'],
        pre_inv_json,
    ),
]

results = []
for name, argv, stdin_path in cases:
    with open(stdin_path, "rb") as f:
        for _ in range(20):
            f.seek(0)
            subprocess.run(argv, stdin=f, stdout=subprocess.DEVNULL, shell=False, check=True)
        times = []
        for _ in range(200):
            f.seek(0)
            t0 = time.perf_counter()
            subprocess.run(argv, stdin=f, stdout=subprocess.DEVNULL, shell=False, check=True)
            times.append(time.perf_counter() - t0)
    results.append({
        "command": name,
        "times": times,
    })

payload = {
    "metadata": {
        "runner": "python_fallback",
        "os": os_info,
        "python_version": py_ver,
        "quotanap_version": qn_ver,
    },
    "results": results,
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(payload, f, indent=2)
PY
fi

echo "Wrote Track B results to $OUT_JSON"
