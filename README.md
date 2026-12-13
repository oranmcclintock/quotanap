# quotanap

[![CI](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml/badge.svg)](https://github.com/oranmcclintock/quotanap/actions/workflows/ci.yml)

A small Rust CLI + TUI I built to stop Antigravity (`agy` / IDE / App) sessions from hitting 0% quota mid-refactor and losing all their context.

<!-- 15s vhs demo gif goes here:
![quotanap demo](assets/demo.gif)
-->

I got tired of kicking off a long agent run, coming back to a dead session at 0%, and having to re-explain everything. `quotanap` sits in a second terminal watching your repo. Before your 5h or weekly limit runs out (or if a heavy Carbon turn starts burning too fast), it hooks into the IDE, tells the agent to dump its state into `.quotanap/handoff.json`, commits the WIP changes to a branch, and sets an OS timer to resume once quota resets.

## Why it's safe to leave running

- **Fail-open hooks (~3.6ms p95):** Hooks (`PreInvocation`, `PostToolUse`, `PostInvocation`, `Stop`) talk to the watcher over local IPC (Unix domain sockets on Linux/macOS, Named Pipes on Windows). If a repo isn't watched or anything errors out, they immediately return `{}` with exit `0` so they never break your IDE.
- **0-token polling:** Uses `agy -p "/usage" --output-format json` (costs 0 tokens) with a 5s poll floor and exponential backoff on network errors. No extra LLM API calls.
- **Weekly & Carbon burn guards:** Trips Red if a single session burns `15.0%` of your weekly pool (`--max-session-weekly-pct`) even when 5h is still Green. Also tracks rolling burn velocity (`75.0%/hr` default, `45.0%/hr` for Carbon (heavy model), `120s` min sample window) and single-turn spikes (`8.0%` drop, `2.5x` dynamic Red floor) so one massive turn can't wipe the bucket before the 2-turn checkpoint grace window fires.
- **No `--agent` or prompt cache thrashing:** Never passes `--agent` or `systemPrompt.append`, never touches prompts while Green, and only warns once in Yellow.

## Install & quick start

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

You can also run a task headlessly in bounded slices — it auto-commits to `wip/quotanap-<task_id>` and schedules a native wake timer (`systemd --user`, `launchd`, or Windows Task Scheduler) when quota runs out. Headless slices pass `--dangerously-skip-permissions` to `agy` by default so unattended runs don't stall on prompts; pass `--no-skip-permissions` to disable it.

```sh
quotanap "Refactor parser and add edge-case tests" -d /path/to/repo
quotanap --resume -d /path/to/repo
quotanap quota --json
```

## How it works

1. **Watcher + TUI (`quotanap -d <repo>`):** Holds quota state, burn-rate telemetry, and the local IPC server. Hotkeys: `c` (checkpoint now), `p` (poll now), `q` (detach). Use `--plain` for scrolling logs or `quotanap control -d <repo> {checkpoint|poll|status|detach}` from scripts.
2. **IDE hooks (`quotanap hook <event>`):** `quotanap init` backs up `~/.gemini/config/hooks.json` to `hooks.json.bak` and merges the 4 hooks without touching your existing ones.
3. **Config precedence:** built-in defaults -> `~/.config/quotanap/config.toml` (or `%APPDATA%\quotanap\config.toml`) -> `.quotanap/config.toml` -> CLI flags. You can also set an optional `on_checkpoint_cmd` in `.quotanap/config.toml` to run a detached post-checkpoint command or failover hook (receives `QUOTANAP_HANDOFF_PATH` and `QUOTANAP_REPO_DIR`).

## What's next

See [ROADMAP.md](ROADMAP.md) for what's planned for v0.2.0.

## License

MIT — see [LICENSE](LICENSE).
