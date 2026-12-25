#!/usr/bin/env python3
"""Summarize Track A (KV-cache burn) and Track B (hook latency) benchmark results."""

import argparse
import json
import math
from collections import defaultdict
from pathlib import Path
from typing import Dict, List, Optional, Tuple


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


def fmt_pct_stat(vals: List[float]) -> Tuple[str, str, str]:
    """Return (median%, iqr% or N/A when N<4, min%-max%) for fraction values [0..1]."""
    if not vals:
        return ("N/A", "N/A", "N/A")
    s = sorted(vals)
    med = percentile(s, 50) * 100.0
    iqr = f"{(percentile(s, 75) - percentile(s, 25)) * 100.0:.2f}%" if len(s) >= 4 else "N/A"
    mm = f"{s[0] * 100.0:.2f}%-{s[-1] * 100.0:.2f}%"
    return (f"{med:.2f}%", iqr, mm)


def fmt_num_median(vals: List[float], decimals: int = 0) -> str:
    if not vals:
        return "N/A"
    s = sorted(vals)
    med = percentile(s, 50)
    return f"{med:,.{decimals}f}"


def is_row_valid(row: dict) -> bool:
    if "valid" in row:
        return bool(row["valid"])
    return not bool(row.get("rollover", False))


def summarize_track_a(path: Path) -> None:
    grouped: Dict[Tuple[str, int], List[dict]] = defaultdict(list)
    with path.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            row = json.loads(line)
            key = (str(row.get("model", "unknown")), int(row.get("build_secs", 0)))
            grouped[key].append(row)

    print("### Track A: KV-Cache Warmth & Quota Burn (ABBA)")
    print()
    if not grouped:
        print("_No Track A runs found._")
        print()
        return

    for (model, build_secs), all_rows in sorted(grouped.items()):
        valid_rows = [r for r in all_rows if is_row_valid(r)]
        print(f"#### Model: `{model}` | Build Gap: `{build_secs}s` (valid: {len(valid_rows)}/{len(all_rows)})")
        print()
        if not valid_rows:
            print("_No valid Track A runs in this group._")
            print()
            continue

        print(
            "| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |"
        )
        print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
        for arm in ("control", "treatment"):
            arm_all = [r for r in all_rows if r.get("arm") == arm]
            arm_valid = [r for r in valid_rows if r.get("arm") == arm]
            if not arm_all:
                continue

            hit_ratios: List[float] = []
            post_t1_burns: List[float] = []
            total_burns: List[float] = []
            uncached_inputs: List[float] = []
            out_think_toks: List[float] = []

            for r in arm_valid:
                ratio = r.get("turn3_cache_hit_ratio")
                if isinstance(ratio, (int, float)):
                    hit_ratios.append(float(ratio))

                b_post = r.get("burn_delta_post_t1")
                if isinstance(b_post, (int, float)) and b_post >= 0:
                    post_t1_burns.append(float(b_post))

                b_tot = r.get("burn_delta")
                if isinstance(b_tot, (int, float)) and b_tot >= 0:
                    total_burns.append(float(b_tot))

                t3_usage = (r.get("turn3") or {}).get("usage") or {}
                t3_in = t3_usage.get("input_tokens")
                t3_cr = t3_usage.get("cache_read_tokens")
                if isinstance(t3_in, (int, float)) and isinstance(t3_cr, (int, float)):
                    uncached_inputs.append(max(0.0, float(t3_in) - float(t3_cr)))

                t3_out = t3_usage.get("output_tokens")
                t3_thk = t3_usage.get("thinking_tokens")
                if isinstance(t3_out, (int, float)) or isinstance(t3_thk, (int, float)):
                    out_think_toks.append(float(t3_out or 0) + float(t3_thk or 0))

            hit_med, _, _ = fmt_pct_stat(hit_ratios)
            p1_med, p1_iqr, p1_mm = fmt_pct_stat(post_t1_burns)
            tot_med, _, tot_mm = fmt_pct_stat(total_burns)
            uncached_str = fmt_num_median(uncached_inputs, 0)
            out_think_str = fmt_num_median(out_think_toks, 0)

            print(
                f"| {arm} | {len(arm_valid)}/{len(arm_all)} | {hit_med} | {p1_med} ({p1_iqr} / {p1_mm}) | {tot_med} ({tot_mm}) | {uncached_str} | {out_think_str} |"
            )
        print()


def summarize_track_b(path: Path) -> None:
    with path.open("r", encoding="utf-8") as f:
        data = json.load(f)

    results = data.get("results", [])
    meta = data.get("metadata") or {}
    print("### Track B: Hook Execution Latency (ms)")
    print()
    if meta:
        runner = meta.get("runner", "unknown")
        qn_ver = meta.get("quotanap_version", "unknown")
        os_info = meta.get("os", "unknown")
        print(f"_Runner: `{runner}` | Version: `{qn_ver}` | OS: `{os_info}`_")
        print()
    if not results:
        print("_No Track B results found._")
        print()
        return

    print("| Benchmark | N | p50 (ms) | p95 (ms) | p99 (ms) | Min-Max (ms) |")
    print("| --- | ---: | ---: | ---: | ---: | ---: |")
    for item in results:
        name = item.get("command", "unknown")
        times_ms = sorted(float(t) * 1000.0 for t in item.get("times", []))
        if not times_ms:
            continue
        p50 = percentile(times_ms, 50)
        p95 = percentile(times_ms, 95)
        p99 = percentile(times_ms, 99)
        t_min, t_max = times_ms[0], times_ms[-1]
        print(
            f"| `{name}` | {len(times_ms)} | {p50:.2f} | {p95:.2f} | {p99:.2f} | {t_min:.2f}-{t_max:.2f} |"
        )
    print()


def main() -> None:
    parser = argparse.ArgumentParser(description="Summarize quotanap benchmark results.")
    parser.add_argument(
        "--dir",
        type=Path,
        default=None,
        help="Directory containing benchmark outputs (default: bench/results/).",
    )
    args = parser.parse_args()

    results_dir: Optional[Path] = args.dir
    if results_dir is None:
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
        print(f"No benchmark result files found in {results_dir}.")


if __name__ == "__main__":
    main()
