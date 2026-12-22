# Antigravity (`agy`) Token & Quota Reduction Research

A systems-level engineering analysis of every mechanism `quotanap` can use to reduce Antigravity (`agy`) token and quota burn **without violating Terms of Service or breaking KV-cache prefixes**.

This document is grounded in:
- `quotanap`'s current architecture (`src/hook.rs`, `src/watcher.rs`, `src/config.rs`, `src/telemetry.rs`, `src/ipc.rs`).
- Antigravity's verified lifecycle hook contracts (`SessionStart`, `PreToolUse`, `PostToolUse`, `PreInvocation`, `PostInvocation`, `Stop`).
- Server-side KV-cache economics and real-world community tooling (`antigravity-cache-fix`, `tokrim` / `rtk`, `agy-powerline`).

---

## Executive Summary & Ranked Engineering Table

Not all token savings are equal. A single cold-cache miss on a 120k-token context window costs roughly **10x** the quota of a warm-cache hit, wiping out dozens of turns of micro-optimizations. Accordingly, techniques are ranked by **quota-impact-to-risk ratio**.

| Rank | Technique | Estimated Token/Quota Savings | Hook / Layer | Risk to Cache / ToS | Implementation Effort |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **1** | **KV-cache heartbeat for long background commands (`NotificationTimeoutSeconds=180` + `Stop` `schedule` chaining)** | **40%–75%** on sessions with >5m builds/tests (prevents 10x cold re-prefills) | `PreToolUse` (`overwrite`) + `Stop` (`fullyIdle == false`) | **Low** (extends warm cache legitimately; zero ToS risk; minor 1-turn heartbeat cost if chained) | **Medium** (1–2 days) |
| **2** | **Command-output compression via `PreToolUse` `overwrite.CommandLine` (pipe to local Rust trimmer + `.raw` spill file)** | **25%–55%** on test/build/git-heavy workflows (compounds across every subsequent turn) | `PreToolUse` (`run_command`) + local CLI filter | **Low** (appends short notice to tool result suffix, never mutates prefix; zero ToS risk) | **Medium–High** (3–5 days) |
| **3** | **Optimal `/compact` timing (pre-TTL & pre-bloat advisory via 0-token `user_markdown` or TUI badge)** | **20%–45%** on long threads (>40 steps or before >5m idle breaks) | `PreInvocation` (`metadata.user_markdown`) + `watcher` (`transcriptPath` size) | **Zero** (`user_markdown` with `systemMessage: ""` sends 0 tokens to model; zero cache impact) | **Low** (1 day) |
| **4** | **Model-switch & Orchestrator thrash detector (warn on mid-thread `modelName` changes)** | **15%–40%** when users/orchestrators bounce between model tiers | `PreInvocation` (`modelName` diff per `conversationId`) + TUI alert | **Zero** (read-only telemetry + UI warning; prevents 100% cold prefill on pool switch) | **Low** (0.5 day) |
| **5** | **Cold-cache spike attribution in `/usage` deltas (correlate idle gap >300s with >5x turn burn)** | **10%–25%** indirect (surfaces invisible cache drops + triggers earlier `/compact` or pace adjust) | `watcher` (`BurnTracker` + `PreInvocation` timestamps) | **Zero** (pure local math on 0-token `/usage` polls) | **Low** (0.5–1 day) |
| **6** | **Runaway tool-loop & churn circuit breaker (local `transcript.jsonl` growth + repeated tool error + git diff churn)** | **10%–30%** on stuck agent loops (stops 10%+ single-turn burns *before* next model call) | `PostToolUse` (`error` / `toolCall`) + `PreInvocation` (`terminate`) | **Zero** (prevents wasted turns; non-blocking on hook errors) | **Low–Medium** (1–2 days) |
| **7** | **Static overhead auditor (`quotanap audit` for `GEMINI.md`, always-on rules, skills, and MCP tool schemas)** | **5%–20%** baseline reduction on *every* turn and *every* cold prefill | Offline CLI (`quotanap audit`) | **Zero** (static file inspection only) | **Low** (1 day) |
| **8** | **Green-zone zero-mutation & `user_markdown`-only notices (already partial in `quotanap`)** | **5%–15%** (avoids busting prefix or adding persistent steps on every `invocationNum`) | `PreInvocation` (`invocationNum == 0`, `metadata.user_markdown`) | **Zero** (strictly preserves KV-cache prefix) | **Trivial** (already mostly shipped) |
| **9** | **Trivial-turn frontier-model detector & weekly `--pace` enforcement** | **10%–25%** weekly budget extension | `PreInvocation` (`modelName`, `lastUserInput` heuristic) + `planner.rs` | **Zero** (advisory or soft-cap; `--pace` already shipped in v0.2.0) | **Low** (1 day) |
| **10** | **OS / process-level idle & zombie-command monitor (`/proc` / `sysinfo` child-tree inspection)** | **5%–15%** on hung builds/watchers burning wall-clock past the 5m cache TTL | `watcher` background task | **Zero** (read-only OS metrics) | **Medium** (2 days) |

---

## Current `quotanap` Architecture Baseline

Before proposing new mechanisms, here is what `quotanap` v0.2.0 already does and what Antigravity's hook contract actually allows:

1. **Sub-5ms Local IPC (`src/hook.rs`, `src/ipc.rs`, `src/watcher.rs`):**
   - `quotanap hook` runs synchronously without starting Tokio or spawning `agy`, forwarding the JSON payload over a local Unix Domain Socket (Linux/macOS) or Named Pipe (Windows) to the running `quotanap` watcher.
   - Always exits `0` with `{}` on unwatched repos, `QUOTANAP_MANAGED=1`, malformed stdin, or IPC errors so it never stalls the IDE.
2. **Hook Events Currently Wired:** `PreInvocation`, `PostToolUse`, `PostInvocation`, `Stop`.
   - `PreToolUse` is **not** wired yet, which is the biggest untapped lever in `quotanap`.
3. **Zero-Token Polling (`src/quota.rs`, `src/telemetry.rs`):**
   - `agy -p "/usage" --output-format json` costs 0 tokens.
   - `BurnTracker` already tracks sliding-window OLS velocity (`%/hr`), session weekly delta, hybrid single-turn/poll drop deltas (`max_turn_pct`), and dynamic Red-floor lookahead (`spike_runway_multiplier = 2.5x`).
4. **Critical Antigravity Hook Contract Facts (Verified):**
   - **`PreToolUse`** supports `"overwrite": { ... }` — a shallow, top-level merge into `toolCall.args` before execution. When `overwrite` modifies keys, Antigravity prefixes the tool result with a short notice naming the changed keys (a suffix append, **not** a prefix mutation).
   - **`PostToolUse`** supports `"overwriteResult": "..."`, **but does NOT receive the original tool output in `stdin`** (only `toolCall`, `stepIdx`, `error`, and common fields). Therefore, `PostToolUse` alone cannot filter or truncate stdout; output compression must be initiated in `PreToolUse`.
   - **`PreInvocation`** fires before **every** model call (`invocationNum: 0, 1, 2...`), not just once per user prompt. It supports `systemMessage` with `metadata.user_markdown`: setting `systemMessage: ""` with `metadata.user_markdown: "..."` renders an inline notice to the user while sending **0 tokens to the model**.
   - **Every hook payload** includes `transcriptPath`, `conversationId`, `modelName`, `cwd`, `workspacePaths`, and `lastUserInput`.

---

## Layer 1: KV-Cache Preservation (Highest Leverage)

### 1.1 Exact Causes of Cold-Cache Misses
In Antigravity, the server caches the KV tensors of the prompt prefix (system prompt, tool/MCP declarations, always-on rules, and prior conversation turns) with an approximately **5-minute (300s) idle TTL**. Cached input tokens are billed at a steep discount (roughly 10x cheaper than uncached prefill). A cold-cache miss occurs whenever:
1. **5-Minute TTL Expiration:** A background `run_command` (e.g., `cargo build --release`, `docker build`, full test suite) or a user coffee break exceeds 300 seconds with no model call. The next turn re-prefills the entire context window at full cost.
2. **Mid-Thread Model Switching (Orchestrator Trap):** Switching `modelName` mid-conversation (e.g., Neon -> Hydrogen or Carbon, or bouncing between Orchestrator and Executor models) routes the request to a different model pool that does not share the KV cache, forcing a 100% cold prefill.
3. **Prefix Mutation:** Any change to the beginning of the prompt — editing `GEMINI.md` / `AGENTS.md` mid-session, enabling/disabling an MCP server, or injecting dynamic timestamps/counters into the system prompt — invalidates the cache from the point of mutation onward.
4. **Unnecessary `PreInvocation` Injections:** Injecting a non-empty `systemMessage` on every `invocationNum` bloats the trajectory and adds uncached suffix tokens on every tool round-trip.

### 1.2 Heartbeat Mechanism (`PreToolUse` + `Stop`)
Community workarounds (such as `antigravity-cache-fix`) solve the 5-minute TTL cliff during long background commands by keeping the model loop waking up under 300s:
- **`PreToolUse` (`run_command`):** When a `run_command` call has no `NotificationTimeoutSeconds` (or a value > 180s) and `IsDaemon` is not `true`, `quotanap` can return:
  ```json
  {
    "decision": "allow",
    "overwrite": {
      "NotificationTimeoutSeconds": 180
    }
  }
  ```
  This forces Antigravity to wake the agent at 180s (2 minutes *before* the 5-minute TTL expires) while the command is still running, refreshing the KV cache with a tiny warm-cache turn instead of paying a 10x cold-cache penalty at 310s.
- **`Stop` Hook Chaining (`fullyIdle == false`):** When the agent stops to wait for a background task or subagent (`fullyIdle: false`, `continuationActive: false`) and the watcher sees the current conversation's last model call is approaching >180s old (or expects a long wait), a `Stop` hook can optionally return `{"decision": "continue", "reason": "Schedule a 180s cache keep-alive timer while background tasks run."}` — or only do so when the conversation's `transcriptPath` size exceeds a threshold (e.g., >40 KB) where a cold-cache miss would cost significantly more than a 1-turn warm-cache heartbeat.
- **Break-Even Math:** If a thread has 80k cached tokens, a warm-cache heartbeat costs ~8k-equivalent prefill + ~50 output tokens; a cold-cache miss costs ~80k-equivalent prefill. Therefore, heartbeating is strictly profitable for contexts above ~25k–30k tokens when the wait is 5–15 minutes, and **unprofitable** for short threads or indefinite idle periods (where `/compact` or letting the session sleep is cheaper).

### 1.3 Detecting Cold-Cache Spikes in `/usage` Deltas
`quotanap` already records `last_pre_invocation_at` in `BurnTracker` (`src/telemetry.rs`) and computes `group_last_turn_delta_pct`. By tracking `idle_secs_since_last_invocation` per `conversationId`:
- If `idle_secs >= 300` **and** the subsequent single-turn delta is `>= 3x` the conversation's rolling median turn delta, `quotanap` can classify the event as a **`CACHE_MISS_SPIKE`** in the TUI event log and `history.jsonl`.
- Similarly, if `modelName` changes within the same `conversationId` and the next turn spikes, `quotanap` can tag it as **`MODEL_SWITCH_PREFILL`**.
- This gives users concrete visibility into *why* their 5h bucket suddenly dropped 6% in one turn.

---

## Layer 2: Context Window & Tool-Output Compression

### 2.1 The Compounding Cost of Verbose Tool Output
Every byte returned by `run_command` or `read_file` is appended to the conversation trajectory and **re-read on every subsequent turn** until `/compact` or session end. A single 40 KB `cargo test` or `npm install` dump (~10k tokens) repeated across 15 turns costs 150k input tokens (even warm-cached, that adds up and accelerates context-window saturation and auto-compaction).

### 2.2 What Hooks Can Legally Do (and What They Cannot)
Because Antigravity's `PostToolUse` does **not** receive the tool output in `stdin`, there are only two clean, ToS-compliant interception points:

1. **`PreToolUse` Command Wrapping (`overwrite.CommandLine`):**
   - This is the exact pattern used by `tokrim` (`tkr`) and `rtk`, and it is natively supported by Antigravity's `PreToolUse` `overwrite` field.
   - For high-noise, read-only/test commands (`cargo test`, `pytest`, `npm test`, `git diff`, `git log`, `kubectl logs`, `docker build`), `quotanap` can rewrite `CommandLine` to pipe through a fast, local Rust subcommand (`quotanap trim --cmd <kind> --raw-dir .quotanap/raw/`):
     - Strips ANSI escape sequences and carriage-return progress bars (`\r`).
     - Deduplicates repeated compiler/linter boilerplate.
     - Preserves exit code (`set -o pipefail` / direct child `Command` execution in Rust, avoiding shell quoting bugs!).
     - For passing test suites: collapses 500 `test ... ok` lines into a 5-line summary.
     - For failing test suites: keeps all failure headers, panic messages, and stack traces, and tails verbose logs.
     - **Always writes the untouched output to `.quotanap/raw/<id>.log`** and appends a 1-line pointer (`[quotanap trimmed 38.4 KB -> 1.2 KB; full output: .quotanap/raw/0042.log]`) so the agent can `read_file` specific line ranges if needed.
   - **Safety rules for `PreToolUse` rewriting:**
     - Never rewrite interactive commands, shell redirects (`>`, `|`), compound `&&` chains with side effects unless wrapped as a subshell/runner, or commands that write binary data to stdout.
     - Start with an explicit allowlist of well-known noisy commands (`cargo test`, `cargo clippy`, `pytest`, `jest`, `vitest`, `git diff`, `git log`, `kubectl get/logs`) and make it opt-in (`[trim] enabled = true`).
2. **`PreToolUse` `read_file` Guardrails:**
   - When an agent calls `read_file` on a massive generated file (`package-lock.json`, `Cargo.lock`, `*.min.js`, large `.jsonl` logs) without `StartLine`/`EndLine`, `PreToolUse` can either `deny` with a helpful reason (`"File is 240 KB; pass StartLine/EndLine or search with grep"`) or `overwrite` `EndLine: 200` on first read.

---

## Layer 3: Static Overhead & Idle Burn

### 3.1 Baseline Prompt Bloat (Paid on Every Turn)
Before the user types a single word, every turn loads:
- Global + workspace `GEMINI.md` / `AGENTS.md` and `always_on` rules.
- Names and descriptions of every installed skill (progressive disclosure keeps full `SKILL.md` out, but 60+ skills still add ~4k–8k tokens of metadata).
- Tool schemas for every enabled MCP server (eagerly loaded schemas are the worst offender; lazy schemas still list server/tool names).

**`quotanap audit` (Offline CLI):** A zero-token local command that scans `~/.gemini/config/` and `.agents/`, estimates baseline token weight (`bytes / 4`) per rule file, skill description, and MCP server, and flags:
- Oversized `always_on` rules (>4 KB) that should be `model_decision` or on-demand skills.
- Unused or duplicate MCP servers inflating the static prefix.

### 3.2 Optimal `/compact` Timing
Running `/compact` **after** the 5-minute KV-cache TTL expires is the worst possible timing: Antigravity has to pay a **10x cold-cache prefill** of the entire bloated thread just to generate the compaction summary.
- **Optimal timing:** Run `/compact` **while the cache is still warm** (within <4 minutes of the last turn) right before taking a break, switching subtasks, or when `transcript.jsonl` crosses a size threshold (e.g., >150 KB / ~35k–40k tokens).
- **Zero-Token Advisory:** `quotanap` can track `transcriptPath` file size (`fs::metadata().len()`) on every `PreInvocation` and `PostInvocation`. When the transcript crosses the configured threshold while the cache is warm, `quotanap` can emit a **0-token UI-only notice** via `PreInvocation`:
  ```json
  {
    "injectSteps": [
      {
        "systemMessage": {
          "systemMessage": "",
          "metadata": {
            "user_markdown": "**quotanap:** Context is ~45k tokens and cache is warm. Run `/compact` now before pausing to avoid a 10x cold prefill."
          }
        }
      }
    ]
  }
  ```
- **Fresh Handoff Sessions vs. Stale Threads:** Starting a fresh session from `.quotanap/handoff.json` resets context to ~2k–5k tokens instead of carrying 100k+ tokens of stale history across a 5-hour quota reset.

---

## Layer 4: Model & Burn-Velocity Routing

### 4.1 Detecting Unnecessary Frontier-Model Usage
`PreInvocation` receives both `modelName` and `lastUserInput` on every turn.
- If a user (or orchestrator) runs a frontier/heavy model (e.g., `hydrogen`, `carbon`, `opus`, `pro`) on short, trivial prompts (e.g., `"commit this"`, `"fix typo"`, `"run tests"`, `len < 40 chars` with `invocationNum == 0`), `quotanap` can surface a 0-token `user_markdown` nudge or TUI warning (`HIGH-COST MODEL ON SHORT TURN`).
- More importantly, `quotanap` can enforce **per-model burn-rate caps** (already implemented in `src/config.rs` via `model_burn_rate_overrides`, e.g., `carbon = 45%/hr` vs default `75%/hr`).

### 4.2 Dynamic Red-Floor Lookahead & Weekly Pacing
Already shipped in `quotanap v0.2.0`:
- **Dynamic Red Floor (`spike_runway_multiplier = 2.5x`):** If the last turn burned 6%, the effective Red floor automatically lifts from 8% to `max(8%, 6% * 2.5) = 15%`, preventing a single heavy turn from hitting 0% mid-tool-call.
- **Weekly Sprint Pacing (`--pace`, `src/planner.rs`):** Maps weekly allowance across planned 5h sprints (default 4/week) and auto-adjusts `max_session_weekly_pct` so one heavy afternoon cannot burn the entire week's budget.
- **Future Enhancement:** Combine `modelName` + `transcriptPath` size to predict the *next* turn's burn *before* it runs (e.g., if `idle_secs > 300` AND `transcript_bytes > 200 KB` AND `remaining < 15%`, warn or trigger checkpoint *before* paying the cold-cache prefill).

---

## Layer 5: OS / Process-Level & Local Telemetry Signals

All of the following signals cost **0 tokens** and run locally in `<5ms`:

1. **`transcriptPath` Byte Growth & Step Velocity:**
   - `fs::metadata(transcript_path).len()` on every hook call tracks exact bytes added per turn.
   - A sudden jump of >50 KB in a single tool step immediately identifies a verbose tool dump; sustained growth with zero git diff signals a read/search spin loop.
2. **Repeated Tool-Error Loop Detection (`PostToolUse`):**
   - `PostToolUse` receives `toolCall.name`, `toolCall.args`, and `error`.
   - If the same `(toolName, args_hash)` fails 3+ consecutive times (or 5+ errors in a row across any tool), `quotanap` can intercept the next `PreInvocation` and either inject a 1-line circuit-breaker hint or `terminate` before the agent burns 10% quota retrying the same broken command.
3. **Git Working-Tree Churn (`git status --porcelain` / `git diff --shortstat`):**
   - Running a fast, throttled (e.g., every 30s) `git diff --shortstat` in the watcher correlates token burn with actual code progress. High `%/hr` burn with 0 lines changed across 5+ minutes is a strong signal of a stuck research/retry loop.
4. **Process Tree & CPU/IO Idle Inspection (`/proc` on Linux, `sysinfo` cross-platform):**
   - Inspecting child processes of `agy` lets `quotanap` distinguish between "user stepped away for lunch" (no active child processes, 0% CPU -> let cache expire, suggest `/compact` next time) vs. "long `cargo build` / `pytest` running" (active child process consuming CPU/IO -> keep KV cache warm via 180s heartbeat).
5. **Local IPC Latency & `/usage` Poll Health:**
   - Already tracked in `watcher.rs` (`POLL_ERR` exponential backoff + `[STALE]` TUI badge). Extending this with per-conversation `last_invocation_at` gives exact cache-warmth countdowns (`CACHE: 3m 12s` in the TUI header, similar to `agy-powerline` / ModStage).

---

## Recommended Implementation Roadmap (Phased, No ToS Risk)

1. **Phase A (Zero-Risk Telemetry & Visibility — ~2 days):**
   - Add live **5-min KV-cache warmth countdown** (`CACHE: 04:12` / `COLD`) to the TUI header using `last_pre_invocation_at`.
   - Add **Cold-Cache Spike** and **Mid-Thread Model Switch** detection in `BurnTracker` + event log.
   - Add **0-token `user_markdown` `/compact` advisory** when `transcriptPath` exceeds threshold while cache is warm.
   - Add **Repeated Tool-Error Loop** detector in `PostToolUse` + `PreInvocation`.
2. **Phase B (Active KV-Cache & Output Savings — ~4–5 days):**
   - Wire `PreToolUse` hook in `quotanap init` and `src/hook.rs`.
   - Implement opt-in `NotificationTimeoutSeconds=180` overwrite for long `run_command` calls when context is warm and large.
   - Implement opt-in `quotanap trim` command-output compressor via `PreToolUse` `overwrite.CommandLine` with `.quotanap/raw/` spill files.
3. **Phase C (Static Hygiene — ~1 day):**
   - Add `quotanap audit` to report token weight of `GEMINI.md` / `AGENTS.md`, skills, and MCP configs.
