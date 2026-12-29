# quotanap

[![CI](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml/badge.svg)](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml)

**Most of your Antigravity quota isn't burned by writing code. It's burned by letting the 5-minute prompt cache go cold.** `quotanap` is a single-binary Rust supervisor and TUI for Antigravity (`agy` / IDE / App) that keeps the cache warm across long builds (saving 28-45% total 5h quota in controlled tests), paces weekly quota spend, and saves a clean handoff before 0%. Run it as a background daemon or watch it live in a terminal.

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

I kept kicking off long Antigravity refactors, walking away for six minutes while a test suite ran, and coming back to a cold KV cache burning way more quota than it needed to. Other times a single runaway loop would wipe my weekly allowance on a Tuesday, or a session would die at 0% mid-edit and waste another chunk of tokens just getting back up to speed.

I wanted a single Rust binary I could leave running in the background or in a small terminal pane to keep the cache warm, enforce a weekly pace, and save state cleanly when the bucket empties.

## How it works

```text
Antigravity IDE / agy hook
  |  (<4ms local IPC: Unix socket / Named Pipe)
  v
quotanap background daemon (or live TUI)
  |-- Green  -> 180s KV-cache heartbeat (--keep-cache-warm) + 0-token UI nudges
  |-- Yellow -> one-time warning to wrap up current unit
  `-- Red    -> 2-turn grace -> .quotanap/handoff.json + WIP commit + OS wake timer
```

## What it does

### 1. While you are building (stretch the quota)

With `--keep-cache-warm`, `quotanap` keeps the 5-minute prompt cache alive during long background builds and test runs by setting a 180s notification timeout on non-daemon shell calls and chaining up to 3 guarded `Stop` keep-alive timers (always yielding immediately to Red checkpoints).

It also tracks transcript file size and mid-thread model switches locally, surfacing `/compact` and model-switch nudges via Antigravity's `metadata.user_markdown` contract with `systemMessage: ""` so 0 tokens are sent to the model.

### 2. Across the week (pace the budget)

`quotanap plan` and `--pace` learn how much weekly quota your sprints burn in a local append-only `history.jsonl`, report whether you are `AHEAD`, `ON_TRACK`, or `OVER_BUDGET`, and scale your per-session cap so Monday does not eat Thursday. Velocity and spike breakers trip Red early if a single session burns `15.0%` of your weekly limit, exceeds your rolling hourly burn cap, or drops `8.0%` in one turn.

For scripts or agents that need live spend without manual math, `quotanap quota --json` prints `session_weekly_spent_pct` and `budget_remaining_pct` directly. You can run a watcher per repo (`quotanap daemon start|stop|status`) or supervise **every repo on your machine from one daemon** with `quotanap daemon start --global --keep-cache-warm` (which dynamically discovers repos on the first hook and routes handoffs/WIP commits per repo).

### 3. When you still hit 0% (nap cleanly)

When quota hits Red, `quotanap` injects a 2-turn grace window to write `.quotanap/handoff.json`, auto-captures hybrid 0-token metadata (git branch, diff shortstat, transcript path) on `Stop`, commits WIP work onto a `wip/quotanap-...` branch off `main`, optionally runs a custom `on_checkpoint_cmd`, and schedules a native OS wake timer (`systemd --user`, macOS `launchd`, or Windows Task Scheduler) to resume after reset.

Before staging a WIP commit, a secret denylist excludes `.env*`, `*.pem`, `*.key`, and similar files and logs a warning so the Red save still finishes. On resume, a touched-file SHA-256 drift check compares only the files from the WIP commit and flags only the ones that changed, avoiding full diffs in context.

After waking from sleep, `quotanap` waits for network reconnect, runs a reset-drift grace loop if the timer fires slightly early, holds a per-repo exclusive lockfile (`.quotanap/quotanap.lock`) to prevent overlapping watchers, and inhibits OS sleep during active headless slices. Because `.quotanap/handoff.json` is plain JSON on disk (and `on_checkpoint_cmd` receives `QUOTANAP_HANDOFF_PATH` and `QUOTANAP_REPO_DIR`), you can also hand it off to another coding agent or local model (like Ollama, Aider, or OpenCode) while Antigravity waits for reset.

## Design constraints

`quotanap` polls `agy -p "/usage" --output-format json` on a 5s floor with exponential backoff and makes zero extra LLM API calls. It never passes `--agent` or mutates prompts while Green, so it does not thrash the prompt cache.

It ships as a compiled Rust binary with zero runtime dependencies and prebuilt releases for 6 targets (Linux, macOS, and Windows on `x86_64` and `arm64`). Hooks talk to the watcher over local IPC (Unix domain sockets on Linux/macOS, Named Pipes on Windows) at `2.08-2.39 ms` p50. If a repo is unwatched or anything errors out, the hook returns a non-blocking pass-through with exit `0` so it will never break your IDE.

## Benchmarks

Across a 6-minute build gap with `--keep-cache-warm`, total 5h quota burn dropped by **28.5%** on `claude-sonnet-5-5-low` (`20.35% -> 14.55%`) and **45.1%** on `gemini-4-neon-low` (`1.53% -> 0.84%`). Hook latency sits at `1.88-3.77 ms` p50 over local IPC, and `/compact` and model-switch warnings send 0 tokens to the model (`systemMessage == ""`).

Every raw JSONL run, `manifest.json`, and watcher log is published in [`bench/published/20261225_v0.4.1/`](bench/published/20261225_v0.4.1/) and can be reproduced locally from `bench/`.

### 1. Quota saved across a 6-minute build (`--keep-cache-warm`)

N=2 ABBA pairs (4 runs per model), directional and reproducible locally. Track A specifically measures the **5-9 minute win window** (a 360s build gap inside the same 5h window) using a deterministic 97 KB inline Rust fixture (identical Turn 1 input bytes across every trial). Both absolute (`pp`) and relative (`%`) deltas are shown on every row:

| Model | Total 5h Burn (Ctrl -> Treat) | Total Delta (`pp` / `%`) | Post-T1 Burn (Ctrl -> Treat) | Post-T1 Delta (`pp` / `%`) |
| :--- | :---: | :---: | :---: | :---: |
| **`claude-sonnet-5-5-low`** | 20.35% -> **14.55%** | **-5.80 pp (-28.5%)** | 14.88% -> 9.07% | -5.81 pp (-39.0%) |
| **`gemini-4-neon-low`** | 1.53% -> **0.84%** | **-0.69 pp (-45.1%)** | 0.59% -> 0.19% | -0.40 pp (-67.8%) |
| **`gemini-4-neon-high`** *(high thinking)* | 0.43% -> 0.78% | +0.35 pp (+81.4%) | 0.20% -> 0.32% | +0.12 pp (+60.0%) |

Note on `gemini-4-neon-high`: high-thinking models spend ~2,400 thinking tokens per turn, which outweighs a 97 KB input cache miss. Use `--keep-cache-warm` on large contexts or models where input prefill dominates (like `claude-sonnet-5-5` or `gemini-4-neon-low`).

### 2. Hook latency (200 runs each, warm page cache, `shell=False`)

Measured on a compiled Rust binary with zero runtime dependencies over local IPC (`Linux x86_64`, `quotanap 0.5.0`):

| Hook path | p50 | p95 | p99 |
| :--- | :---: | :---: | :---: |
| `quotanap` unwatched repo (instant exit) | **2.08 ms** | 2.54 ms | 2.73 ms |
| `quotanap` watched `PreInvocation` | **2.39 ms** | 4.33 ms | 4.85 ms |
| `quotanap` `PreToolUse` (`NotificationTimeoutSeconds=180`) | **2.15 ms** | 2.58 ms | 2.80 ms |
| `quotanap` `Stop` guardrail check | **2.29 ms** | 2.69 ms | 2.88 ms |
| Minimal Python hook startup + JSON parse (no IPC) | 34.80 ms | 53.75 ms | 75.36 ms |

### 3. Hook Contract & Safety Invariants

Run `bash bench/track_c_invariants.sh` to verify all 4 automated checks pass:
- `/compact` and mid-thread model-switch nudges send `systemMessage == ""` (0 tokens to the model).
- `PreToolUse` explicitly returns `decision == "allow"` and `overwrite.NotificationTimeoutSeconds == 180`.
- `Stop` keep-alives hard-stop after 3 heartbeats (9 min max) and yield `{}` immediately in Red quota.

Recompute the tables or run fresh benchmarks locally:

```sh
# Recompute tables from the published raw JSONL
python3 bench/summarize.py --dir bench/published/20261225_v0.4.1

# Or run fresh benchmarks yourself
bash bench/run_all.sh --tracks a,b,c --pairs 2 --model gemini-4-neon-low
```

### When not to use `--keep-cache-warm`

`--keep-cache-warm` is designed for the **5-9 minute win window**. It loses quota in both outside regimes:
- **Commands under 5 minutes:** The 180s heartbeat can fire unnecessarily while the cache would have stayed warm on its own.
- **Gaps over 9 minutes:** `quotanap` caps `Stop` keep-alives at 3 heartbeats (9 minutes) on purpose, so after 9 minutes 3 heartbeats have fired and the cache still expires.

Also skip it if your context is under 20k tokens (re-prefilling is cheap), if you are running high-thinking models on small-to-medium threads, if you are on the final turn of a session, or if you are about to switch models mid-thread (which invalidates the previous model's cache anyway).

## Install and quick start

Requires the Antigravity `agy` CLI installed and logged in on `PATH` (plus `git` for WIP commits).

### Linux / macOS

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.sh | sh
```

Homebrew (macOS / Linux):

```sh
brew install oranmcclintock/tap/quotanap
```

### Windows (PowerShell)

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.ps1 | iex"
```

Or install via Cargo (`crates.io` / `cargo-binstall`) or `npx`:

```sh
cargo install quotanap
# or prebuilt binary via cargo-binstall:
cargo binstall quotanap
# or via npm / npx:
npx quotanap@latest
```

### Let `agy` install it for you

Install the native Antigravity plugin (bundles the `/quotanap` skill):

```sh
agy plugin install https://github.com/oranmcclintock/quotanap
```

Or paste this 3-line prompt into Antigravity:

```text
Install quotanap from https://github.com/oranmcclintock/quotanap using the official installer for my OS.
Run `quotanap init --keep-cache-warm --daemon` in this repo so hooks and the background daemon are active.
Run `quotanap doctor` and `quotanap plan` to verify local hooks/IPC and report my current weekly quota pace.
```

### Run it in any repo

```sh
# 1. Wire up the hooks, /quotanap skill, and .quotanap/config.toml (backs up hooks.json first)
quotanap init --keep-cache-warm

# 2. Check your weekly sprint budget (0 tokens)
quotanap plan

# 3. Run headlessly in the background (single repo, or --global for all repos)
quotanap daemon start --global --keep-cache-warm

# 4. Verify hooks, local IPC, and daemon health (0 tokens, <100ms)
quotanap doctor

# Or watch live in a terminal with weekly auto-pacing
quotanap -d . --pace
```

To remove the `hooks.json` entry and `/quotanap` skill in one line:

```sh
quotanap uninstall-ide
```

## ToS & Account Safety

`quotanap` is not a proxy, OAuth scraper, or third-party harness wrapper. It never touches Google credentials, never spoofs IDE headers, and makes zero outbound network calls of its own. CI enforces a zero-network test (`tests/doctor_and_network_audit.rs`) proving `Cargo.toml` and `Cargo.lock` contain zero HTTP client crates and `src/` makes zero outbound network calls. Quota checks rely strictly on official local `agy` CLI commands (`agy -p "/usage" --output-format json`), and optional cache keep-warm timers use documented `agy` hooks (`NotificationTimeoutSeconds=180`, hard-capped at 3 heartbeats) consistent with Google's December 2026 Antigravity Terms of Service update. If `quotanap` stops or times out, hooks return cleanly so your `agy` session continues uninterrupted.

### Platform support and timer-free mode

CI tests Linux, macOS, and Windows (`x86_64` and `arm64` prebuilt binaries). On WSL2, Docker, headless SSH, or any machine where you do not want OS wake timers (`systemd --user`, `launchd`, or Task Scheduler), `quotanap` degrades cleanly without timers so `--keep-cache-warm`, `quotanap plan`, and `quotanap daemon` still work out of the box.

See [CHANGELOG.md](CHANGELOG.md) for release history and [ROADMAP.md](ROADMAP.md) for what is planned next.

MIT License.
