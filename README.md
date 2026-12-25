# quotanap

[![CI](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml/badge.svg)](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml)

**Stop burning 10x quota on cold caches and dead agent loops.**

A fast, non-blocking Rust supervisor and TUI for Antigravity (`agy` / IDE / App). Run it headlessly as a background daemon or watch it live in a terminal to stretch your quota, keep the 5-minute KV cache warm, and put your session to sleep cleanly before 0%.

![quotanap demo](assets/demo.gif)

```text
Weekly Quota Plan (Gemini Models)
  Weekly Remaining        : 77.1%
  Reset In                : 6d 21.5h
  Pace Status             : OVER_BUDGET (-21.4% vs 98.5% expected)
  Sprint Cost             : 17.8%/sprint (learned from 4 sprint(s))
  Est. Sprints Left       : ~4.3
  Daily Budget            : 11.2%/day
  Recommended Session Cap : 19.6%
```

## Why I built this

I kept kicking off long Antigravity refactors, walking away for six minutes while a test suite ran, and coming back to a cold KV cache burning 10x quota. Other times a single runaway loop would wipe my weekly allowance on a Tuesday, or a session would die at 0% mid-edit and waste another chunk of tokens just getting back up to speed.

I did not want a bloated dashboard or three separate Python scripts glued together. I wanted one fast Rust binary sitting in the corner of my screen that stretches my quota, paces my week, and hands off cleanly when the bucket empties.

## What it does

### 1. While you are building (stretch the quota)
- **KV-cache heartbeat (`--keep-cache-warm`):** Keeps the 5-minute prompt cache alive during long background builds and test runs by injecting `NotificationTimeoutSeconds=180` on non-daemon `run_command` calls and chaining up to 3 guarded `Stop` keep-alive timers (always yielding immediately to Red checkpoints).
- **0-token `/compact` and model-switch nudges:** Tracks transcript size (`fs::metadata().len()`) and mid-thread model switches locally, then surfaces inline UI warnings via Antigravity's `metadata.user_markdown` contract with `systemMessage: ""` so zero tokens are sent to the model.

### 2. Across the week (pace the budget)
- **Weekly sprint planner (`quotanap plan` and `--pace`):** Learns how much weekly quota your sprints actually burn in a local append-only `history.jsonl`, shows whether you are `AHEAD`, `ON_TRACK`, or `OVER_BUDGET`, and dynamically scales your per-session cap so Monday does not eat Thursday.
- **Velocity and spike breakers:** Trips Red early if a single session burns `15.0%` of your weekly limit, exceeds rolling burn velocity (`75.0%/hr` default, `45.0%/hr` for Carbon), or drops `8.0%` in one turn (`2.5x` dynamic Red floor).
- **Session budget delta (`quotanap quota --json`):** Outputs `session_weekly_spent_pct` and `budget_remaining_pct` directly so scripts or agents can read live spend without manual math.
- **Zero-terminal background daemon (`quotanap daemon start|stop|status`):** Run the watcher headlessly in the background (or enable `auto_daemon = true` / `quotanap init --daemon`) so initialized repos enforce caps without keeping a second terminal open.

### 3. When you still hit 0% (nap cleanly)
- **Graceful handoff and wake:** Injects a 2-turn grace window to write `.quotanap/handoff.json`, auto-captures hybrid 0-token metadata (git branch, diff shortstat, transcript path) on `Stop`, commits WIP work onto a `wip/quotanap-...` branch off `main`, optionally runs a custom `on_checkpoint_cmd`, and schedules a native OS wake timer (`systemd --user`, macOS `launchd`, or Windows Task Scheduler) to pick back up after reset.
- **Secret-safe WIP saves and cheap drift checks:** A pre-commit secret denylist excludes `.env*`, `*.pem`, `*.key`, and similar files before staging and logs a warning instead of aborting the Red save. On resume, a touched-file SHA-256 drift check compares only the files from the WIP commit and flags only the ones that changed, never dumping full diffs into context.
- **Wake resilience:** Waits for network reconnect after waking from sleep, runs a reset-drift grace loop if the timer fires slightly early, holds a per-repo exclusive lockfile (`.quotanap/quotanap.lock`) to prevent overlapping watchers, and inhibits OS sleep during active headless slices.
- **Model-agnostic handoff:** Because `.quotanap/handoff.json` is plain JSON on disk (and `on_checkpoint_cmd` receives `QUOTANAP_HANDOFF_PATH` and `QUOTANAP_REPO_DIR`), you can pass the handoff to any other AI coding agent or local model (like Ollama, Aider, or OpenCode) to keep working while Antigravity naps.

## Hard rules it obeys

- **0 tokens spent watching:** Polls `agy -p "/usage" --output-format json` on a 5s floor with exponential backoff. No extra LLM API calls.
- **Never blocks your IDE:** Hooks run over local IPC (Unix domain sockets on Linux/macOS, Named Pipes on Windows) in ~6 ms. If a repo is unwatched or anything errors out, it immediately returns a non-blocking pass-through with exit `0`.
- **No prompt cache thrashing:** Never passes `--agent` or mutates prompts while Green.
- **Zero runtime baggage:** Single compiled Rust binary with 6-target prebuilt releases (Linux, macOS, Windows x86_64/arm64). 100% local.

## Benchmarks

Short version:
- **Up to 39% less 5h quota burned** on `claude-sonnet-5-5-low` and **68% less** on `gemini-4-neon-low` across a 6-minute build gap with `--keep-cache-warm` (zero overlap between control and treatment ranges).
- **11x-22x faster than a bare Python hook** (**1.88-3.77 ms** vs **41.58 ms** per hook call, warm page cache, no shell wrapper).
- **0 tokens** sent to the model for `/compact` and model-switch warnings (`systemMessage == ""`).

Every raw JSONL run, `manifest.json`, and watcher log is published in [`bench/published/20261225_v0.4.1/`](bench/published/20261225_v0.4.1/) and reproducible locally from `bench/`.

### 1. Quota saved across a 6-minute build (`--keep-cache-warm`)

Deterministic 97 KB inline Rust fixture (identical Turn 1 input bytes across every trial, zero tool-call variance), 360s build gap, 2 interleaved ABBA pairs (4 runs) per model inside the same 5h window, measuring **Post-T1 5h quota burn** (Turn 2 + Turn 3, including keep-alive turns):

| Model | Control (cold cache) | With `--keep-cache-warm` | Post-T1 Savings | Total 5h Burn (Ctrl -> Treat) |
| :--- | :---: | :---: | :---: | :---: |
| **`claude-sonnet-5-5-low`** | 14.88% (`14.44%-15.32%`) | **9.07%** (`8.59%-9.56%`) | **-39.0%** | 20.35% -> **14.55%** (-28.5%) |
| **`gemini-4-neon-low`** | 0.59% (`0.53%-0.64%`) | **0.19%** (`0.12%-0.27%`) | **-67.8%** | 1.53% -> **0.84%** (-45.1%) |
| **`gemini-4-neon-high`** *(high thinking)* | 0.20% (`0.19%-0.20%`) | 0.32% (`0.25%-0.38%`) | +0.12 pp *(see below)* | 0.43% -> 0.78% |

*Honest note on `gemini-4-neon-high`:* High-thinking models spend ~2,400 thinking tokens per turn, which outweighs a 97 KB input cache miss. Use `--keep-cache-warm` on large contexts or models where input prefill dominates (like `claude-sonnet-5-5` or `gemini-4-neon-low`).

### 2. Hook speed (200 runs each, warm page cache, `shell=False`)

How much time `quotanap` adds to each IDE hook call compared to a standard `python3` script that only parses stdin JSON and prints `{}` (no IPC):

| What ran | Typical (p50) | p95 | p99 |
| :--- | :---: | :---: | :---: |
| `quotanap` unwatched repo (instant exit) | **1.88 ms** | 2.15 ms | 2.40 ms |
| `quotanap` watched `PreInvocation` | **2.00 ms** | 2.34 ms | 2.41 ms |
| `quotanap` `PreToolUse` (`NotificationTimeoutSeconds=180`) | **2.44 ms** | 4.70 ms | 5.00 ms |
| `quotanap` `Stop` guardrail check | **3.77 ms** | 6.05 ms | 6.61 ms |
| Minimal Python script (`json.load` + `print("{}")`, no IPC) | 41.58 ms | 59.54 ms | 70.59 ms |

### 3. Safety & 0-token checks

Run `bash bench/track_c_invariants.sh` to verify all 4 automated checks pass:
- `/compact` and mid-thread model-switch nudges send `systemMessage == ""` (0 tokens to the model).
- `PreToolUse` explicitly returns `decision == "allow"` and `overwrite.NotificationTimeoutSeconds == 180`.
- `Stop` keep-alives hard-stop after 3 heartbeats (9 min max) and yield `{}` immediately in Red quota.

Reproduce or audit all benchmarks locally:

```sh
# Recompute tables from the published raw JSONL
python3 bench/summarize.py --dir bench/published/20261225_v0.4.1

# Or run fresh benchmarks yourself
bash bench/run_all.sh --tracks a,b,c --pairs 2 --model gemini-4-neon-low
```

### When NOT to use `--keep-cache-warm`

- **Commands under 5 minutes:** The KV cache is already warm when the command returns, so heartbeats add nothing.
- **Small contexts under 20k tokens:** Re-prefilling a small prompt is cheap enough that keeping the cache warm does not pay for itself.
- **AFK gaps over 9 minutes:** `quotanap` caps `Stop` keep-alives at 3 heartbeats (9 minutes) on purpose so an idle terminal cannot drain your quota.
- **Final turn of a session:** If you are done with the thread, let the cache expire naturally.
- **Mid-thread model switches:** Switching models invalidates the previous model's KV cache anyway, so warming it before a switch is wasted work.

## Install and quick start

Requires the Antigravity `agy` CLI installed and logged in on `PATH` (plus `git` for WIP commits).

### Linux / macOS

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.sh | sh
```

### Windows (PowerShell)

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.ps1 | iex"
```

Or install with `cargo-binstall` / build from source:

```sh
cargo binstall quotanap
# or from source:
cargo install --git https://github.com/oranmcclintock/quotanap --locked
```

### Let `agy` install it for you

Paste this 3-line prompt into Antigravity:

```text
Install quotanap from https://github.com/oranmcclintock/quotanap using the official installer for my OS.
Run `quotanap init --keep-cache-warm --daemon` in this repo so hooks and the background daemon are active.
Run `quotanap plan` and report my current weekly quota pace.
```

### Run it in any repo

```sh
# 1. Wire up the hooks, /quotanap skill, and .quotanap/config.toml (backs up hooks.json first)
quotanap init --keep-cache-warm

# 2. Check your weekly sprint budget (0 tokens)
quotanap plan

# 3. Run headlessly in the background (or pass --daemon to quotanap init)
quotanap daemon start

# Or watch live in a terminal with weekly auto-pacing
quotanap -d . --pace
```

Need to revert? Remove the `hooks.json` entry and `/quotanap` skill in one line:

```sh
quotanap uninstall-ide
```

### Platform support and timer-free mode

CI tests Linux, macOS, and Windows (`x86_64` and `arm64` prebuilt binaries). On WSL2, Docker, headless SSH, or any machine where you do not want OS wake timers (`systemd --user`, `launchd`, or Task Scheduler), `quotanap` degrades cleanly without timers so `--keep-cache-warm`, `quotanap plan`, and `quotanap daemon` still work out of the box.

See [CHANGELOG.md](CHANGELOG.md) for release history and [ROADMAP.md](ROADMAP.md) for what is planned next.

---

MIT License.
