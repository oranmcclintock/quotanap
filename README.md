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
- **22% less 5h quota burned** across a 6-minute build gap with `--keep-cache-warm` (measured end-to-end, including keep-alive turns).
- **~10x faster than a bare Python hook** (~6 ms vs ~59 ms per hook call), so you never feel it in the IDE.
- **0 tokens** sent to the model for `/compact` and model-switch warnings (`systemMessage == ""`).

Every number below is reproducible locally from `bench/`.

### 1. Quota saved across a 6-minute build (`--keep-cache-warm`)

Tested on `gemini-4-neon-low` with a ~150 KB repo context and a 6-minute (360s) build command (3 interleaved control/treatment pairs = 6 runs, same 5h window):

| Setup | Median 5h quota burned | Range (min - max) | Turn 3 reply time |
| :--- | :---: | :---: | :---: |
| Default (cache expires cold) | 1.89% | 1.66% - 2.33% | 5.57 s |
| With `--keep-cache-warm` | **1.47%** | 1.32% - 2.03% | 5.45 s |
| **Savings** | **-22.3% less quota** | - | -0.11 s |

### 2. Hook speed (200 runs each)

How much time `quotanap` adds to each IDE hook call compared to a minimal Python script that only parses stdin JSON and prints `{}`:

| What ran | Typical (p50) | Slowest 5% (p95) |
| :--- | :---: | :---: |
| `quotanap` unwatched repo (instant exit) | **5.69 ms** | 6.83 ms |
| `quotanap` watched `PreInvocation` | **6.19 ms** | 7.56 ms |
| `quotanap` `PreToolUse` (`NotificationTimeoutSeconds=180`) | **6.29 ms** | 7.89 ms |
| `quotanap` `Stop` guardrail check | **6.15 ms** | 7.82 ms |
| Minimal Python script (no IPC) | 59.22 ms | 78.72 ms |

### 3. Safety & 0-token checks

Run `bash bench/track_c_invariants.sh` to verify all 4 automated checks pass:
- `/compact` and mid-thread model-switch nudges send `systemMessage == ""` (0 tokens to the model).
- `Stop` keep-alives hard-stop after 3 heartbeats (9 min max).
- Red quota always cancels keep-alives immediately so they never fight a checkpoint save.

Reproduce all benchmarks locally:

```sh
bash bench/run_all.sh --tracks a,b,c --pairs 3 --model gemini-4-neon-low
python3 bench/summarize.py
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
