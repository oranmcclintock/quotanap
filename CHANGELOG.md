# Changelog

All notable changes to `quotanap` are documented in this file.

## [0.5.1] - 2026-12-29

### Added
- `quotanap doctor` (`--json`, `-d`, `--global`): 6-check local health and latency verifier (0 tokens, <100ms).
- Automated CI zero-network proof (`tests/doctor_and_network_audit.rs`) verifying zero HTTP client crates in `Cargo.toml` / `Cargo.lock` and zero raw outbound sockets in `src/`.

## [0.4.1] - 2026-12-25

### Fixed
- Fixed a `PreToolUse` hook bug where pass-through responses returned `{}` instead of `{"decision": "allow"}`, which caused Antigravity to deny `run_command` on unwatched repos, daemon commands, and commands with valid `1..=180` timeouts.

### Added
- Standalone reproducible `bench/` suite covering Track A (paired ABBA live 6-minute KV-cache burn), Track B (200-run hook & IPC latency vs Python baseline), and Track C (deterministic 0-token & safety invariant assertions).
- `crates.io` and `cargo-binstall` packaging metadata in `Cargo.toml`, live Track A/B/C benchmarks and honest break-even guidance in `README.md`, and `assets/demo.tape`.

## [0.4.0] - 2026-12-23

### Added
- Background daemon mode (`quotanap daemon`) with IPC socket control for detached supervision.
- Secret denylist filtering to keep credentials and tokens out of `.quotanap/handoff.json`.
- Git working tree drift detection before resuming a checkpointed session.
- System sleep and wake resilience so timers recover cleanly after laptop suspend.
- Backend trait abstraction to decouple the supervisor from a single CLI runtime.

## [0.3.0] - 2026-12-23

### Added
- KV-cache keep-warm loop to reduce cold-start latency across quota resets.
- Zero-token `/compact` and model-switch nudges before hitting hard quota limits.
- Model-agnostic handoff workflow and updated documentation.

## [0.2.0] - 2026-12-22

### Added
- Weekly sprint planner (`quotanap plan`) with quota budget allocation.
- Session history tracking across runs.
- `--pace` auto-cap mode to throttle usage evenly across a quota window.

## [0.1.1] - 2026-12-17

### Added
- Live Ratatui TUI watcher (`quotanap watch`) with burn-rate guards.
- Project initialization command (`quotanap init`) and cross-platform support (Linux, macOS, Windows).
- `-d`/`--dir` targeting, 3-stage IDE `PreInvocation` hook, and `/quotanap` skill integration.
- Zero-flag prompt and auto-resume UX.

## [0.1.0] - 2026-12-16

### Added
- Initial release of `quotanap`, a quota-aware checkpoint-and-sleep supervisor for Antigravity CLI (`agy`).
