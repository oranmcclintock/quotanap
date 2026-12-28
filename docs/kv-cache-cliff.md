# The 5-Minute KV-Cache Cliff: Why a 6-Minute Build Burns 28-45% More Quota, and When Keep-Alive Heartbeats Backfire

If you use Google Antigravity (`agy`) on a 5-hour rolling quota, you have probably noticed a frustrating pattern. You load a codebase into a thread, kick off a 6-minute build or test suite, come back when it finishes, ask one short follow-up question, and watch your 5-hour allowance drop way harder than it did on the previous turns.

The culprit is the 5-minute KV-cache TTL.

## What happens at the 5-minute mark

Antigravity caches your prompt prefix (system prompt, tool declarations, rules, and prior conversation turns) on the server for about 5 minutes. While that cache is warm, repeated input tokens are heavily discounted. If the thread sits idle for more than 300 seconds with no model call, the cache expires cold.

When your 6-minute build finishes and the agent runs its next turn, the server has to re-prefill the entire conversation from scratch at full input cost. With Gemini 4 prompt-cache pricing shifting cache writes to 1.25x base input rate in exchange for a 5-minute minimum TTL, letting a large thread go cold during a build is even more expensive than before.

## Controlled benchmark: 6-minute build gap (cold vs warm)

To measure the actual impact on the Antigravity 5-hour limit instead of guessing, I built a deterministic benchmark harness and ran paired ABBA trials (`Control -> Treatment -> Treatment -> Control`, 2 pairs / 4 runs per model inside the same 5-hour window, zero rollovers).

Setup:
- **Identical Turn 1 context:** A deterministic 97 KB inline Rust fixture concatenated directly into Turn 1 so every run starts with the exact same input bytes (no LLM tool-call variance).
- **Turn 2 build gap:** A non-daemon 360-second (6-minute) build command, just past the 5-minute KV-cache TTL.
- **Turn 3 follow-up:** A pinned `<=40`-token JSON response so output-token variance cannot skew the delta.
- **Control arm:** Default `agy` behavior (the 360s build lets the KV cache expire cold).
- **Treatment arm:** A `PreToolUse` hook sets `NotificationTimeoutSeconds=180` on non-daemon shell calls so the agent wakes at 3 minutes and refreshes the KV cache before the 5-minute cliff.

All raw JSONL traces, `manifest.json`, and watcher logs are published in [`bench/published/20261225_v0.4.1/`](../bench/published/20261225_v0.4.1/).

| Model | Total 5h Burn (Cold -> Warm) | Total Delta (`pp` / `%`) | Post-T1 Burn (Cold -> Warm) | Post-T1 Delta (`pp` / `%`) |
| :--- | :---: | :---: | :---: | :---: |
| **`claude-sonnet-5-5-low`** | 20.35% -> **14.55%** | **-5.80 pp (-28.5%)** | 14.88% -> 9.07% | -5.81 pp (-39.0%) |
| **`gemini-4-neon-low`** | 1.53% -> **0.84%** | **-0.69 pp (-45.1%)** | 0.59% -> 0.19% | -0.40 pp (-67.8%) |
| **`gemini-4-neon-high`** *(high thinking)* | 0.43% -> 0.78% | +0.35 pp (+81.4%) | 0.20% -> 0.32% | +0.12 pp (+60.0%) |

Every number above targets the **5-9 minute win window** and includes the cost of the keep-alive wakeup itself. On both `claude-sonnet-5-5-low` and `gemini-4-neon-low`, there was zero overlap between the control and treatment burn ranges.

## When keep-alive heartbeats backfire

Look at the third row in the table above: on `gemini-4-neon-high`, keeping the cache warm actually burned *more* quota (`0.43% -> 0.78%`, `+0.35 pp / +81.4%` total; `+0.12 pp / +60.0%` post-T1).

Why? Because high-thinking models spend roughly 2,400 thinking tokens per turn, and thinking/output tokens are weighted much higher than input tokens. On a 97 KB context, paying for an extra high-thinking wakeup turn cost more than re-prefilling the cold input cache.

In practice, keep-alive heartbeats only win inside the **5-9 minute window** when input prefill dominates. Skip them in both losing regimes and edge cases:
1. **Commands under 5 minutes:** The 180s heartbeat can fire unnecessarily when the cache would have stayed warm naturally.
2. **Gaps over 9 minutes:** Keep-alives are capped at 3 heartbeats (9 minutes) so an idle terminal cannot drain your quota, meaning 3 heartbeats fire and the cache still expires.
3. **Small contexts (under ~20k tokens):** Re-prefilling a tiny thread is cheap.
4. **High-thinking models on small-to-medium threads:** Thinking-token cost on the wakeup turn outweighs the input savings.
5. **Mid-thread model switches:** Switching models invalidates the previous model's KV cache anyway.

## Reproducing the trace

The open-source benchmark harness and supervisor used to collect these numbers is [quotanap](https://github.com/oranmcclintock/quotanap), a compiled Rust binary with zero runtime dependencies for Antigravity (`agy`) quotas, 5-minute KV-cache warmth (`--keep-cache-warm`), weekly sprint pacing, and checkpoint handoffs.

You can recompute the tables directly from the published raw JSONL or run fresh paired trials yourself:

```sh
# Recompute tables from the published controlled trace
python3 bench/summarize.py --dir bench/published/20261225_v0.4.1

# Run fresh paired trials locally
bash bench/run_all.sh --tracks a,b,c --pairs 2 --model gemini-4-neon-low
```
