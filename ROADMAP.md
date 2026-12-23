# Roadmap

## Shipped in v0.4.0

- [x] Zero-terminal background daemon (`quotanap daemon start|stop|status`, plus `auto_daemon = true` and `quotanap init --daemon`) so initialized repos enforce caps without a second terminal open.
- [x] Session budget delta in `quotanap quota --json` (`session_weekly_spent_pct` and `budget_remaining_pct`) so agents can read live spend directly without manual math.
- [x] Pre-commit secret denylist (`.env*`, `*.pem`, `*.key`, etc.) that excludes matched files and logs a warning instead of aborting the Red save.
- [x] Touched-file SHA-256 drift check on resume so only files that actually changed are flagged, with zero full-diff context bloat.
- [x] Hybrid 0-token handoff metadata: auto-captures git branch, diff shortstat, and transcript path on `Stop` alongside the agent summary in `.quotanap/handoff.json`.
- [x] Wait-for-network on wake before firing a resumed slice after opening a laptop lid.
- [x] Reset-drift grace loop so waking up a minute early polls briefly until quota flips Green instead of sleeping another 5 hours.
- [x] OS sleep inhibit (`systemd-inhibit` / `caffeinate` / `SetThreadExecutionState`) while a headless slice is mid-turn.
- [x] Per-repo exclusive lockfile (`.quotanap/quotanap.lock`) to prevent overlapping timers or duplicate watchers from racing on `.quotanap/handoff.json`.
- [x] Backend traits (`QuotaProvider` / `AgentRunner`) splitting out the `agy`-specific parts.

## Next / Ideas

- Claude Code and Codex CLI backend implementations using the `QuotaProvider` and `AgentRunner` traits.
