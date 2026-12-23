# quotanap

[![CI](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml/badge.svg)](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml)

**Stop burning 10x quota on cold caches and dead agent loops.**

A tiny Rust TUI that sits in your second terminal, stretches your Antigravity (`agy` / IDE / App) quota, and puts your session to sleep cleanly when it runs dry.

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
- **Never blocks your IDE:** Hooks run over local IPC (Unix domain sockets on Linux/macOS, Named Pipes on Windows) at <4ms p95 (`2.9ms` `PreInvocation`, `3.7ms` `PreToolUse`). If a repo is unwatched or anything errors out, it immediately returns `{}` with exit `0`.
- **No prompt cache thrashing:** Never passes `--agent` or mutates prompts while Green.
- **Zero runtime baggage:** Single compiled Rust binary with 6-target prebuilt releases (Linux, macOS, Windows x86_64/arm64). 100% local.

## Install and quick start

Requires the Antigravity `agy` CLI installed and logged in on `PATH` (plus `git` for WIP commits).

### Linux / macOS

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.sh | sh
```

### Windows (PowerShell)

```powershell
irm https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.ps1 | iex
```

Or build from source:

```sh
cargo install --git https://github.com/oranmcclintock/quotanap --locked
```

### Run it in any repo

```sh
# 1. Wire up the hooks, /quotanap skill, and .quotanap/config.toml (backs up hooks.json first)
quotanap init --keep-cache-warm

# 2. Check your weekly sprint budget (0 tokens)
quotanap plan

# 3. Watch your repo in a second terminal with weekly auto-pacing
quotanap -d . --pace

# Or run headlessly in the background (or pass --daemon to quotanap init)
quotanap daemon start
```

See [ROADMAP.md](ROADMAP.md) for what is planned next.

---

Built and dogfooded on Linux with Antigravity. If anything acts weird on macOS or Windows, open an issue. MIT License.
