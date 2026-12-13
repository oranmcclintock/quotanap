---
name: quotanap
description: >-
  Resume, checkpoint, watch, or launch quota-aware autonomous work with quotanap. Use when typing
  /quotanap in Antigravity IDE/App/CLI to hydrate .quotanap/handoff.json after a quota reset,
  checkpoint the current session before quota runs out, or hand off a long task to quotanap.
---

# `/quotanap` — Quota-Aware Checkpoint, Watch & Resume

Use this skill when the user invokes `/quotanap` in Antigravity IDE, Antigravity App, or `agy` CLI.

## Setup & Configuration (`quotanap init`)

- Run `quotanap init` in a repository once (idempotent) to:
  1. Back up `~/.gemini/config/hooks.json` (or `%USERPROFILE%\.gemini\config\hooks.json` on Windows) to `hooks.json.bak` (when present) and merge the 4 non-blocking lifecycle hooks (`PreInvocation`, `PostToolUse`, `PostInvocation`, `Stop`) pointing to the `quotanap` executable without removing unrelated user hooks.
  2. Install this skill to `~/.gemini/config/skills/quotanap/SKILL.md` (or `%USERPROFILE%\.gemini\config\skills\quotanap\SKILL.md` on Windows) and `.agents/skills/quotanap/SKILL.md`.
  3. Create default `.quotanap/config.toml` and add `.quotanap/` to `.gitignore`.
- Legacy compatibility: `quotanap init --task-id <id> --goal <goal> --next-action <step>` creates a standalone v1 handoff file without modifying IDE hooks.
- Config precedence: built-in defaults < `~/.config/quotanap/config.toml` (or `$XDG_CONFIG_HOME/quotanap/config.toml`, `%APPDATA%\quotanap\config.toml`) < `.quotanap/config.toml` < CLI flags.

## Live Watcher, 4-Hook Lifecycle & Guardrails

Start the live per-repository supervisor + TUI with `quotanap -d <workspace>` (or `quotanap watch -d <workspace>`, `--plain` for scrolling logs):

- **4 non-blocking hooks (`PreInvocation`, `PostToolUse`, `PostInvocation`, `Stop`)**: Communicate with the repo watcher over local IPC (Unix domain sockets on Linux/macOS, Named Pipes on Windows). Hooks read cached watcher state and always exit `0` returning `{}` on unwatched repos, IPC errors, malformed stdin, or `QUOTANAP_MANAGED=1`.
- **Event-driven & cache-safe**: `PostInvocation` triggers background `agy /usage` refreshes subject to a 5-second floor and exponential backoff. `quotanap` never passes `--agent` or `systemPrompt.append`, never mutates prompts in Green, warns at most once per conversation in Yellow, and injects a checkpoint instruction once on Red with `--red-grace-turns` (default `2`) before hard-terminating.
- **`POLL_ERR` & stale state**: Failed `agy /usage` polls back off exponentially (`poll_secs * 2^(err-1)`, capped at `900s`) and show `[POLL ERR]` / `[STALE: Xm ago]` in the TUI header without blocking IDE hooks.
- **Weekly-burn & Carbon spike breakers**:
  - Weekly session breaker: trips Red when weekly quota consumed in the session reaches `max_session_weekly_pct = 15.0` (`--max-session-weekly-pct`), even if the 5h bucket is still Green.
  - Burn velocity ceiling: rolling OLS cap `max_burn_rate_pct_per_hr = 75.0` (`--max-burn-rate`), with per-model override `carbon = 45.0` (`45%/hr` default for Carbon models) and a minimum sample window of `120s` before tripping on velocity.
  - Single-turn spike & dynamic Red floor: `max_turn_pct = 8.0` (`--max-turn-pct`) and dynamic floor `max(static_red_pct, last_turn_delta_pct * 2.5)` (`spike_runway_multiplier = 2.5`). Rolling burn state resets automatically when quota refreshes.
- **Watcher controls**: In the TUI press `c` (arm idempotent manual checkpoint), `p` (poll now), or `q` / `Ctrl+C` (detach). From another terminal use `quotanap control -d <workspace> {checkpoint|poll|status|detach}`.

## Behavior by Invocation

### 1. `/quotanap` (no arguments) — Hydrate & Resume
1. Check if `.quotanap/handoff.json` (or `handoff.json`) exists in the current workspace.
2. Run `quotanap quota --json` to verify current quota headroom.
3. **If a handoff file exists and `completed` is `false`:**
   - Read the handoff (`goal`, `current_phase`, `completed_steps`, `working_set`, `next_action`, `blockers`).
   - Summarize where the previous session left off in 2-3 lines and immediately continue executing `next_action` using `working_set` without re-searching the entire repo.
4. **If no handoff file exists:**
   - Report the live `quotanap quota --json` status and ask what task the user wants to start or checkpoint.

### 2. `/quotanap checkpoint` — Save Current Session State
1. Write a valid v1 `.quotanap/handoff.json` in the workspace root capturing:
   - `version`: `1`
   - `task_id`: concise slug for the task
   - `goal`: overall objective
   - `current_phase`: current milestone
   - `completed_steps`: verified work already finished
   - `working_set`: exact file paths currently modified or relevant
   - `next_action`: concrete non-empty first step for the next session (required when `completed` is `false`)
   - `blockers`: any unresolved errors or open questions
   - `conversation_id`: optional current `agy` conversation ID (`null` if unknown)
   - `last_commit_sha`: optional latest WIP commit SHA (`null` if none)
   - `completed`: `false`
   - `updated_at`: current UTC RFC 3339 timestamp
2. If in a git repository and on a non-main branch (or after creating `wip/quotanap-<task_id>`), stage and commit a WIP checkpoint so changes are safe.
3. Confirm the checkpoint path and tell the user they can resume later with `/quotanap` in the IDE, `quotanap --resume -d <workspace>` for headless loop resume, or `quotanap -d <workspace>` to attach the live repo watcher + TUI.

### 3. `/quotanap <task description>` — Delegate to Headless `quotanap`
- If the user wants the task to run autonomously in the background across quota resets (even if the IDE is closed), run:
  ```bash
  quotanap "<task description>" -d "<workspace>"
  ```
  - Headless slices default to `--dangerously-skip-permissions` (`--no-skip-permissions` to disable, `--mode accept-edits`) and retry `/usage` poll timeouts with exponential backoff.
  - On `QUOTA_EXHAUSTED`, `--schedule-wake` (enabled by default unless `--no-schedule`; selectable via `--wake-backend {auto,systemd,launchd,windows}`) installs a persistent resume job via Linux `systemd --user` (`Persistent=true`, `Restart=on-failure`), macOS `launchd` (`StartCalendarInterval`), or Windows Task Scheduler (`<StartWhenAvailable>true</StartWhenAvailable>`) and cleans up stale same-repo resume units.
- Otherwise, initialize `.quotanap/handoff.json` and work on the task directly in the IDE while the live watcher and `quotanap` lifecycle hooks protect remaining quota.
