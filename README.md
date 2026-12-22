# quotanap

[![CI](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml/badge.svg)](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml)

I kept hitting the 5h limit halfway through long multi-agent workflows on Antigravity (`agy` / IDE / App) and losing context or wasting tokens getting everything back up to speed, so I built `quotanap`. It sits in another terminal watching your repo, hooks into the IDE to save a handoff file and commit WIP changes before quota hits 0%, and sets an OS timer to pick back up after reset.

![quotanap demo](assets/demo.gif)

## Why it stays out of your way

- Fast, non-blocking hooks (~3.6ms p95). The five hooks (`PreInvocation`, `PreToolUse`, `PostToolUse`, `PostInvocation`, `Stop`) talk to the watcher over local IPC (Unix domain sockets on Linux/macOS, Named Pipes on Windows). If a repo isn't watched or anything errors out, they immediately return `{}` with exit `0` so they never break your IDE.
- 0-token quota checks. Uses `agy -p "/usage" --output-format json` (costs 0 tokens) with a 5s poll floor and exponential backoff if your network drops. No extra LLM API calls.
- Weekly and Carbon burn guards. Trips Red if one session burns `15.0%` of your weekly limit (`--max-session-weekly-pct`) even when 5h is still Green. Also tracks rolling burn velocity (`75.0%/hr` default, `45.0%/hr` for Carbon (heavy model), `120s` min sample window) and single-turn spikes (`8.0%` drop, `2.5x` dynamic Red floor) so one big turn can't wipe the bucket before the 2-turn checkpoint grace window fires.
- No `--agent` or prompt cache thrashing. Never passes `--agent` or `systemPrompt.append`, leaves prompts untouched while Green, and only warns once in Yellow.
- KV-cache and 0-token burn-reduction guards. Pass `--keep-cache-warm` to keep the 5-minute prompt cache alive during long background commands (sets `NotificationTimeoutSeconds=180` on `run_command` and caps `Stop` keep-alive continuations at 3, always yielding to Red checkpoints). The watcher also tracks transcript size and cache warmth to show a 0-token UI-only `/compact` nudge before a cold re-prefill, and flags mid-thread model switches that can bust the prompt cache.

## Install and quick start

Requires the Antigravity `agy` CLI installed and logged in on `PATH` (plus `git` for WIP commits).

### Linux / macOS

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.sh | sh
```

Or build from source:

```sh
cargo install --git https://github.com/oranmcclintock/quotanap --locked
```

Then wire up the hooks, `/quotanap` skill, and `.quotanap/config.toml` in your repo and start watching:

```sh
quotanap init
quotanap -d /path/to/repo
```

### Windows (PowerShell)

```powershell
irm https://github.com/oranmcclintock/quotanap/releases/latest/download/quotanap-installer.ps1 | iex
```

Or build from source (`cargo install --git https://github.com/oranmcclintock/quotanap --locked`), then:

```powershell
quotanap init
quotanap -d C:\path\to\repo
```

## Headless runs

You can also run a task headlessly in bounded slices. It auto-commits to `wip/quotanap-<task_id>` and schedules a native wake timer (`systemd --user`, `launchd`, or Windows Task Scheduler) when quota runs out. Headless slices pass `--dangerously-skip-permissions` to `agy` by default so unattended runs don't stall on prompts; pass `--no-skip-permissions` to disable it.

```sh
quotanap "Refactor parser and add edge-case tests" -d /path/to/repo
quotanap --resume -d /path/to/repo
quotanap quota --json
quotanap plan
```

## How it works

1. Watcher and TUI (`quotanap -d <repo>`) holds quota state, burn-rate telemetry, weekly pace readout, and the local IPC server. Pass `--pace --sprints-per-week 4` to auto-size each session's weekly cap from your remaining weekly allowance and local sprint history (`history.jsonl`). Hotkeys: `c` (checkpoint now), `p` (poll now), `q` (detach). Use `--plain` for scrolling logs or `quotanap control -d <repo> {checkpoint|poll|status|detach}` from scripts.
2. IDE hooks (`quotanap hook <event>`): `quotanap init` backs up `~/.gemini/config/hooks.json` to `hooks.json.bak` and merges the 5 hooks without touching your existing ones.
3. Config precedence: built-in defaults -> `~/.config/quotanap/config.toml` (or `%APPDATA%\quotanap\config.toml`) -> `.quotanap/config.toml` -> CLI flags. You can also set an optional `on_checkpoint_cmd` in `.quotanap/config.toml` to run a detached custom command or failover hook after a verified Red checkpoint (`QUOTANAP_HANDOFF_PATH` and `QUOTANAP_REPO_DIR` are set in its environment).

## What's next

See [ROADMAP.md](ROADMAP.md) for what's planned for v0.2.0.

## License

MIT. See [LICENSE](LICENSE).
