#!/usr/bin/env python3
"""Summarize Track A (KV-cache burn) and Track B (hook latency) benchmark results."""

import json
import math
from pathlib import Path
from typing import List


def percentile(sorted_vals: List[float], p: float) -> float:
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    k = (len(sorted_vals) - 1) * (p / 100.0)
    f = math.floor(k)
    c = math.ceil(k)
    if f == c:
        return sorted_vals[int(k)]
    return sorted_vals[f] + (sorted_vals[c] - sorted_vals[f]) * (k - f)


def summarize_track_a(path: Path) -> None:
    rows = []
    with path.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            row = json.loads(line)
            if not row.get("rollover", False):
                rows.append(row)

    print("### Track A: KV-Cache Warmth & Quota Burn (ABBA)")
    print()
    if not rows:
        print("_No valid (non-rollover) Track A runs found._")
        print()
        return

    print("| Arm | N | Burn Median | Burn IQR | Burn Min-Max | Turn 3 Latency Median (s) | Turn 3 Latency IQR (s) |")
    print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for arm in ("control", "treatment"):
        arm_rows = [r for r in rows if r.get("arm") == arm]
        if not arm_rows:
            continue
        burns = sorted(float(r["burn_delta"]) for r in arm_rows if r.get("burn_delta", -1) >= 0)
        lats = sorted(float(r["turn3_latency_s"]) for r in arm_rows if "turn3_latency_s" in r)
        b_med = percentile(burns, 50)
        b_iqr = percentile(burns, 75) - percentile(burns, 25)
        b_min, b_max = (burns[0], burns[-1]) if burns else (0.0, 0.0)
        l_med = percentile(lats, 50)
        l_iqr = percentile(lats, 75) - percentile(lats, 25)
        print(
            f"| {arm} | {len(arm_rows)} | {b_med:.5f} | {b_iqr:.5f} | {b_min:.5f}-{b_max:.5f} | {l_med:.3f} | {l_iqr:.3f} |"
        )
    print()


def summarize_track_b(path: Path) -> None:
    with path.open("r", encoding="utf-8") as f:
        data = json.load(f)

    results = data.get("results", [])
    print("### Track B: Hook Execution Latency (ms)")
    print()
    if not results:
        print("_No Track B results found._")
        print()
        return

    print("| Benchmark | N | p50 (ms) | IQR (ms) | p95 (ms) | p99 (ms) | Min-Max (ms) |")
    print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for item in results:
        name = item.get("command", "unknown")
        times_ms = sorted(float(t) * 1000.0 for t in item.get("times", []))
        if not times_ms:
            continue
        p50 = percentile(times_ms, 50)
        iqr = percentile(times_ms, 75) - percentile(times_ms, 25)
        p95 = percentile(times_ms, 95)
        p99 = percentile(times_ms, 99)
        t_min, t_max = times_ms[0], times_ms[-1]
        print(
            f"| `{name}` | {len(times_ms)} | {p50:.2f} | {iqr:.2f} | {p95:.2f} | {p99:.2f} | {t_min:.2f}-{t_max:.2f} |"
        )
    print()


def main() -> None:
    results_dir = Path(__file__).resolve().parent / "results"
    track_a = results_dir / "track_a_runs.jsonl"
    track_b = results_dir / "track_b_latency.json"

    found = False
    if track_a.exists():
        summarize_track_a(track_a)
        found = True
    if track_b.exists():
        summarize_track_b(track_b)
        found = True
    if not found:
        print("No benchmark result files found in bench/results/.")


if __name__ == "__main__":
    main()
