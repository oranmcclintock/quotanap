### Track A: KV-Cache Warmth & Quota Burn (ABBA)

#### Model: `claude-sonnet-5-5-low` | Build Gap: `360s` (valid: 1/4)

| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| control | 1/2 | 428.82% | 16.34% (N/A / 16.34%-16.34%) | 21.90% (21.90%-21.90%) | 0 | 1,674 |
| treatment | 0/2 | N/A | N/A (N/A / N/A) | N/A (N/A) | N/A | N/A |

#### Model: `gemini-4-neon-high` | Build Gap: `360s` (valid: 4/4)

| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| control | 2/2 | 326.61% | 0.22% (N/A / 0.20%-0.24%) | 0.76% (0.74%-0.78%) | 0 | 2,302 |
| treatment | 2/2 | 395.46% | 0.24% (N/A / 0.24%-0.25%) | 0.51% (0.24%-0.79%) | 0 | 2,312 |

#### Model: `gemini-4-neon-low` | Build Gap: `360s` (valid: 4/4)

| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| control | 2/2 | 328.68% | 0.36% (N/A / 0.21%-0.52%) | 0.74% (0.73%-0.75%) | 0 | 767 |
| treatment | 2/2 | 396.91% | 1.34% (N/A / 1.16%-1.53%) | 1.53% (1.37%-1.69%) | 0 | 1,072 |

### Track B: Hook Execution Latency (ms)

_Runner: `python_fallback` | Version: `quotanap 0.5.0` | OS: `Linux 7.3.10-6-omarchy x86_64`_

| Benchmark | N | p50 (ms) | p95 (ms) | p99 (ms) | Min-Max (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `1_unwatched_pre_invocation` | 200 | 2.08 | 2.54 | 2.73 | 1.65-3.15 |
| `2_watched_green_pre_invocation` | 200 | 2.39 | 4.33 | 4.85 | 1.67-5.19 |
| `3_pre_tool_use_run_command` | 200 | 2.15 | 2.58 | 2.80 | 1.74-2.99 |
| `4_stop_guardrail_check` | 200 | 2.29 | 2.69 | 2.88 | 1.78-3.02 |
| `5_python_json_baseline` | 200 | 34.80 | 53.75 | 75.36 | 31.32-108.68 |

