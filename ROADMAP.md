# Roadmap

Stuff I pushed out of v0.1.0 to get it shipped, planned for v0.2.0:

- Zero-terminal background daemon (`quotanap daemon` or auto-attach on first hook) so initialized repos enforce caps without needing a second terminal open.
- Session budget delta in `quotanap quota --json` (`session_weekly_spent_pct` and `budget_remaining_pct`) so agents can read spend directly without doing manual math.
- Hybrid handoff: auto-capture git branch, diff stat, and transcript path on `Stop` for 0 tokens alongside a short agent summary of decisions and next steps in `.quotanap/handoff.json`.
- Wait-for-network on wake: wait for Wi-Fi to reconnect after opening a laptop lid before firing a resumed slice instead of failing on the first poll.
- Reset-drift grace loop: if the timer wakes up a minute early due to clock skew, poll briefly until quota flips Green instead of sleeping another 5 hours.
- Sleep inhibit during active slices: hold `systemd-inhibit` / `caffeinate` / `SetThreadExecutionState` while a headless slice is mid-turn so the laptop doesn't suspend halfway through an edit.
- Single-instance lockfile: prevent overlapping timers or duplicate watchers from racing on `.quotanap/handoff.json`.
- Backend traits (`QuotaProvider` / `AgentRunner`): split out the `agy`-specific parts so Claude Code or Codex CLI can be plugged in later.
