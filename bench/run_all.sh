#!/usr/bin/env bash
# Top-level quotanap benchmark runner.
# Usage: ./bench/run_all.sh [--tracks a,b,c] [--pairs 4] [--model gemini-4-neon-low] [--skip-baseline]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

TRACKS="a,b,c"
PAIRS=4
MODEL="gemini-4-neon-low"
EXTRA_A_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --tracks) TRACKS="$2"; shift 2 ;;
    --pairs) PAIRS="$2"; shift 2 ;;
    --model) MODEL="$2"; shift 2 ;;
    --skip-baseline) EXTRA_A_ARGS+=(--skip-baseline); shift ;;
    -h|--help)
      echo "Usage: $0 [--tracks a,b,c] [--pairs N] [--model M] [--skip-baseline]"
      exit 0
      ;;
    *) echo "Unknown argument: $1" >&2; exit 1 ;;
  esac
done

IFS=',' read -r -a TRACK_LIST <<< "$TRACKS"

for track in "${TRACK_LIST[@]}"; do
  case "${track,,}" in
    c)
      "$SCRIPT_DIR/track_c_invariants.sh"
      ;;
    b)
      "$SCRIPT_DIR/track_b_latency.sh"
      ;;
    a)
      "$SCRIPT_DIR/track_a_cache_burn.sh" --pairs "$PAIRS" --model "$MODEL" "${EXTRA_A_ARGS[@]}"
      ;;
    *)
      echo "ERROR: unknown track '$track' (expected a, b, or c)" >&2
      exit 1
      ;;
  esac
done

python3 "$SCRIPT_DIR/summarize.py"
