# quotanap

`quotanap` runs Antigravity CLI (`agy`) tasks in bounded slices with pre-flight quota checks, stream monitoring, and git checkpoints. Before starting a turn, it polls `agy -p "/usage" --output-format json` (zero tokens) and evaluates both the `5h` and `weekly` buckets for the target model group. When the primary group drops into the red zone, it can fail over to a fallback model or write a `Persistent=true` systemd user timer under `~/.config/systemd/user/quotanap-resume-<task>.{service,timer}` to resume after the reset window. During a turn, it watches the `stream-json` event stream and terminates the worker (`SIGINT`, then `SIGKILL` after 3 seconds) on repeated tool failures, token caps, or timeouts, stashing uncommitted work if the target directory is a git repository. After a clean turn, it saves `handoff.json` atomically, switches away from `main` or `master` to `wip/quotanap-<task_id>` unless `--allow-main` is set, commits the checkpoint, and prints one JSON `SupervisorOutcome` line to stdout.

## Quick start

Install the binary:

```bash
cargo install --path .
```

Start a task directly (creates `.quotanap/handoff.json`, loops across slices, and schedules a reboot-safe systemd wake timer automatically if quota runs out):

```bash
quotanap "Refactor parser and add edge-case tests" -d /path/to/repo
```

Resume an in-progress task (omit `-d` to use the current directory; prints live quota if no handoff exists):

```bash
quotanap -d /path/to/repo
```

Install the global `/quotanap` skill and `PreInvocation` quota guardrail hook for Antigravity IDE, Antigravity App, and `agy` CLI:

```bash
quotanap install-ide
```

Once installed, any interactive IDE or App workflow gets a cached `PreInvocation` check (60-second local cache, `<5ms` on cache hits): it warns once in the yellow zone, injects a checkpoint-and-stop instruction on the first red-zone turn with a 2-turn grace window to write `.quotanap/handoff.json` and commit, and hard-terminates if execution keeps burning tokens past the grace window. Type `/quotanap` in a fresh IDE chat after quota resets to resume from `.quotanap/handoff.json`. Remove both anytime with `quotanap uninstall-ide`.

Check current quota without spending tokens:

```bash
quotanap quota --json
```

Pass `--once` to stop after a single slice, `--no-schedule` to skip systemd wake timers, or `--fallback-model claude-sonnet-5-5-medium` to fail over to the other quota group instead of sleeping. For scripted pipelines, `quotanap init` and `quotanap run` expose all low-level flags below.

When a looped run reaches `COMPLETED`, `quotanap` disables and removes the systemd timer and service unit for that `task_id`.

## CLI flags

The `quota` and `run` subcommands accept the following options.

| Flag | Default | Subcommand | Description |
| --- | --- | --- | --- |
| `--yellow` | `0.20` | `quota`, `run` | Remaining quota fraction at or below which a model group enters the yellow zone. Must be within `[0.0, 1.0]` and greater than or equal to `--red`. |
| `--red` | `0.08` | `quota`, `run` | Remaining quota fraction below which a model group enters the red zone. Must be within `[0.0, 1.0]` and less than or equal to `--yellow`. |
| `--resume-buffer-secs` | `120` | `quota`, `run` | Extra seconds added after the reported quota reset timestamp when computing `resume_at`. Must be non-negative. |
| `--double-check` | `false` | `quota`, `run` | Polls `/usage` twice and takes the more conservative reading to guard against transient or sentinel timestamps. |
| `--fallback-model` | none | `quota`, `run` | Secondary model to use when the primary model group is in the red zone. |
| `--max-consecutive-errors` | `3` | `run` | Consecutive tool error events allowed before the circuit breaker stops the worker. |
| `--max-turn-tokens` | none | `run` | Maximum total tokens allowed in a single worker turn before the circuit breaker trips. |
| `--turn-timeout-secs` | `900` | `run` | Wall-clock timeout in seconds for a single worker turn. |
| `--max-slices` | `20` | `run` | Maximum slices to execute per invocation when `--loop` is active. Must be at least `1`. |
| `--cooldown-secs` | `2` | `run` | Seconds to sleep between checkpointed slices in `--loop` mode. |
| `--allow-main` | `false` | `run` | Allows running and committing directly on `main` or `master` instead of creating `wip/quotanap-<task_id>`. |
| `--dry-run` | `false` | `run` | Runs quota checks and reports the planned outcome or timer unit name without spawning `agy`, modifying git, or writing systemd units. |

Additional flags: `--handoff` (default `handoff.json`), `--repo` (default `.`), `--model` (default `gemini-4-neon-medium`), `--mode` (default `accept-edits`), `--agy-bin` (default `agy`), `--loop`, `--schedule-systemd`, and `quota --json`.

## Handoff schema

`handoff.json` uses schema version `1`. Both the supervisor and the `agy` worker read and write this file atomically.

| Field | Type | Required | Description |
| --- | --- | --- | --- |
| `version` | integer | yes (defaults to `1`) | Schema version. Must equal `1`. |
| `task_id` | string | yes | Non-empty task identifier used for git branch names and systemd unit names. |
| `goal` | string | yes | Non-empty description of the overall task objective. |
| `current_phase` | string | yes | Current phase label (for example `phase-1`). |
| `completed_steps` | array of strings | no (defaults to `[]`) | Steps already finished across previous slices. |
| `working_set` | array of strings | no (defaults to `[]`) | File paths relevant to the current slice. |
| `next_action` | string | yes when `completed` is `false` | Concrete next step for the worker to execute. |
| `blockers` | array of strings | no (defaults to `[]`) | Recorded blockers or circuit breaker notes. |
| `conversation_id` | string or null | no | Last `agy` conversation identifier captured from the event stream. |
| `last_commit_sha` | string or null | no | Commit SHA produced by the most recent checkpoint commit. |
| `completed` | boolean | no (defaults to `false`) | Set to `true` when the task is done. |
| `updated_at` | RFC 3339 timestamp | no (defaults to now) | UTC timestamp of the last update. |

## Supervisor outcomes

`quotanap run` writes one JSON object to stdout tagged with `"status"` in `SCREAMING_SNAKE_CASE`.

| Status | Exit code | Meaning |
| --- | --- | --- |
| `COMPLETED` | `0` | The task finished (`handoff.completed == true`). Includes `handoff`, `active_model`, and `usage`. |
| `CHECKPOINTED` | `0` | A slice completed without finishing the overall task. Includes `handoff`, `active_model`, `active_group`, `remaining_fraction`, and `usage`. |
| `QUOTA_EXHAUSTED` | `0` | No configured model group has quota above the red threshold. Includes `handoff`, `group`, `constraining_bucket`, `remaining_fraction`, `resume_at`, and optional `scheduled_unit`. |
| `CIRCUIT_TRIPPED` | `0` | The stream monitor aborted the worker due to repeated tool errors, a token cap, or a timeout. Includes `reason`, `handoff`, and optional `stash_ref`. |
| `FAILED` | `1` | An unrecoverable error occurred (invalid flags, missing handoff, or non-zero worker exit). Includes `error` and optional `exit_code`. |
