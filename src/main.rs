use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};

use quotanap::config::{
    BurnPolicyConfig, CliOverrides, RunnerPolicyConfig, default_config_toml, load_config,
    repo_config_path,
};
use quotanap::git;
use quotanap::hook::{
    backup_hooks_file_if_needed, default_gemini_config_dir, install_ide_in_dir, is_managed_env,
    run_hook_sync, uninstall_ide_in_dir,
};
use quotanap::ipc::{self, ControlAction, HookEventKind, IpcRequest};
use quotanap::planner::{
    PaceStatus, compute_weekly_plan, default_history_path, load_sprint_history,
};
use quotanap::quota::{
    QuotaDecision, QuotaThresholds, QuotaZone, UsageRetryPolicy, decide_quota, fetch_usage,
    fetch_usage_with_retry, model_to_group_name, wait_for_network_ready,
};
use quotanap::runner::{RunConfig, WorkerOutcome, run_supervised_turn};
use quotanap::schema::{HandoffState, SupervisorOutcome};
use quotanap::telemetry::BurnTracker;
use quotanap::tui;
use quotanap::wake::{self, BurnPolicyCliOverrides, ResolvedWakeBackend, WakeBackend};
use quotanap::watcher::{WatcherConfig, evaluate_group_runtime_policy, spawn_watcher};

const DEFAULT_HANDOFF_REL: &str = ".quotanap/handoff.json";
const EMBEDDED_SKILL_MD: &str = include_str!("../skills/quotanap/SKILL.md");

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum WakeBackendArg {
    Auto,
    Systemd,
    Launchd,
    Windows,
}

impl From<WakeBackendArg> for WakeBackend {
    fn from(val: WakeBackendArg) -> Self {
        match val {
            WakeBackendArg::Auto => WakeBackend::Auto,
            WakeBackendArg::Systemd => WakeBackend::Systemd,
            WakeBackendArg::Launchd => WakeBackend::Launchd,
            WakeBackendArg::Windows => WakeBackend::WindowsTaskScheduler,
        }
    }
}

fn resolve_wake_target<'a>(
    wake_backend: Option<WakeBackendArg>,
    wake_dir: Option<&'a Path>,
    systemd_dir: Option<&'a Path>,
) -> (ResolvedWakeBackend, Option<&'a Path>) {
    if let Some(backend) = wake_backend {
        (
            WakeBackend::from(backend).resolve(),
            wake_dir.or(systemd_dir),
        )
    } else if systemd_dir.is_some() && wake_dir.is_none() {
        (ResolvedWakeBackend::Systemd, systemd_dir)
    } else {
        (WakeBackend::Auto.resolve(), wake_dir.or(systemd_dir))
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "quotanap",
    version,
    about = "Quota-aware checkpoint-and-sleep supervisor for Antigravity CLI (agy)",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Start a task directly: `quotanap "Refactor parser" -d /path/to/repo`
    prompt: Option<String>,

    /// Target repository directory (defaults to current directory)
    #[arg(short = 'd', long = "dir", default_value = ".")]
    dir: PathBuf,

    /// Watch all git repositories dynamically via a single global watcher socket
    #[arg(long)]
    global: bool,

    /// Resume an existing .quotanap/handoff.json session headlessly
    #[arg(long)]
    resume: bool,

    /// Emit plain-text scrolling telemetry logs instead of the interactive TUI
    #[arg(long)]
    plain: bool,

    /// Background quota poll interval in seconds when watching a repository
    #[arg(long, default_value_t = 30)]
    poll_secs: u64,

    /// Yellow warning quota threshold fraction (0.0..=1.0)
    #[arg(long, allow_hyphen_values = true)]
    yellow: Option<f64>,

    /// Red checkpoint quota threshold fraction (0.0..=1.0)
    #[arg(long, allow_hyphen_values = true)]
    red: Option<f64>,

    /// Extra buffer seconds added after quota reset time
    #[arg(long, allow_hyphen_values = true)]
    resume_buffer_secs: Option<i64>,

    /// Maximum weekly quota percentage a single session may burn before tripping Red (default: 15.0)
    #[arg(long, allow_hyphen_values = true)]
    max_session_weekly_pct: Option<f64>,

    /// Maximum rolling quota burn rate in %/hr before tripping Red (default: 75.0; carbon override: 45.0)
    #[arg(long, allow_hyphen_values = true)]
    max_burn_rate: Option<f64>,

    /// Minimum elapsed sample window in seconds before the burn-velocity breaker can trip (default: 120)
    #[arg(long)]
    min_burn_window_secs: Option<u64>,

    /// Maximum single-turn quota drop percentage before tripping Red (default: 8.0)
    #[arg(long, allow_hyphen_values = true)]
    max_turn_pct: Option<f64>,

    /// Multiplier applied to last-turn drop for dynamic Red floor lookahead (default: 2.5)
    #[arg(long, allow_hyphen_values = true)]
    spike_runway_multiplier: Option<f64>,

    /// Auto-pace session weekly cap from remaining weekly quota and planned sprints
    #[arg(long)]
    pace: bool,

    /// Planned number of sprints per week for pacing calculations (1..=28)
    #[arg(long)]
    sprints_per_week: Option<u32>,

    /// Grace turns allowed in Red zone before hard termination
    #[arg(long, default_value_t = 2)]
    red_grace_turns: u32,

    /// Override runtime directory for watcher local IPC sockets
    #[arg(long)]
    runtime_dir: Option<PathBuf>,

    /// Override desktop notification binary path (defaults to native OS notifications)
    #[arg(long)]
    notify_bin: Option<String>,

    /// Override systemd user unit directory (implies systemd wake backend unless --wake-backend is set)
    #[arg(long)]
    systemd_dir: Option<PathBuf>,

    /// Override wake scheduler manifest/unit output directory
    #[arg(long)]
    wake_dir: Option<PathBuf>,

    /// Select wake scheduler backend (auto, systemd, launchd, windows)
    #[arg(long, value_enum)]
    wake_backend: Option<WakeBackendArg>,

    /// Run only a single slice instead of looping until done or quota exhausted
    #[arg(long)]
    once: bool,

    /// Do not schedule a persistent wake timer/task when quota is exhausted
    #[arg(long)]
    no_schedule: bool,

    /// Model to run
    #[arg(long, default_value = "gemini-4-neon-medium")]
    model: String,

    /// Optional fallback model in the other quota group when primary hits red
    #[arg(long)]
    fallback_model: Option<String>,

    /// Preview quota and planned action without spawning agy or modifying git/wake scheduler
    #[arg(long)]
    dry_run: bool,

    /// Keep prompt KV-cache warm during long-running commands via PreToolUse & Stop hooks
    #[arg(long)]
    keep_cache_warm: bool,

    /// Override agy binary path
    #[arg(long, default_value = "agy")]
    agy_bin: String,

    /// Execution mode forwarded to `agy --mode` (accept-edits, auto, plan)
    #[arg(long)]
    mode: Option<String>,

    /// Auto-approve headless agy tool permission requests (default: true)
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
        conflicts_with = "no_skip_permissions"
    )]
    dangerously_skip_permissions: Option<bool>,

    /// Disable `--dangerously-skip-permissions` when invoking headless `agy`
    #[arg(long, conflicts_with = "dangerously_skip_permissions")]
    no_skip_permissions: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Poll agy /usage (0 tokens) and classify Green/Yellow/Red quota runway
    Quota {
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        #[arg(long, default_value = "gemini-4-neon-medium")]
        model: String,
        #[arg(long)]
        fallback_model: Option<String>,
        #[arg(long, default_value_t = 0.20)]
        yellow: f64,
        #[arg(long, default_value_t = 0.08)]
        red: f64,
        #[arg(long, default_value_t = 120)]
        resume_buffer_secs: i64,
        #[arg(long)]
        double_check: bool,
        #[arg(long, default_value = "agy")]
        agy_bin: String,
        #[arg(long)]
        json: bool,
    },

    /// Bootstrap IDE hooks, /quotanap skill, and .quotanap config (or initialize a v1 handoff.json when --task-id/--goal/--next-action are provided)
    Init {
        /// Target repository directory for bootstrap mode (defaults to current directory)
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
        /// Grace turns allowed in Red zone before hard termination (bootstrap mode)
        #[arg(long, default_value_t = 2)]
        red_grace_turns: u32,
        /// Register PreToolUse hook for prompt KV-cache warming (bootstrap mode)
        #[arg(long)]
        keep_cache_warm: bool,
        /// Enable auto_daemon = true in .quotanap/config.toml (bootstrap mode)
        #[arg(long)]
        daemon: bool,
        /// Output path for v1 handoff JSON (legacy mode, defaults to handoff.json)
        #[arg(long)]
        handoff: Option<PathBuf>,
        /// Task identifier (legacy handoff mode)
        #[arg(long)]
        task_id: Option<String>,
        /// Overall task goal (legacy handoff mode)
        #[arg(long)]
        goal: Option<String>,
        /// Next concrete action (legacy handoff mode)
        #[arg(long)]
        next_action: Option<String>,
        /// Current phase (legacy handoff mode, defaults to phase-1)
        #[arg(long)]
        phase: Option<String>,
        /// Working set file paths (legacy handoff mode)
        #[arg(long)]
        working_set: Vec<String>,
    },

    /// Run one or more bounded, quota-gated agy work slices with circuit breaker & git hygiene
    Run(Box<RunArgs>),

    /// Antigravity lifecycle hook (reads JSON on stdin, emits hook JSON on stdout)
    Hook {
        #[arg(long, value_parser = parse_hook_event)]
        event: Option<HookEventKind>,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 0.20)]
        yellow: f64,
        #[arg(long, default_value_t = 0.08)]
        red: f64,
        #[arg(long, default_value_t = 120)]
        resume_buffer_secs: i64,
        #[arg(long, default_value_t = 60)]
        cache_ttl_secs: u64,
        #[arg(long, default_value_t = 2)]
        red_grace_turns: u32,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long, default_value = "agy")]
        agy_bin: String,
        #[arg(long)]
        keep_cache_warm: bool,
    },

    /// Install the global /quotanap skill and lifecycle hooks for Antigravity IDE/App/CLI
    InstallIde {
        /// Skip registering lifecycle hooks in ~/.gemini/config/hooks.json
        #[arg(long)]
        no_hook: bool,
        #[arg(long, default_value_t = 2)]
        red_grace_turns: u32,
        #[arg(long, default_value_t = 60)]
        cache_ttl_secs: u64,
        /// Register PreToolUse hook for prompt KV-cache warming
        #[arg(long)]
        keep_cache_warm: bool,
    },

    /// Remove the global /quotanap skill and lifecycle hooks from ~/.gemini/config
    UninstallIde,

    /// Attach a per-repository background quota watcher and event stream
    Watch(Box<WatchArgs>),

    /// Send a control action (checkpoint, poll, status, detach) to a running repo watcher
    Control {
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        #[arg(value_parser = parse_control_action)]
        action: ControlAction,
    },

    /// Compute a weekly quota pacing plan and sprint budget
    Plan {
        #[arg(short = 'm', long, default_value = "gemini-4-neon-medium")]
        model: String,
        #[arg(long)]
        sprints: Option<u32>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        history_path: Option<PathBuf>,
        #[arg(long, default_value = "agy")]
        agy_bin: String,
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
    },

    /// Manage a detached background repository watcher daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },

    /// Run fast, read-only local health checks (0 tokens)
    Doctor {
        #[arg(long)]
        json: bool,
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        #[arg(long)]
        gemini_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum DaemonAction {
    /// Spawn a detached background watcher for a repository (or globally with --global)
    Start {
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 30)]
        poll_secs: u64,
        #[arg(long)]
        keep_cache_warm: bool,
    },
    /// Stop the running background watcher for a repository (or globally with --global)
    Stop {
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// Query running/stopped status of the background watcher for a repository (or globally with --global)
    Status {
        #[arg(short = 'd', long = "dir", default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
}

fn parse_hook_event(raw: &str) -> Result<HookEventKind, String> {
    raw.parse::<HookEventKind>().map_err(|e| e.to_string())
}

fn parse_control_action(raw: &str) -> Result<ControlAction, String> {
    raw.parse::<ControlAction>().map_err(|e| e.to_string())
}

#[derive(clap::Args, Debug, Clone)]
struct WatchArgs {
    #[arg(short = 'd', long = "dir", default_value = ".")]
    dir: PathBuf,
    #[arg(long)]
    global: bool,
    #[arg(long)]
    plain: bool,
    #[arg(long, default_value_t = 30)]
    poll_secs: u64,
    #[arg(long, allow_hyphen_values = true)]
    yellow: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    red: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    resume_buffer_secs: Option<i64>,
    #[arg(long, allow_hyphen_values = true)]
    max_session_weekly_pct: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    max_burn_rate: Option<f64>,
    #[arg(long)]
    min_burn_window_secs: Option<u64>,
    #[arg(long, allow_hyphen_values = true)]
    max_turn_pct: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    spike_runway_multiplier: Option<f64>,
    #[arg(long)]
    pace: bool,
    #[arg(long)]
    sprints_per_week: Option<u32>,
    #[arg(long, default_value_t = 2)]
    red_grace_turns: u32,
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    #[arg(long)]
    notify_bin: Option<String>,
    #[arg(long, default_value = "agy")]
    agy_bin: String,
    #[arg(long, default_value = "gemini-4-neon-medium")]
    model: String,
    #[arg(long)]
    fallback_model: Option<String>,
    #[arg(long)]
    systemd_dir: Option<PathBuf>,
    #[arg(long)]
    wake_dir: Option<PathBuf>,
    #[arg(long, value_enum)]
    wake_backend: Option<WakeBackendArg>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    keep_cache_warm: bool,
}

#[derive(clap::Args, Debug, Clone)]
struct RunArgs {
    #[arg(long, default_value = "handoff.json")]
    handoff: PathBuf,
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    #[arg(long, default_value = "gemini-4-neon-medium")]
    model: String,
    #[arg(long)]
    fallback_model: Option<String>,
    #[arg(long)]
    mode: Option<String>,
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
        conflicts_with = "no_skip_permissions"
    )]
    dangerously_skip_permissions: Option<bool>,
    #[arg(long, conflicts_with = "dangerously_skip_permissions")]
    no_skip_permissions: bool,
    #[arg(long, allow_hyphen_values = true)]
    yellow: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    red: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    resume_buffer_secs: Option<i64>,
    #[arg(long, allow_hyphen_values = true)]
    max_session_weekly_pct: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    max_burn_rate: Option<f64>,
    #[arg(long)]
    min_burn_window_secs: Option<u64>,
    #[arg(long, allow_hyphen_values = true)]
    max_turn_pct: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    spike_runway_multiplier: Option<f64>,
    #[arg(long)]
    double_check: bool,
    /// Number of exponential-backoff retries after a failed /usage poll (default: 2 => 3 attempts)
    #[arg(long, default_value_t = 2)]
    usage_retries: u32,
    /// Timeout in seconds per /usage poll attempt
    #[arg(long, default_value_t = 20)]
    usage_timeout_secs: u64,
    /// Base backoff delay in milliseconds between /usage poll retries
    #[arg(long, default_value_t = 2000, hide = true)]
    usage_retry_backoff_ms: u64,
    #[arg(long, default_value_t = 3)]
    max_consecutive_errors: u32,
    #[arg(long)]
    max_turn_tokens: Option<u64>,
    #[arg(long, default_value_t = 900)]
    turn_timeout_secs: u64,
    #[arg(long)]
    allow_main: bool,
    /// Schedule a persistent wake timer/task on QUOTA_EXHAUSTED
    #[arg(long = "schedule-wake", alias = "schedule-systemd")]
    schedule_wake: bool,
    /// Override systemd user unit directory (implies systemd wake backend unless --wake-backend is set)
    #[arg(long)]
    systemd_dir: Option<PathBuf>,
    /// Override wake scheduler manifest/unit output directory
    #[arg(long)]
    wake_dir: Option<PathBuf>,
    /// Select wake scheduler backend (auto, systemd, launchd, windows)
    #[arg(long, value_enum)]
    wake_backend: Option<WakeBackendArg>,
    /// Run slices back-to-back until COMPLETED, QUOTA_EXHAUSTED, CIRCUIT_TRIPPED, or max-slices
    #[arg(long = "loop")]
    loop_mode: bool,
    /// Maximum slices per invocation when --loop is enabled (default: 20)
    #[arg(long, default_value_t = 20)]
    max_slices: u32,
    /// Seconds to wait between slices in --loop mode
    #[arg(long, default_value_t = 2)]
    cooldown_secs: u64,
    #[arg(long)]
    dry_run: bool,
    /// Wait for network and agy /usage readiness with exponential backoff before polling
    #[arg(long)]
    wait_for_network: bool,
    #[arg(long, default_value = "agy")]
    agy_bin: String,
}

fn effective_skip_permissions_override(flag: Option<bool>, no_skip: bool) -> Option<bool> {
    if no_skip { Some(false) } else { flag }
}

fn default_run_args(handoff: PathBuf, repo: PathBuf, cli: &Cli) -> RunArgs {
    RunArgs {
        handoff,
        repo,
        model: cli.model.clone(),
        fallback_model: cli.fallback_model.clone(),
        mode: cli.mode.clone(),
        dangerously_skip_permissions: cli.dangerously_skip_permissions,
        no_skip_permissions: cli.no_skip_permissions,
        yellow: cli.yellow,
        red: cli.red,
        resume_buffer_secs: cli.resume_buffer_secs,
        max_session_weekly_pct: cli.max_session_weekly_pct,
        max_burn_rate: cli.max_burn_rate,
        min_burn_window_secs: cli.min_burn_window_secs,
        max_turn_pct: cli.max_turn_pct,
        spike_runway_multiplier: cli.spike_runway_multiplier,
        double_check: false,
        usage_retries: 2,
        usage_timeout_secs: 20,
        usage_retry_backoff_ms: 2000,
        max_consecutive_errors: 3,
        max_turn_tokens: None,
        turn_timeout_secs: 900,
        allow_main: false,
        schedule_wake: !cli.no_schedule,
        systemd_dir: cli.systemd_dir.clone(),
        wake_dir: cli.wake_dir.clone(),
        wake_backend: cli.wake_backend,
        loop_mode: !cli.once,
        max_slices: 20,
        cooldown_secs: 2,
        dry_run: cli.dry_run,
        wait_for_network: false,
        agy_bin: cli.agy_bin.clone(),
    }
}

fn find_existing_handoff(dir: &Path) -> Option<PathBuf> {
    let preferred = dir.join(DEFAULT_HANDOFF_REL);
    if preferred.exists() {
        return Some(preferred);
    }
    let fallback = dir.join("handoff.json");
    if fallback.exists() {
        return Some(fallback);
    }
    None
}

fn run_async<F>(fut: F) -> Result<ExitCode>
where
    F: std::future::Future<Output = Result<ExitCode>>,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(fut)
}

fn execute_hook_sync(event: Option<HookEventKind>, runtime_dir: Option<&Path>) -> ExitCode {
    if is_managed_env() {
        println!("{{}}");
        return ExitCode::SUCCESS;
    }
    let mut bytes = Vec::new();
    if std::io::stdin().read_to_end(&mut bytes).is_err() {
        println!("{{}}");
        return ExitCode::SUCCESS;
    }
    let Ok(raw) = String::from_utf8(bytes) else {
        println!("{{}}");
        return ExitCode::SUCCESS;
    };
    let out = run_hook_sync(&raw, event, runtime_dir);
    match serde_json::to_string(&out) {
        Ok(json) => println!("{json}"),
        Err(_) => println!("{{}}"),
    }
    ExitCode::SUCCESS
}

fn try_parse_hook_fast_path() -> Option<(Option<HookEventKind>, Option<PathBuf>)> {
    try_parse_hook_fast_path_from(std::env::args_os())
}

fn try_parse_hook_fast_path_from<I>(args: I) -> Option<(Option<HookEventKind>, Option<PathBuf>)>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let mut it = args.into_iter();
    let _bin = it.next()?;
    if it.next().as_deref() != Some(std::ffi::OsStr::new("hook")) {
        return None;
    }

    let mut event: Option<HookEventKind> = None;
    let mut runtime_dir: Option<PathBuf> = None;

    while let Some(arg) = it.next() {
        let s = arg.to_str()?;
        if let Some((flag, val_str)) = s.split_once('=') {
            match flag {
                "--event" => {
                    event = Some(val_str.parse::<HookEventKind>().ok()?);
                }
                "--runtime-dir" => {
                    runtime_dir = Some(PathBuf::from(val_str));
                }
                "--yellow" | "--red" => {
                    let _ = val_str.parse::<f64>().ok()?;
                }
                "--resume-buffer-secs" => {
                    let _ = val_str.parse::<i64>().ok()?;
                }
                "--cache-ttl-secs" => {
                    let _ = val_str.parse::<u64>().ok()?;
                }
                "--red-grace-turns" => {
                    let _ = val_str.parse::<u32>().ok()?;
                }
                "--cache-dir" | "--agy-bin" => {}
                "--keep-cache-warm" => {
                    let _ = val_str.parse::<bool>().ok()?;
                }
                _ => return None,
            }
            continue;
        }

        match s {
            "--event" => {
                let val = it.next()?;
                let val_str = val.to_str()?;
                event = Some(val_str.parse::<HookEventKind>().ok()?);
            }
            "--runtime-dir" => {
                let val = it.next()?;
                runtime_dir = Some(PathBuf::from(val));
            }
            "--yellow" | "--red" => {
                let val = it.next()?;
                let _ = val.to_str()?.parse::<f64>().ok()?;
            }
            "--resume-buffer-secs" => {
                let val = it.next()?;
                let _ = val.to_str()?.parse::<i64>().ok()?;
            }
            "--cache-ttl-secs" => {
                let val = it.next()?;
                let _ = val.to_str()?.parse::<u64>().ok()?;
            }
            "--red-grace-turns" => {
                let val = it.next()?;
                let _ = val.to_str()?.parse::<u32>().ok()?;
            }
            "--cache-dir" | "--agy-bin" => {
                let _ = it.next()?;
            }
            "--keep-cache-warm" => {}
            _ => return None,
        }
    }

    Some((event, runtime_dir))
}

fn main() -> ExitCode {
    if let Some((event, runtime_dir)) = try_parse_hook_fast_path() {
        return execute_hook_sync(event, runtime_dir.as_deref());
    }

    let cli = Cli::parse();
    if let Some(Commands::Hook {
        event, runtime_dir, ..
    }) = cli.command
    {
        return execute_hook_sync(event, runtime_dir.as_deref());
    }

    match dispatch_sync(cli) {
        Ok(code) => code,
        Err(err) => {
            let outcome = SupervisorOutcome::Failed {
                error: format!("{err:#}"),
                exit_code: Some(1),
            };
            if let Ok(json) = serde_json::to_string(&outcome) {
                println!("{json}");
            } else {
                eprintln!("[quotanap] fatal error: {err:#}");
            }
            ExitCode::from(1)
        }
    }
}

fn dispatch_sync(cli: Cli) -> Result<ExitCode> {
    let command = match cli.command {
        Some(cmd) => cmd,
        None => {
            let target_dir = resolve_absolute_path(&cli.dir)?;
            if let Some(prompt) = cli.prompt.clone() {
                let handoff_path = target_dir.join(DEFAULT_HANDOFF_REL);
                let task_id = git::sanitize_slug(&prompt);
                let state = HandoffState::new(
                    task_id,
                    prompt.clone(),
                    "phase-1".to_string(),
                    prompt,
                    Vec::new(),
                );
                state.save_atomic(&handoff_path)?;
                let run_args = default_run_args(handoff_path, target_dir, &cli);
                return run_async(run_loop(&run_args));
            }
            if cli.resume {
                let Some(existing) = find_existing_handoff(&target_dir) else {
                    anyhow::bail!(
                        "no active handoff found in {} (.quotanap/handoff.json or handoff.json); pass a prompt or run `quotanap init` first",
                        target_dir.display()
                    );
                };
                eprintln!(
                    "[quotanap] resuming existing handoff: {}",
                    existing.display()
                );
                let run_args = default_run_args(existing, target_dir, &cli);
                return run_async(run_loop(&run_args));
            }
            let watch_args = WatchArgs {
                dir: target_dir,
                global: cli.global,
                plain: cli.plain,
                poll_secs: cli.poll_secs,
                yellow: cli.yellow,
                red: cli.red,
                resume_buffer_secs: cli.resume_buffer_secs,
                max_session_weekly_pct: cli.max_session_weekly_pct,
                max_burn_rate: cli.max_burn_rate,
                min_burn_window_secs: cli.min_burn_window_secs,
                max_turn_pct: cli.max_turn_pct,
                spike_runway_multiplier: cli.spike_runway_multiplier,
                pace: cli.pace,
                sprints_per_week: cli.sprints_per_week,
                red_grace_turns: cli.red_grace_turns,
                runtime_dir: cli.runtime_dir,
                notify_bin: cli.notify_bin,
                agy_bin: cli.agy_bin,
                model: cli.model,
                fallback_model: cli.fallback_model,
                systemd_dir: cli.systemd_dir,
                wake_dir: cli.wake_dir,
                wake_backend: cli.wake_backend,
                dry_run: cli.dry_run,
                keep_cache_warm: cli.keep_cache_warm,
            };
            return run_async(run_watch_command(watch_args));
        }
    };

    match command {
        Commands::Quota {
            dir,
            runtime_dir,
            model,
            fallback_model,
            yellow,
            red,
            resume_buffer_secs,
            double_check,
            agy_bin,
            json,
        } => run_async(run_quota_command(
            dir,
            runtime_dir,
            model,
            fallback_model,
            yellow,
            red,
            resume_buffer_secs,
            double_check,
            agy_bin,
            json,
        )),

        Commands::Init {
            dir,
            red_grace_turns,
            keep_cache_warm,
            daemon,
            handoff,
            task_id,
            goal,
            next_action,
            phase,
            working_set,
        } => run_init_command(
            dir,
            red_grace_turns,
            keep_cache_warm,
            daemon,
            handoff,
            task_id,
            goal,
            next_action,
            phase,
            working_set,
        ),

        Commands::Run(args) => run_async(run_loop(&args)),

        Commands::Hook {
            event, runtime_dir, ..
        } => Ok(execute_hook_sync(event, runtime_dir.as_deref())),

        Commands::InstallIde {
            no_hook,
            red_grace_turns,
            cache_ttl_secs,
            keep_cache_warm,
        } => {
            let config_dir = default_gemini_config_dir()?;
            let repo_skill = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("skills")
                .join("quotanap");
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "quotanap".to_string());

            let (skill_path, hooks_path) = if repo_skill.exists() {
                install_ide_in_dir(
                    &config_dir,
                    Some(&repo_skill),
                    &exe,
                    !no_hook,
                    red_grace_turns,
                    cache_ttl_secs,
                    keep_cache_warm,
                )?
            } else {
                let dst_dir = install_embedded_skill(&config_dir)?;
                let (_, hooks) = install_ide_in_dir(
                    &config_dir,
                    None,
                    &exe,
                    !no_hook,
                    red_grace_turns,
                    cache_ttl_secs,
                    keep_cache_warm,
                )?;
                (Some(dst_dir), hooks)
            };

            if let Some(sp) = skill_path {
                println!("Installed /quotanap skill: {}", sp.display());
            }
            if let Some(hp) = hooks_path {
                println!(
                    "Registered lifecycle hooks (PreInvocation, PostToolUse, PostInvocation, Stop) in: {} (grace={red_grace_turns})",
                    hp.display()
                );
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::UninstallIde => {
            let config_dir = default_gemini_config_dir()?;
            let (rm_skill, rm_hook) = uninstall_ide_in_dir(&config_dir)?;
            println!("Uninstall complete: skill_removed={rm_skill}, hook_removed={rm_hook}");
            Ok(ExitCode::SUCCESS)
        }

        Commands::Watch(args) => run_async(run_watch_command(*args)),

        Commands::Control {
            dir,
            global,
            runtime_dir,
            action,
        } => run_control_command(dir, global, runtime_dir, action),

        Commands::Plan {
            model,
            sprints,
            json,
            history_path,
            agy_bin,
            dir,
        } => run_async(run_plan_command(
            model,
            sprints,
            json,
            history_path,
            agy_bin,
            dir,
        )),

        Commands::Daemon { action } => run_daemon_command(action),

        Commands::Doctor {
            json,
            dir,
            global,
            runtime_dir,
            gemini_dir,
        } => {
            let report = quotanap::doctor::run_doctor(&quotanap::doctor::DoctorOptions {
                dir,
                global,
                runtime_dir,
                gemini_dir,
                agy_bin_override: None,
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", quotanap::doctor::format_doctor_report(&report));
            }
            Ok(if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

fn run_daemon_command(action: DaemonAction) -> Result<ExitCode> {
    match action {
        DaemonAction::Start {
            dir,
            global,
            runtime_dir,
            poll_secs,
            keep_cache_warm,
        } => {
            let repo_root = resolve_absolute_path(&dir)?;
            let rt_dir = ipc::resolve_runtime_dir(runtime_dir.as_deref());
            let sock_path = if global {
                ipc::global_watch_socket_path(&rt_dir)
            } else {
                ipc::watch_socket_path(&rt_dir, &repo_root)
            };
            let target_label = if global {
                "GLOBAL".to_string()
            } else {
                repo_root.display().to_string()
            };
            if ipc::connect_sync(&sock_path).is_ok() {
                println!(
                    "quotanap daemon already running for {} (socket: {})",
                    target_label,
                    sock_path.display()
                );
                return Ok(ExitCode::SUCCESS);
            }
            let lock_result = if global {
                quotanap::lock::RepoLockGuard::try_acquire_at(&rt_dir.join("watch-global.lock"))?
            } else {
                quotanap::lock::RepoLockGuard::try_acquire(&repo_root)?
            };
            match lock_result {
                None => {
                    println!(
                        "quotanap daemon or slice already active for {} (lockfile held)",
                        target_label
                    );
                    return Ok(ExitCode::SUCCESS);
                }
                Some(guard) => drop(guard),
            }

            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("quotanap"));
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("watch").arg("--plain");
            if global {
                cmd.arg("--global");
            } else {
                cmd.arg("-d").arg(&repo_root);
            }
            cmd.arg("--poll-secs")
                .arg(poll_secs.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(rt) = runtime_dir {
                cmd.arg("--runtime-dir").arg(rt);
            }
            if keep_cache_warm {
                cmd.arg("--keep-cache-warm");
            }
            let child = cmd.spawn()?;
            println!(
                "Started quotanap daemon (pid={}) for {}",
                child.id(),
                target_label
            );
            Ok(ExitCode::SUCCESS)
        }
        DaemonAction::Stop {
            dir,
            global,
            runtime_dir,
        } => run_control_command(dir, global, runtime_dir, ControlAction::Detach),
        DaemonAction::Status {
            dir,
            global,
            runtime_dir,
        } => {
            let rt_dir = ipc::resolve_runtime_dir(runtime_dir.as_deref());
            let (sock_path, target_label) = if global {
                (ipc::global_watch_socket_path(&rt_dir), "GLOBAL".to_string())
            } else {
                let repo_root = resolve_absolute_path(&dir)?;
                let sock = ipc::watch_socket_path(&rt_dir, &repo_root);
                (sock, repo_root.display().to_string())
            };
            match ipc::query_watcher_sync(
                &sock_path,
                &IpcRequest::Control {
                    action: ControlAction::Status,
                },
                Duration::from_secs(2),
            ) {
                Ok(resp) if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                    println!("running: {target_label}");
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                    Ok(ExitCode::SUCCESS)
                }
                _ => {
                    println!("stopped: {target_label}");
                    Ok(ExitCode::from(1))
                }
            }
        }
    }
}

fn run_control_command(
    dir: PathBuf,
    global: bool,
    runtime_dir: Option<PathBuf>,
    action: ControlAction,
) -> Result<ExitCode> {
    let rt_dir = ipc::resolve_runtime_dir(runtime_dir.as_deref());
    let sock_path = if global {
        ipc::global_watch_socket_path(&rt_dir)
    } else {
        let repo_root = resolve_absolute_path(&dir)?;
        ipc::watch_socket_path(&rt_dir, &repo_root)
    };
    let resp = ipc::query_watcher_sync(
        &sock_path,
        &IpcRequest::Control { action },
        Duration::from_secs(2),
    )?;
    println!("{}", serde_json::to_string_pretty(&resp)?);
    if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

async fn run_watch_command(args: WatchArgs) -> Result<ExitCode> {
    let repo_root = resolve_absolute_path(&args.dir)?;
    let mut cfg_resolved = load_config(&repo_root)?;
    let overrides = CliOverrides {
        max_session_weekly_pct: args.max_session_weekly_pct,
        max_burn_rate: args.max_burn_rate,
        min_burn_window_secs: args.min_burn_window_secs,
        max_turn_pct: args.max_turn_pct,
        spike_runway_multiplier: args.spike_runway_multiplier,
        yellow: args.yellow,
        red: args.red,
        resume_buffer_secs: args.resume_buffer_secs,
        sprints_per_week: args.sprints_per_week,
        pace: if args.pace { Some(true) } else { None },
        keep_cache_warm: if args.keep_cache_warm {
            Some(true)
        } else {
            None
        },
        ..Default::default()
    };
    cfg_resolved.apply_cli_overrides(&overrides);
    cfg_resolved.validate()?;

    let cfg = WatcherConfig {
        repo_root,
        runtime_dir: args.runtime_dir,
        agy_bin: args.agy_bin,
        notify_bin: args.notify_bin,
        systemd_dir: args.systemd_dir,
        wake_dir: args.wake_dir,
        wake_backend: args.wake_backend.map(Into::into).unwrap_or_default(),
        poll_secs: args.poll_secs,
        thresholds: cfg_resolved.thresholds,
        burn_policy: cfg_resolved.burn,
        cli_max_burn_rate: args.max_burn_rate,
        cli_max_session_weekly_pct: args.max_session_weekly_pct,
        history_path: None,
        red_grace_turns: args.red_grace_turns,
        model: args.model,
        fallback_model: args.fallback_model,
        on_checkpoint_cmd: cfg_resolved.on_checkpoint_cmd,
        dry_run: args.dry_run,
        keep_cache_warm: cfg_resolved.keep_cache_warm,
        compact_warn_bytes: cfg_resolved.compact_warn_bytes,
        secret_denylist: cfg_resolved.secret_denylist,
        global_mode: args.global,
    };

    let handle = spawn_watcher(cfg).await?;
    tui::run_watch_ui(handle, args.plain).await?;
    Ok(ExitCode::SUCCESS)
}

async fn run_plan_command(
    model: String,
    sprints: Option<u32>,
    json: bool,
    history_path: Option<PathBuf>,
    agy_bin: String,
    dir: PathBuf,
) -> Result<ExitCode> {
    let repo_root = resolve_absolute_path(&dir)?;
    let cfg = load_config(&repo_root)?;
    let planned_sprints = sprints.unwrap_or(cfg.burn.planned_sprints_per_week);

    let usage = fetch_usage_with_retry(&agy_bin, 20, false, UsageRetryPolicy::default()).await?;
    let group_name = model_to_group_name(&model);
    let group = usage
        .groups
        .iter()
        .find(|g| g.name.eq_ignore_ascii_case(group_name))
        .ok_or_else(|| anyhow::anyhow!("quota group '{group_name}' not found in /usage output"))?;
    let weekly = group
        .buckets
        .iter()
        .find(|b| b.window.eq_ignore_ascii_case("weekly"))
        .ok_or_else(|| anyhow::anyhow!("weekly bucket not found for group '{}'", group.name))?;
    let five_h = group
        .buckets
        .iter()
        .find(|b| b.window.eq_ignore_ascii_case("5h"))
        .map(|b| b.remaining_fraction * 100.0);

    let hist_path = history_path.unwrap_or_else(default_history_path);
    let history = load_sprint_history(&hist_path);
    let plan = compute_weekly_plan(
        &group.name,
        weekly.remaining_fraction * 100.0,
        &weekly.reset_time,
        five_h,
        Utc::now(),
        planned_sprints,
        &history,
    );

    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        let status_label = match plan.pace_status {
            PaceStatus::Ahead => "AHEAD",
            PaceStatus::OnTrack => "ON_TRACK",
            PaceStatus::OverBudget => "OVER_BUDGET",
        };
        let reset_days = (plan.hours_until_weekly_reset / 24.0).floor() as u64;
        let reset_rem_hours = plan.hours_until_weekly_reset - (reset_days as f64 * 24.0);
        let cost_source = if plan.history_sample_count > 0 {
            format!("learned from {} sprint(s)", plan.history_sample_count)
        } else {
            format!("default: 100% / {} sprints", plan.planned_sprints_per_week)
        };
        println!("Weekly Quota Plan ({})", plan.group);
        println!(
            "  Weekly Remaining        : {:.1}%",
            plan.weekly_remaining_pct
        );
        println!("  Reset In                : {reset_days}d {reset_rem_hours:.1}h");
        println!(
            "  Pace Status             : {status_label} ({:+.1}% vs {:.1}% expected)",
            plan.pace_delta_pct, plan.expected_remaining_pct
        );
        println!(
            "  Sprint Cost             : {:.1}%/sprint ({cost_source})",
            plan.avg_weekly_pct_per_sprint
        );
        println!(
            "  Est. Sprints Left       : ~{:.1}",
            plan.estimated_sprints_remaining
        );
        println!(
            "  Daily Budget            : {:.1}%/day",
            plan.daily_budget_pct
        );
        println!(
            "  Recommended Session Cap : {:.1}%",
            plan.recommended_session_weekly_pct
        );
    }

    Ok(ExitCode::SUCCESS)
}

fn build_quota_json(
    decision: &QuotaDecision,
    session_weekly_spent_pct: f64,
    max_session_weekly_pct: f64,
) -> Result<serde_json::Value> {
    let mut val = serde_json::to_value(decision)?;
    if let Some(obj) = val.as_object_mut() {
        let remaining = (max_session_weekly_pct - session_weekly_spent_pct).max(0.0);
        obj.insert(
            "session_weekly_spent_pct".to_string(),
            serde_json::json!(session_weekly_spent_pct),
        );
        obj.insert(
            "budget_remaining_pct".to_string(),
            serde_json::json!(remaining),
        );
    }
    Ok(val)
}

#[allow(clippy::too_many_arguments)]
async fn run_quota_command(
    dir: PathBuf,
    runtime_dir: Option<PathBuf>,
    model: String,
    fallback_model: Option<String>,
    yellow: f64,
    red: f64,
    resume_buffer_secs: i64,
    double_check: bool,
    agy_bin: String,
    json: bool,
) -> Result<ExitCode> {
    let thresholds = QuotaThresholds {
        yellow,
        red,
        resume_buffer_secs,
    };
    thresholds.validate()?;
    let usage = fetch_usage(&agy_bin, 20, double_check).await?;
    let decision = decide_quota(
        &usage,
        &model,
        fallback_model.as_deref(),
        thresholds,
        Utc::now(),
    )?;

    if json {
        let repo_root = resolve_absolute_path(&dir).unwrap_or(dir);
        let cfg = load_config(&repo_root).unwrap_or_default();
        let rt_dir = ipc::resolve_runtime_dir(runtime_dir.as_deref());
        let sock_path = ipc::watch_socket_path(&rt_dir, &repo_root);
        let (spent, cap) = match ipc::query_watcher_sync(
            &sock_path,
            &IpcRequest::Control {
                action: ControlAction::Status,
            },
            Duration::from_secs(1),
        ) {
            Ok(resp) if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                let s = resp
                    .get("session_weekly_delta_pct")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let c = resp
                    .get("max_session_weekly_pct")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(cfg.burn.max_session_weekly_pct);
                (s, c)
            }
            _ => (0.0, cfg.burn.max_session_weekly_pct),
        };
        let out = build_quota_json(&decision, spent, cap)?;
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        match &decision {
            QuotaDecision::Proceed { model, evaluation } => {
                println!(
                    "PROCEED | model={model} group=\"{}\" zone={:?} remaining={:.1}% (bucket={})",
                    evaluation.group,
                    evaluation.zone,
                    evaluation.remaining_fraction * 100.0,
                    evaluation.constraining_bucket
                );
            }
            QuotaDecision::Failover {
                from_model,
                to_model,
                fallback_evaluation,
                ..
            } => {
                println!(
                    "FAILOVER | {from_model} -> {to_model} group=\"{}\" zone={:?} remaining={:.1}%",
                    fallback_evaluation.group,
                    fallback_evaluation.zone,
                    fallback_evaluation.remaining_fraction * 100.0
                );
            }
            QuotaDecision::Exhausted { model, evaluation } => {
                println!(
                    "EXHAUSTED | model={model} group=\"{}\" remaining={:.1}% bucket={} resume_at={}",
                    evaluation.group,
                    evaluation.remaining_fraction * 100.0,
                    evaluation.constraining_bucket,
                    evaluation.resume_at.to_rfc3339()
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_loop(args: &RunArgs) -> Result<ExitCode> {
    if args.max_slices == 0 {
        anyhow::bail!("--max-slices must be at least 1");
    }

    let repo_abs = resolve_absolute_path(&args.repo)?;
    let _repo_lock = if !args.dry_run {
        match quotanap::lock::RepoLockGuard::try_acquire(&repo_abs)? {
            Some(guard) => Some(guard),
            None => {
                anyhow::bail!(
                    "repository '{}' is already locked by another quotanap watcher or slice ({})",
                    repo_abs.display(),
                    repo_abs.join(".quotanap/quotanap.lock").display()
                );
            }
        }
    } else {
        None
    };
    let mut cfg_resolved = load_config(&repo_abs)?;
    let skip_perm_override = effective_skip_permissions_override(
        args.dangerously_skip_permissions,
        args.no_skip_permissions,
    );
    let overrides = CliOverrides {
        max_session_weekly_pct: args.max_session_weekly_pct,
        max_burn_rate: args.max_burn_rate,
        min_burn_window_secs: args.min_burn_window_secs,
        max_turn_pct: args.max_turn_pct,
        spike_runway_multiplier: args.spike_runway_multiplier,
        yellow: args.yellow,
        red: args.red,
        resume_buffer_secs: args.resume_buffer_secs,
        dangerously_skip_permissions: skip_perm_override,
        mode: args.mode.clone(),
        ..Default::default()
    };
    cfg_resolved.apply_cli_overrides(&overrides);
    cfg_resolved.validate()?;

    let mut burn_tracker = BurnTracker::new();
    let limit = if args.loop_mode { args.max_slices } else { 1 };

    for slice in 1..=limit {
        let (outcome, exit_code) = run_single_slice_with_policy(
            args,
            &repo_abs,
            cfg_resolved.thresholds,
            &cfg_resolved.burn,
            &cfg_resolved.runner,
            args.max_burn_rate,
            &mut burn_tracker,
        )
        .await?;
        let should_continue = matches!(outcome, SupervisorOutcome::Checkpointed { .. })
            && args.loop_mode
            && !args.dry_run
            && slice < limit;

        if !should_continue {
            if let SupervisorOutcome::Completed { ref handoff, .. } = outcome
                && args.schedule_wake
                && !args.dry_run
            {
                let (backend, wake_dir) = resolve_wake_target(
                    args.wake_backend,
                    args.wake_dir.as_deref(),
                    args.systemd_dir.as_deref(),
                );
                let _ = wake::cleanup_stale_wake_for_repo_in_dir(
                    backend, &repo_abs, None, wake_dir, true,
                )
                .await;
                let _ = wake::cleanup_wake_in_dir(backend, &handoff.task_id, wake_dir).await;
            }
            println!("{}", serde_json::to_string(&outcome)?);
            return Ok(exit_code);
        }

        eprintln!(
            "[quotanap] slice {slice}/{limit} checkpointed; cooling down {}s before next slice",
            args.cooldown_secs
        );
        if args.cooldown_secs > 0 {
            tokio::time::sleep(Duration::from_secs(args.cooldown_secs)).await;
        }
    }

    Ok(ExitCode::SUCCESS)
}

fn resolve_absolute_path(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(abs.canonicalize().unwrap_or(abs))
}

fn is_path_inside_dir(path: &Path, dir: &Path) -> bool {
    let norm_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let norm_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    norm_path.starts_with(&norm_dir)
}

const RESET_DRIFT_GRACE_MAX_SECS: i64 = 180;
const RESET_DRIFT_MAX_RETRIES: u32 = 3;
const RESET_DRIFT_POLL_SLEEP_SECS: u64 = 15;

fn is_within_reset_drift_grace(
    resume_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
) -> bool {
    let delta = (resume_at - now).num_seconds();
    delta > 0 && delta <= RESET_DRIFT_GRACE_MAX_SECS
}

async fn run_single_slice_with_policy(
    args: &RunArgs,
    repo_abs: &Path,
    thresholds: QuotaThresholds,
    burn_policy: &BurnPolicyConfig,
    runner_policy: &RunnerPolicyConfig,
    cli_max_burn_rate: Option<f64>,
    burn_tracker: &mut BurnTracker,
) -> Result<(SupervisorOutcome, ExitCode)> {
    thresholds.validate()?;
    burn_policy.validate()?;
    runner_policy.validate()?;

    let handoff_abs = resolve_absolute_path(&args.handoff)?;
    let initial_handoff = HandoffState::load(&handoff_abs)?;

    if initial_handoff.completed {
        return Ok((
            SupervisorOutcome::Completed {
                handoff: initial_handoff,
                active_model: args.model.clone(),
                usage: Default::default(),
            },
            ExitCode::SUCCESS,
        ));
    }

    let retry_policy = UsageRetryPolicy {
        max_attempts: args.usage_retries.saturating_add(1),
        base_backoff: Duration::from_millis(args.usage_retry_backoff_ms),
        max_backoff: Duration::from_secs(30),
    };
    let mut usage_data = if args.wait_for_network {
        wait_for_network_ready(
            &args.agy_bin,
            Duration::from_secs(120),
            Duration::from_secs(2),
        )
        .await?
    } else {
        fetch_usage_with_retry(
            &args.agy_bin,
            args.usage_timeout_secs,
            args.double_check,
            retry_policy,
        )
        .await?
    };
    let mut now = Utc::now();
    burn_tracker.record_usage(&usage_data, now);

    let primary_group = model_to_group_name(&args.model);
    let mut primary_policy = match evaluate_group_runtime_policy(
        &usage_data,
        primary_group,
        &args.model,
        thresholds,
        burn_policy,
        cli_max_burn_rate,
        burn_tracker,
        now,
    ) {
        Some(p) => p,
        None => {
            let _ = decide_quota(
                &usage_data,
                &args.model,
                args.fallback_model.as_deref(),
                thresholds,
                now,
            )?;
            anyhow::bail!("failed to evaluate quota group '{primary_group}'");
        }
    };

    // Reset-drift grace loop: if quota reset is within 180s, poll briefly before
    // giving up and scheduling another long sleep.
    if !args.dry_run
        && primary_policy.effective_zone == QuotaZone::Red
        && is_within_reset_drift_grace(primary_policy.eval.resume_at, now)
    {
        for attempt in 1..=RESET_DRIFT_MAX_RETRIES {
            eprintln!(
                "[quotanap] reset-drift grace ({attempt}/{RESET_DRIFT_MAX_RETRIES}): reset is within {RESET_DRIFT_GRACE_MAX_SECS}s; sleeping {RESET_DRIFT_POLL_SLEEP_SECS}s and re-polling"
            );
            tokio::time::sleep(Duration::from_secs(RESET_DRIFT_POLL_SLEEP_SECS)).await;
            if let Ok(fresh) = fetch_usage_with_retry(
                &args.agy_bin,
                args.usage_timeout_secs,
                args.double_check,
                retry_policy,
            )
            .await
            {
                now = Utc::now();
                burn_tracker.record_usage(&fresh, now);
                usage_data = fresh;
                if let Some(updated_policy) = evaluate_group_runtime_policy(
                    &usage_data,
                    primary_group,
                    &args.model,
                    thresholds,
                    burn_policy,
                    cli_max_burn_rate,
                    burn_tracker,
                    now,
                ) {
                    primary_policy = updated_policy;
                    if primary_policy.effective_zone != QuotaZone::Red
                        || !is_within_reset_drift_grace(primary_policy.eval.resume_at, now)
                    {
                        break;
                    }
                }
            }
        }
    }

    let (active_model, active_eval) = if primary_policy.effective_zone != QuotaZone::Red {
        (args.model.clone(), primary_policy.eval)
    } else if let Some(ref fb_model) = args.fallback_model
        && model_to_group_name(fb_model) != primary_group
        && let Some(fb_policy) = evaluate_group_runtime_policy(
            &usage_data,
            model_to_group_name(fb_model),
            fb_model,
            thresholds,
            burn_policy,
            cli_max_burn_rate,
            burn_tracker,
            now,
        )
        && fb_policy.effective_zone != QuotaZone::Red
    {
        eprintln!(
            "[quotanap] primary model {} in Red zone; failing over to {} ({:.1}% remaining)",
            args.model,
            fb_model,
            fb_policy.eval.remaining_fraction * 100.0
        );
        (fb_model.clone(), fb_policy.eval)
    } else {
        if let Some(ref reason) = primary_policy.breaker_reason {
            eprintln!("[quotanap] burn-policy breaker tripped: {reason}");
        }
        let evaluation = primary_policy.eval;
        let scheduled_unit = if args.schedule_wake {
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "quotanap".to_string());
            let skip_perm_override = effective_skip_permissions_override(
                args.dangerously_skip_permissions,
                args.no_skip_permissions,
            );
            let resume_cmd = wake::build_resume_cmd_with_overrides(
                &exe,
                &wake::ResumeCmdSpec {
                    handoff: handoff_abs.clone(),
                    repo: repo_abs.to_path_buf(),
                    model: args.model.clone(),
                    fallback_model: args.fallback_model.clone(),
                    mode: runner_policy.mode.clone(),
                    yellow: thresholds.yellow,
                    red: thresholds.red,
                    resume_buffer_secs: thresholds.resume_buffer_secs,
                    double_check: args.double_check,
                    max_consecutive_errors: args.max_consecutive_errors,
                    max_turn_tokens: args.max_turn_tokens,
                    turn_timeout_secs: args.turn_timeout_secs,
                    allow_main: args.allow_main,
                    loop_mode: args.loop_mode,
                    max_slices: args.max_slices,
                    cooldown_secs: args.cooldown_secs,
                    agy_bin: args.agy_bin.clone(),
                },
                &BurnPolicyCliOverrides {
                    max_session_weekly_pct: args.max_session_weekly_pct,
                    max_burn_rate: args.max_burn_rate,
                    min_burn_window_secs: args.min_burn_window_secs,
                    max_turn_pct: args.max_turn_pct,
                    spike_runway_multiplier: args.spike_runway_multiplier,
                    dangerously_skip_permissions: skip_perm_override,
                },
            );
            let (backend, wake_dir) = resolve_wake_target(
                args.wake_backend,
                args.wake_dir.as_deref(),
                args.systemd_dir.as_deref(),
            );
            Some(
                wake::schedule_wake_in_dir(
                    backend,
                    &initial_handoff.task_id,
                    evaluation.resume_at,
                    &resume_cmd,
                    &[],
                    args.dry_run,
                    wake_dir,
                )
                .await?,
            )
        } else {
            None
        };

        return Ok((
            SupervisorOutcome::QuotaExhausted {
                handoff: initial_handoff,
                group: evaluation.group,
                constraining_bucket: evaluation.constraining_bucket,
                remaining_fraction: evaluation.remaining_fraction,
                resume_at: evaluation.resume_at,
                scheduled_unit,
            },
            ExitCode::SUCCESS,
        ));
    };

    let in_git = git::is_git_repo(repo_abs).await;
    if in_git && !args.dry_run {
        let branch =
            git::ensure_safe_branch(repo_abs, &initial_handoff.task_id, args.allow_main).await?;
        eprintln!("[quotanap] git branch active: {branch}");
    }

    if args.dry_run {
        return Ok((
            SupervisorOutcome::Checkpointed {
                handoff: initial_handoff,
                active_model,
                active_group: active_eval.group,
                remaining_fraction: active_eval.remaining_fraction,
                usage: Default::default(),
            },
            ExitCode::SUCCESS,
        ));
    }

    let cfg = RunConfig {
        agy_bin: args.agy_bin.clone(),
        model: active_model.clone(),
        mode: runner_policy.mode.clone(),
        dangerously_skip_permissions: runner_policy.dangerously_skip_permissions,
        repo_dir: repo_abs.to_path_buf(),
        handoff_path: handoff_abs.clone(),
        zone: active_eval.zone,
        max_consecutive_errors: args.max_consecutive_errors,
        max_turn_tokens: args.max_turn_tokens,
        turn_timeout: Duration::from_secs(args.turn_timeout_secs),
    };

    match run_supervised_turn(&cfg, &initial_handoff).await? {
        WorkerOutcome::CircuitTripped { reason, .. } => {
            let stash_ref = if in_git {
                let label = format!(
                    "quotanap-circuit-breaker-{}-{}",
                    git::sanitize_slug(&initial_handoff.task_id),
                    Utc::now().timestamp()
                );
                git::emergency_stash(repo_abs, &label).await?
            } else {
                None
            };

            let mut updated = initial_handoff;
            updated.blockers.push(format!("CIRCUIT_TRIPPED: {reason}"));
            updated.updated_at = Utc::now();
            let _ = updated.save_atomic(&handoff_abs);

            Ok((
                SupervisorOutcome::CircuitTripped {
                    reason,
                    stash_ref,
                    handoff: updated,
                },
                ExitCode::SUCCESS,
            ))
        }

        WorkerOutcome::Finished {
            exit_code,
            conversation_id,
            usage,
        } => {
            if exit_code != 0 {
                return Ok((
                    SupervisorOutcome::Failed {
                        error: format!("agy worker exited with non-zero code {exit_code}"),
                        exit_code: Some(exit_code),
                    },
                    ExitCode::from(1),
                ));
            }

            let mut updated = match HandoffState::load(&handoff_abs) {
                Ok(state) => state,
                Err(parse_err) => {
                    eprintln!(
                        "[quotanap] warning: worker left invalid handoff.json ({parse_err:#}); preserving previous state"
                    );
                    let mut recovered = initial_handoff;
                    recovered.blockers.push(format!(
                        "worker exited without valid handoff.json update: {parse_err}"
                    ));
                    recovered
                }
            };

            if let Some(cid) = conversation_id {
                updated.conversation_id = Some(cid);
            }
            updated.updated_at = Utc::now();
            updated.save_atomic(&handoff_abs)?;

            if in_git {
                let msg = format!(
                    "wip(quotanap): checkpoint {} [{}]",
                    updated.task_id, updated.current_phase
                );
                if let Some(sha) = git::commit_checkpoint(repo_abs, &msg).await? {
                    updated.last_commit_sha = Some(sha);
                    if !is_path_inside_dir(&handoff_abs, repo_abs) {
                        updated.save_atomic(&handoff_abs)?;
                    }
                }
            }

            let outcome = if updated.completed {
                SupervisorOutcome::Completed {
                    handoff: updated,
                    active_model,
                    usage,
                }
            } else {
                SupervisorOutcome::Checkpointed {
                    handoff: updated,
                    active_model,
                    active_group: active_eval.group,
                    remaining_fraction: active_eval.remaining_fraction,
                    usage,
                }
            };

            Ok((outcome, ExitCode::SUCCESS))
        }
    }
}

fn install_embedded_skill(config_dir: &Path) -> Result<PathBuf> {
    let dst_dir = config_dir.join("skills").join("quotanap");
    if let Ok(meta) = fs::symlink_metadata(&dst_dir) {
        if meta.file_type().is_symlink() {
            fs::remove_file(&dst_dir).or_else(|_| fs::remove_dir(&dst_dir))?;
        } else if meta.is_file() {
            fs::remove_file(&dst_dir)?;
        }
    }
    fs::create_dir_all(&dst_dir)?;
    let skill_file = dst_dir.join("SKILL.md");
    if let Ok(meta) = fs::symlink_metadata(&skill_file) {
        if meta.file_type().is_symlink() {
            fs::remove_file(&skill_file).or_else(|_| fs::remove_dir(&skill_file))?;
        } else if meta.is_file() {
            fs::remove_file(&skill_file)?;
        } else if meta.is_dir() {
            fs::remove_dir_all(&skill_file)?;
        }
    }
    fs::write(&skill_file, EMBEDDED_SKILL_MD)?;
    Ok(dst_dir)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitignoreUpdate {
    Created,
    Appended,
    AlreadyPresent,
}

fn ensure_gitignore_entry(gitignore_path: &Path) -> Result<GitignoreUpdate> {
    if !gitignore_path.exists() {
        fs::write(gitignore_path, ".quotanap/\n")?;
        return Ok(GitignoreUpdate::Created);
    }

    let existing = fs::read_to_string(gitignore_path)?;
    let already_ignored = existing
        .lines()
        .any(|line| matches!(line.trim(), ".quotanap/" | ".quotanap"));
    if already_ignored {
        return Ok(GitignoreUpdate::AlreadyPresent);
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(".quotanap/\n");
    fs::write(gitignore_path, updated)?;
    Ok(GitignoreUpdate::Appended)
}

#[allow(clippy::too_many_arguments)]
fn run_init_command(
    dir: PathBuf,
    red_grace_turns: u32,
    keep_cache_warm: bool,
    daemon: bool,
    handoff: Option<PathBuf>,
    task_id: Option<String>,
    goal: Option<String>,
    next_action: Option<String>,
    phase: Option<String>,
    working_set: Vec<String>,
) -> Result<ExitCode> {
    let any_legacy = task_id.is_some()
        || goal.is_some()
        || next_action.is_some()
        || handoff.is_some()
        || phase.is_some()
        || !working_set.is_empty();

    match (task_id, goal, next_action) {
        (Some(tid), Some(g), Some(na)) => {
            let handoff_path = handoff.unwrap_or_else(|| PathBuf::from("handoff.json"));
            let phase_str = phase.unwrap_or_else(|| "phase-1".to_string());
            let state = HandoffState::new(tid, g, phase_str, na, working_set);
            state.save_atomic(&handoff_path)?;
            println!("{}", serde_json::to_string_pretty(&state)?);
            Ok(ExitCode::SUCCESS)
        }
        (None, None, None) if !any_legacy => {
            let repo_root = resolve_absolute_path(&dir)?;
            if !repo_root.is_dir() {
                anyhow::bail!(
                    "target directory does not exist or is not a directory: {}",
                    repo_root.display()
                );
            }

            let config_dir = default_gemini_config_dir()?;
            let backup_path = backup_hooks_file_if_needed(&config_dir)?;
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "quotanap".to_string());
            let (_, hooks_path) = install_ide_in_dir(
                &config_dir,
                None,
                &exe,
                true,
                red_grace_turns,
                60,
                keep_cache_warm,
            )?;

            let global_skill_dir = install_embedded_skill(&config_dir)?;
            let workspace_skill_dir = install_embedded_skill(&repo_root.join(".agents"))?;

            let cfg_path = repo_config_path(&repo_root);
            let cfg_created = if !cfg_path.exists() {
                if let Some(parent) = cfg_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let content = if daemon {
                    default_config_toml().replace("auto_daemon = false", "auto_daemon = true")
                } else {
                    default_config_toml().to_string()
                };
                fs::write(&cfg_path, content)?;
                true
            } else {
                if daemon {
                    let existing = fs::read_to_string(&cfg_path)?;
                    if existing.contains("auto_daemon = false") {
                        fs::write(
                            &cfg_path,
                            existing.replace("auto_daemon = false", "auto_daemon = true"),
                        )?;
                    } else if !existing.contains("auto_daemon = true") {
                        let mut updated = existing;
                        if !updated.is_empty() && !updated.ends_with('\n') {
                            updated.push('\n');
                        }
                        updated.push_str("auto_daemon = true\n");
                        fs::write(&cfg_path, updated)?;
                    }
                }
                false
            };

            let gitignore_path = repo_root.join(".gitignore");
            let gitignore_update = ensure_gitignore_entry(&gitignore_path)?;

            println!(
                "Initialized quotanap for workspace: {}",
                repo_root.display()
            );
            if let Some(bak) = backup_path {
                println!("Backed up existing hooks.json -> {}", bak.display());
            } else if config_dir.join("hooks.json.bak").exists() {
                println!(
                    "Preserved existing backup: {}",
                    config_dir.join("hooks.json.bak").display()
                );
            }
            if let Some(hp) = hooks_path {
                println!(
                    "Merged fail-open hooks (PreInvocation, PostToolUse, PostInvocation, Stop) into: {} (exe={exe}, grace={red_grace_turns})",
                    hp.display()
                );
            }
            println!(
                "Installed global skill: {}",
                global_skill_dir.join("SKILL.md").display()
            );
            println!(
                "Installed workspace skill: {}",
                workspace_skill_dir.join("SKILL.md").display()
            );
            println!(
                "{} config: {}",
                if cfg_created { "Created" } else { "Preserved" },
                cfg_path.display()
            );
            let gi_label = match gitignore_update {
                GitignoreUpdate::Created => "Created",
                GitignoreUpdate::Appended => "Updated",
                GitignoreUpdate::AlreadyPresent => "Preserved",
            };
            println!(
                "{gi_label} .gitignore (.quotanap/): {}",
                gitignore_path.display()
            );

            Ok(ExitCode::SUCCESS)
        }
        (t, g, n) => {
            let mut missing = Vec::new();
            if t.is_none() {
                missing.push("--task-id");
            }
            if g.is_none() {
                missing.push("--goal");
            }
            if n.is_none() {
                missing.push("--next-action");
            }
            anyhow::bail!(
                "legacy handoff init requires --task-id, --goal, and --next-action together (missing: {})",
                missing.join(", ")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::TempDir;

    #[test]
    fn hook_fast_path_parses_events_runtime_dir_and_compat_flags() {
        let args = [
            "quotanap",
            "hook",
            "--event",
            "PreInvocation",
            "--runtime-dir=/tmp/rt",
            "--yellow=0.25",
            "--red",
            "0.05",
            "--resume-buffer-secs=90",
            "--cache-ttl-secs",
            "30",
            "--red-grace-turns=3",
            "--cache-dir",
            "/tmp/cache",
            "--agy-bin=custom-agy",
        ]
        .into_iter()
        .map(OsString::from);

        let parsed = try_parse_hook_fast_path_from(args).unwrap();
        assert_eq!(parsed.0, Some(HookEventKind::PreInvocation));
        assert_eq!(parsed.1, Some(PathBuf::from("/tmp/rt")));

        // Help/version/unknown flags fall back to clap
        for bad in [
            vec!["quotanap", "hook", "--help"],
            vec!["quotanap", "hook", "-h"],
            vec!["quotanap", "hook", "--version"],
            vec!["quotanap", "hook", "--unknown"],
            vec!["quotanap", "hook", "--event", "InvalidEvent"],
            vec!["quotanap", "quota"],
        ] {
            let iter = bad.into_iter().map(OsString::from);
            assert!(try_parse_hook_fast_path_from(iter).is_none());
        }
    }

    #[test]
    fn install_embedded_skill_recovers_from_stale_symlink_and_file() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("cfg");
        let skills_dir = cfg_dir.join("skills");
        fs::create_dir_all(&skills_dir).unwrap();

        let dst = skills_dir.join("quotanap");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("deleted-target"), &dst).unwrap();
            assert!(fs::symlink_metadata(&dst).is_ok());
        }
        #[cfg(not(unix))]
        {
            fs::write(&dst, "stale pre-existing file").unwrap();
        }

        let installed = install_embedded_skill(&cfg_dir).unwrap();
        assert_eq!(installed, dst);
        assert!(installed.is_dir());
        assert!(
            !fs::symlink_metadata(&installed)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(installed.join("SKILL.md").is_file());

        // Also recovers if destination was a regular file
        fs::remove_dir_all(&installed).unwrap();
        fs::write(&installed, "stale file").unwrap();
        let installed2 = install_embedded_skill(&cfg_dir).unwrap();
        assert!(installed2.join("SKILL.md").is_file());
    }

    #[test]
    fn cli_parses_permission_mode_usage_retry_and_systemd_dir_flags() {
        // Positional prompt is not consumed by --dangerously-skip-permissions
        let cli_prompt = Cli::try_parse_from([
            "quotanap",
            "--dangerously-skip-permissions",
            "Refactor parser",
            "--mode",
            "auto",
        ])
        .unwrap();
        assert_eq!(cli_prompt.prompt.as_deref(), Some("Refactor parser"));
        assert_eq!(cli_prompt.dangerously_skip_permissions, Some(true));
        assert!(!cli_prompt.no_skip_permissions);
        assert_eq!(cli_prompt.mode.as_deref(), Some("auto"));
        assert_eq!(cli_prompt.notify_bin, None);

        // --dangerously-skip-permissions=false works cleanly
        let cli_eq_false = Cli::try_parse_from([
            "quotanap",
            "--dangerously-skip-permissions=false",
            "Refactor parser",
        ])
        .unwrap();
        assert_eq!(
            effective_skip_permissions_override(
                cli_eq_false.dangerously_skip_permissions,
                cli_eq_false.no_skip_permissions,
            ),
            Some(false)
        );
        assert_eq!(cli_eq_false.prompt.as_deref(), Some("Refactor parser"));

        // --no-skip-permissions sets override to Some(false) and conflicts with --dangerously-skip-permissions
        let cli_no_skip =
            Cli::try_parse_from(["quotanap", "--no-skip-permissions", "Refactor parser"]).unwrap();
        assert_eq!(
            effective_skip_permissions_override(
                cli_no_skip.dangerously_skip_permissions,
                cli_no_skip.no_skip_permissions,
            ),
            Some(false)
        );
        assert!(
            Cli::try_parse_from([
                "quotanap",
                "--dangerously-skip-permissions",
                "--no-skip-permissions",
            ])
            .is_err()
        );

        // `run` subcommand accepts --dangerously-skip-permissions, --usage-retries, --usage-timeout-secs, --systemd-dir
        let cli_run = Cli::try_parse_from([
            "quotanap",
            "run",
            "--dangerously-skip-permissions",
            "--mode",
            "plan",
            "--usage-retries",
            "4",
            "--usage-timeout-secs",
            "5",
            "--usage-retry-backoff-ms",
            "50",
            "--systemd-dir",
            "/tmp/sd-test",
        ])
        .unwrap();
        match cli_run.command {
            Some(Commands::Run(run_args)) => {
                assert_eq!(run_args.dangerously_skip_permissions, Some(true));
                assert_eq!(run_args.mode.as_deref(), Some("plan"));
                assert_eq!(run_args.usage_retries, 4);
                assert_eq!(run_args.usage_timeout_secs, 5);
                assert_eq!(run_args.usage_retry_backoff_ms, 50);
                assert_eq!(run_args.systemd_dir, Some(PathBuf::from("/tmp/sd-test")));
            }
            other => panic!("expected Run command, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_cross_platform_wake_flags_and_precedence() {
        // `--schedule-wake` and `--schedule-systemd` alias both enable schedule_wake
        let run_wake = Cli::try_parse_from([
            "quotanap",
            "run",
            "--schedule-wake",
            "--wake-backend",
            "launchd",
            "--wake-dir",
            "/tmp/launch-agents",
        ])
        .unwrap();
        match run_wake.command {
            Some(Commands::Run(r)) => {
                assert!(r.schedule_wake);
                assert_eq!(r.wake_backend, Some(WakeBackendArg::Launchd));
                assert_eq!(r.wake_dir, Some(PathBuf::from("/tmp/launch-agents")));
            }
            other => panic!("expected Run, got {other:?}"),
        }

        let run_systemd_alias = Cli::try_parse_from([
            "quotanap",
            "run",
            "--schedule-systemd",
            "--wake-backend",
            "windows",
            "--wake-dir",
            "/tmp/win-tasks",
        ])
        .unwrap();
        match run_systemd_alias.command {
            Some(Commands::Run(r)) => {
                assert!(r.schedule_wake);
                assert_eq!(r.wake_backend, Some(WakeBackendArg::Windows));
                assert_eq!(r.wake_dir, Some(PathBuf::from("/tmp/win-tasks")));
            }
            other => panic!("expected Run, got {other:?}"),
        }

        // `watch` subcommand accepts --wake-backend, --wake-dir, and optional --notify-bin
        let watch_cli = Cli::try_parse_from([
            "quotanap",
            "watch",
            "--wake-backend",
            "systemd",
            "--wake-dir",
            "/tmp/wake",
            "--notify-bin",
            "/usr/bin/mock-notify",
        ])
        .unwrap();
        match watch_cli.command {
            Some(Commands::Watch(w)) => {
                assert_eq!(w.wake_backend, Some(WakeBackendArg::Systemd));
                assert_eq!(w.wake_dir, Some(PathBuf::from("/tmp/wake")));
                assert_eq!(w.notify_bin.as_deref(), Some("/usr/bin/mock-notify"));
            }
            other => panic!("expected Watch, got {other:?}"),
        }

        // Precedence: --systemd-dir alone implies Systemd for 3-OS CI compatibility
        let sd = PathBuf::from("/tmp/sd");
        let wd = PathBuf::from("/tmp/wd");
        assert_eq!(
            resolve_wake_target(None, None, Some(&sd)),
            (ResolvedWakeBackend::Systemd, Some(sd.as_path()))
        );
        assert_eq!(
            resolve_wake_target(Some(WakeBackendArg::Launchd), Some(&wd), Some(&sd)),
            (ResolvedWakeBackend::Launchd, Some(wd.as_path()))
        );
        assert_eq!(
            resolve_wake_target(None, Some(&wd), Some(&sd)),
            (wake::native_wake_backend(), Some(wd.as_path()))
        );
    }

    #[test]
    fn cli_parses_dual_mode_init_and_min_burn_window_secs() {
        let bare = Cli::try_parse_from(["quotanap", "init"]).unwrap();
        match bare.command {
            Some(Commands::Init {
                dir,
                red_grace_turns,
                keep_cache_warm,
                daemon,
                handoff,
                task_id,
                goal,
                next_action,
                phase,
                working_set,
            }) => {
                assert_eq!(dir, PathBuf::from("."));
                assert_eq!(red_grace_turns, 2);
                assert!(!keep_cache_warm);
                assert!(!daemon);
                assert_eq!(handoff, None);
                assert_eq!(task_id, None);
                assert_eq!(goal, None);
                assert_eq!(next_action, None);
                assert_eq!(phase, None);
                assert!(working_set.is_empty());
            }
            other => panic!("expected Init, got {other:?}"),
        }

        let with_dir = Cli::try_parse_from([
            "quotanap",
            "init",
            "-d",
            "/tmp/my-repo",
            "--red-grace-turns",
            "4",
        ])
        .unwrap();
        match with_dir.command {
            Some(Commands::Init {
                dir,
                red_grace_turns,
                ..
            }) => {
                assert_eq!(dir, PathBuf::from("/tmp/my-repo"));
                assert_eq!(red_grace_turns, 4);
            }
            other => panic!("expected Init, got {other:?}"),
        }

        let root_burn =
            Cli::try_parse_from(["quotanap", "--min-burn-window-secs", "15", "-d", "/tmp/r"])
                .unwrap();
        assert_eq!(root_burn.min_burn_window_secs, Some(15));

        let watch_burn =
            Cli::try_parse_from(["quotanap", "watch", "--min-burn-window-secs", "10"]).unwrap();
        match watch_burn.command {
            Some(Commands::Watch(w)) => assert_eq!(w.min_burn_window_secs, Some(10)),
            other => panic!("expected Watch, got {other:?}"),
        }

        let run_burn =
            Cli::try_parse_from(["quotanap", "run", "--min-burn-window-secs", "25"]).unwrap();
        match run_burn.command {
            Some(Commands::Run(r)) => assert_eq!(r.min_burn_window_secs, Some(25)),
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn ensure_gitignore_entry_is_idempotent_and_handles_missing_newline() {
        let tmp = TempDir::new().unwrap();
        let gi = tmp.path().join(".gitignore");

        assert_eq!(
            ensure_gitignore_entry(&gi).unwrap(),
            GitignoreUpdate::Created
        );
        assert_eq!(fs::read_to_string(&gi).unwrap(), ".quotanap/\n");
        assert_eq!(
            ensure_gitignore_entry(&gi).unwrap(),
            GitignoreUpdate::AlreadyPresent
        );
        assert_eq!(fs::read_to_string(&gi).unwrap(), ".quotanap/\n");

        // Existing file without trailing newline gets a clean newline before .quotanap/
        fs::write(&gi, "/target").unwrap();
        assert_eq!(
            ensure_gitignore_entry(&gi).unwrap(),
            GitignoreUpdate::Appended
        );
        assert_eq!(fs::read_to_string(&gi).unwrap(), "/target\n.quotanap/\n");
        assert_eq!(
            ensure_gitignore_entry(&gi).unwrap(),
            GitignoreUpdate::AlreadyPresent
        );

        // Existing ".quotanap" (without trailing slash) is recognized as already present
        fs::write(&gi, "  .quotanap  \n").unwrap();
        assert_eq!(
            ensure_gitignore_entry(&gi).unwrap(),
            GitignoreUpdate::AlreadyPresent
        );
    }

    #[test]
    fn run_init_command_rejects_partial_legacy_flags_and_missing_dir() {
        let tmp = TempDir::new().unwrap();

        let err_partial = run_init_command(
            tmp.path().to_path_buf(),
            2,
            false,
            false,
            None,
            Some("task-1".to_string()),
            None,
            None,
            None,
            Vec::new(),
        )
        .unwrap_err();
        let msg = err_partial.to_string();
        assert!(
            msg.contains("--goal") && msg.contains("--next-action"),
            "{msg}"
        );

        let err_handoff_only = run_init_command(
            tmp.path().to_path_buf(),
            2,
            false,
            false,
            Some(tmp.path().join("handoff.json")),
            None,
            None,
            None,
            None,
            Vec::new(),
        )
        .unwrap_err();
        assert!(err_handoff_only.to_string().contains("--task-id"));

        let missing_dir = tmp.path().join("does-not-exist");
        let err_dir = run_init_command(
            missing_dir,
            2,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
        )
        .unwrap_err();
        assert!(err_dir.to_string().contains("does not exist"));
    }

    #[test]
    fn cli_parses_daemon_subcommands_init_daemon_and_wait_for_network() {
        let start = Cli::try_parse_from([
            "quotanap",
            "daemon",
            "start",
            "-d",
            "/tmp/repo",
            "--poll-secs",
            "15",
            "--keep-cache-warm",
            "--runtime-dir",
            "/tmp/rt",
        ])
        .unwrap();
        match start.command {
            Some(Commands::Daemon {
                action:
                    DaemonAction::Start {
                        dir,
                        global: false,
                        runtime_dir,
                        poll_secs,
                        keep_cache_warm,
                    },
            }) => {
                assert_eq!(dir, PathBuf::from("/tmp/repo"));
                assert_eq!(runtime_dir, Some(PathBuf::from("/tmp/rt")));
                assert_eq!(poll_secs, 15);
                assert!(keep_cache_warm);
            }
            other => panic!("expected Daemon Start, got {other:?}"),
        }

        let stop = Cli::try_parse_from(["quotanap", "daemon", "stop", "-d", "/tmp/repo"]).unwrap();
        assert!(matches!(
            stop.command,
            Some(Commands::Daemon {
                action: DaemonAction::Stop { .. }
            })
        ));

        let status = Cli::try_parse_from(["quotanap", "daemon", "status"]).unwrap();
        assert!(matches!(
            status.command,
            Some(Commands::Daemon {
                action: DaemonAction::Status { .. }
            })
        ));

        let init_daemon = Cli::try_parse_from(["quotanap", "init", "--daemon"]).unwrap();
        match init_daemon.command {
            Some(Commands::Init { daemon, .. }) => assert!(daemon),
            other => panic!("expected Init, got {other:?}"),
        }

        let run_net = Cli::try_parse_from(["quotanap", "run", "--wait-for-network"]).unwrap();
        match run_net.command {
            Some(Commands::Run(r)) => assert!(r.wait_for_network),
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn quota_json_includes_session_budget_delta_fields() {
        let decision = QuotaDecision::Proceed {
            model: "gemini-4-neon-medium".to_string(),
            evaluation: quotanap::quota::GroupEvaluation {
                group: "Gemini Models".to_string(),
                zone: QuotaZone::Green,
                remaining_fraction: 0.75,
                constraining_bucket: "gemini-5h".to_string(),
                constraining_window: "5h".to_string(),
                resume_at: Utc::now(),
            },
        };
        let out = build_quota_json(&decision, 4.5, 15.0).unwrap();
        assert_eq!(out["session_weekly_spent_pct"], 4.5);
        assert_eq!(out["budget_remaining_pct"], 10.5);

        // Clamps negative remaining budget to 0.0
        let over = build_quota_json(&decision, 20.0, 15.0).unwrap();
        assert_eq!(over["session_weekly_spent_pct"], 20.0);
        assert_eq!(over["budget_remaining_pct"], 0.0);
    }

    #[test]
    fn reset_drift_grace_window_bounds() {
        let now = Utc::now();
        assert!(!is_within_reset_drift_grace(now, now));
        assert!(!is_within_reset_drift_grace(
            now - chrono::Duration::seconds(10),
            now
        ));
        assert!(is_within_reset_drift_grace(
            now + chrono::Duration::seconds(1),
            now
        ));
        assert!(is_within_reset_drift_grace(
            now + chrono::Duration::seconds(180),
            now
        ));
        assert!(!is_within_reset_drift_grace(
            now + chrono::Duration::seconds(181),
            now
        ));
    }

    #[cfg(unix)]
    #[test]
    fn install_embedded_skill_replaces_symlinks_without_clobbering_target() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("cfg");
        let skills_root = cfg_dir.join("skills");
        fs::create_dir_all(&skills_root).unwrap();

        // Symlink pointing to an external directory with a sentinel file
        let target_dir = tmp.path().join("external-target");
        fs::create_dir_all(&target_dir).unwrap();
        let sentinel = target_dir.join("keep.txt");
        fs::write(&sentinel, "do-not-delete").unwrap();

        let dst_dir = skills_root.join("quotanap");
        std::os::unix::fs::symlink(&target_dir, &dst_dir).unwrap();

        let installed = install_embedded_skill(&cfg_dir).unwrap();
        assert_eq!(installed, dst_dir);
        assert!(
            !fs::symlink_metadata(&dst_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(dst_dir.join("SKILL.md").is_file());
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "do-not-delete");
    }
}
