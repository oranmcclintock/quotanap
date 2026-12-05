---
name: quotanap
description: >-
  Resume, checkpoint, or launch quota-aware autonomous work with quotanap. Use when typing
  /quotanap in Antigravity IDE/App/CLI to hydrate .quotanap/handoff.json after a quota reset,
  checkpoint the current session before quota runs out, or hand off a long task to quotanap.
---

# `/quotanap` — Quota-Aware Checkpoint & Resume

Use this skill when the user invokes `/quotanap` in Antigravity IDE, Antigravity App, or `agy` CLI.

## Behavior by Invocation

### 1. `/quotanap` (no arguments) — Hydrate & Resume
1. Check if `.quotanap/handoff.json` (or `handoff.json`) exists in the current workspace.
2. Run `quotanap quota --json` to verify current quota headroom.
3. **If a handoff file exists and `completed` is `false`:**
   - Read the handoff (`goal`, `current_phase`, `completed_steps`, `working_set`, `next_action`, `blockers`).
   - Summarize where the previous session left off in 2–3 lines and immediately continue executing `next_action` using `working_set` without re-searching the entire repo.
4. **If no handoff file exists:**
   - Report the live `quotanap quota --json` status and ask what task the user wants to start or checkpoint.

### 2. `/quotanap checkpoint` — Save Current Session State
1. Write a valid v1 `.quotanap/handoff.json` in the workspace root capturing:
   - `version`: `1`
   - `task_id`: concise slug for the task
   - `goal`: the overall objective
   - `current_phase`: current milestone
   - `completed_steps`: verified work already finished
   - `working_set`: exact file paths currently modified or relevant
   - `next_action`: concrete first step for the next session
   - `blockers`: any unresolved errors or open questions
   - `completed`: `false`
   - `updated_at`: current UTC RFC3339 timestamp
2. If in a git repository and on a non-main branch (or after creating `wip/quotanap-<task_id>`), stage and commit a WIP checkpoint so changes are safe.
3. Confirm the checkpoint path and tell the user they can resume later with `/quotanap` in the IDE or `quotanap -d <workspace>` from the terminal.

### 3. `/quotanap <task description>` — Delegate to Headless `quotanap`
- If the user wants the task to run autonomously in the background across 5-hour quota resets (even if the IDE is closed), run:
  ```bash
  quotanap "<task description>" -d "<workspace>"
  ```
- Otherwise, initialize `.quotanap/handoff.json` and work on the task directly in the IDE while the `quotanap` `PreInvocation` hook protects remaining quota.
