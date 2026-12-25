### Track A: KV-Cache Warmth & Quota Burn (ABBA)

#### Model: `claude-sonnet-5-5-low` | Build Gap: `360s` (valid: 4/4)

| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| control | 2/2 | 309.35% | 14.88% (N/A / 14.44%-15.32%) | 20.35% (19.91%-20.80%) | 0 | 1,288 |
| treatment | 2/2 | 592.54% | 9.07% (N/A / 8.59%-9.56%) | 14.55% (14.06%-15.03%) | 0 | 1,498 |

#### Model: `claude-sonnet-5-5-medium` | Build Gap: `360s` (valid: 1/4)

| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| control | 1/2 | 307.97% | 15.05% (N/A / 15.05%-15.05%) | 20.53% (20.53%-20.53%) | 0 | 1,366 |
| treatment | 0/2 | N/A | N/A (N/A / N/A) | N/A (N/A) | N/A | N/A |

#### Model: `gemini-4-neon-high` | Build Gap: `360s` (valid: 4/4)

| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| control | 2/2 | 326.07% | 0.20% (N/A / 0.19%-0.20%) | 0.43% (0.20%-0.66%) | 0 | 2,416 |
| treatment | 2/2 | 394.73% | 0.32% (N/A / 0.25%-0.38%) | 0.78% (0.77%-0.78%) | 0 | 2,366 |

#### Model: `gemini-4-neon-low` | Build Gap: `360s` (valid: 4/4)

| Arm | Valid/Total | Turn 3 Cache Hit (%) | Post-T1 5h Burn Med (IQR / Min-Max) | Total 5h Burn Med (Min-Max) | Turn 3 Uncached Input (tok) | Turn 3 Out+Think (tok) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| control | 2/2 | 157.48% | 0.59% (N/A / 0.53%-0.64%) | 1.53% (1.06%-1.99%) | 0 | 1,339 |
| treatment | 2/2 | 396.03% | 0.19% (N/A / 0.12%-0.27%) | 0.84% (0.80%-0.88%) | 0 | 1,364 |

### Track B: Hook Execution Latency (ms)

_Runner: `python_fallback` | Version: `quotanap 0.4.1` | OS: `Linux 7.3.6-17-omarchy x86_64`_

| Benchmark | N | p50 (ms) | p95 (ms) | p99 (ms) | Min-Max (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `1_unwatched_pre_invocation` | 200 | 1.88 | 2.15 | 2.40 | 1.51-2.67 |
| `2_watched_green_pre_invocation` | 200 | 2.00 | 2.34 | 2.41 | 1.50-2.50 |
| `3_pre_tool_use_run_command` | 200 | 2.44 | 4.70 | 5.00 | 1.77-5.53 |
| `4_stop_guardrail_check` | 200 | 3.77 | 6.05 | 6.61 | 1.84-7.26 |
| `5_python_json_baseline` | 200 | 41.58 | 59.54 | 70.59 | 16.84-73.80 |

