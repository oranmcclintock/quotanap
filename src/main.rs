use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use clap::{Parser, Subcommand};

use quotanap::git;
use quotanap::hook::{
    HookConfig, PreInvocationInput, default_cache_dir, default_gemini_config_dir,
    install_ide_in_dir, run_pre_invocation_hook, uninstall_ide_in_dir,
};
use quotanap::quota::{QuotaDecision, QuotaThresholds, decide_quota, fetch_usage};
use quotanap::runner::{RunConfig, WorkerOutcome, run_supervised_turn};
use quotanap::schema::{HandoffState, SupervisorOutcome};
use quotanap::wake;

const DEFAULT_HANDOFF_REL: &str = ".quotanap/handoff.json";
const EMBEDDED_SKILL_MD: &str = include_str!("../skills/quotanap/SKILL.md");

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

    /// Run only a single slice instead of looping until done or quota exhausted
    #[arg(long)]
    once: bool,

    /// Do not schedule a persistent systemd user timer when quota is exhausted
    #[arg(long)]
    no_schedule: bool,

    /// Model to run
    #[arg(long, default_value = "gemini-4-neon-medium")]
    model: String,

    /// Optional fallback model in the other quota group when primary hits red
    #[arg(long)]
    fallback_model: Option<String>,

    /// Preview quota and planned action without spawning agy or modifying git/systemd
    #[arg(long)]
    dry_run: bool,

    /// Override agy binary path
    #[arg(long, default_value = "agy")]
    agy_bin: String,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Poll agy /usage (0 tokens) and classify Green/Yellow/Red quota runway
    Quota {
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

    /// Initialize a valid v1 handoff.json file
    Init {
        #[arg(long, default_value = "handoff.json")]
        handoff: PathBuf,
        #[arg(long)]
        task_id: String,
        #[arg(long)]
        goal: String,
        #[arg(long)]
        next_action: String,
        #[arg(long, default_value = "phase-1")]
        phase: String,
        #[arg(long)]
        working_set: Vec<String>,
    },

    /// Run one or more bounded, quota-gated agy work slices with circuit breaker & git hygiene
    Run(Box<RunArgs>),

    /// Antigravity PreInvocation lifecycle hook (reads JSON on stdin, emits hook JSON on stdout)
    Hook {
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
    },

    /// Install the global /quotanap skill and PreInvocation hook for Antigravity IDE/App/CLI
    InstallIde {
        /// Skip registering the PreInvocation hook in ~/.gemini/config/hooks.json
        #[arg(long)]
        no_hook: bool,
        #[arg(long, default_value_t = 2)]
        red_grace_turns: u32,
        #[arg(long, default_value_t = 60)]
        cache_ttl_secs: u64,
    },

    /// Remove the global /quotanap skill and PreInvocation hook from ~/.gemini/config
    UninstallIde,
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
    #[arg(long, default_value = "accept-edits")]
    mode: String,
    #[arg(long, default_value_t = 0.20)]
    yellow: f64,
    #[arg(long, default_value_t = 0.08)]
    red: f64,
    #[arg(long, default_value_t = 120)]
    resume_buffer_secs: i64,
    #[arg(long)]
    double_check: bool,
    #[arg(long, default_value_t = 3)]
    max_consecutive_errors: u32,
    #[arg(long)]
    max_turn_tokens: Option<u64>,
    #[arg(long, default_value_t = 900)]
    turn_timeout_secs: u64,
    #[arg(long)]
    allow_main: bool,
    /// Schedule a reboot-safe Persistent=true systemd user timer on QUOTA_EXHAUSTED
    #[arg(long)]
    schedule_systemd: bool,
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
    #[arg(long, default_value = "agy")]
    agy_bin: String,
}

fn default_run_args(handoff: PathBuf, repo: PathBuf, cli: &Cli) -> RunArgs {
    RunArgs {
        handoff,
        repo,
        model: cli.model.clone(),
        fallback_model: cli.fallback_model.clone(),
        mode: "accept-edits".to_string(),
        yellow: 0.20,
        red: 0.08,
        resume_buffer_secs: 120,
        double_check: false,
        max_consecutive_errors: 3,
        max_turn_tokens: None,
        turn_timeout_secs: 900,
        allow_main: false,
        schedule_systemd: !cli.no_schedule,
        loop_mode: !cli.once,
        max_slices: 20,
        cooldown_secs: 2,
        dry_run: cli.dry_run,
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

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli).await {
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

async fn dispatch(cli: Cli) -> Result<ExitCode> {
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
                return run_loop(&default_run_args(handoff_path, target_dir, &cli)).await;
            }
            if let Some(existing) = find_existing_handoff(&target_dir) {
                eprintln!(
                    "[quotanap] resuming existing handoff: {}",
                    existing.display()
                );
                return run_loop(&default_run_args(existing, target_dir, &cli)).await;
            }
            eprintln!(
                "[quotanap] no active handoff found in {}; showing live quota. Start a task with: quotanap \"your task\" -d {}",
                target_dir.display(),
                target_dir.display()
            );
            Commands::Quota {
                model: cli.model,
                fallback_model: cli.fallback_model,
                yellow: 0.20,
                red: 0.08,
                resume_buffer_secs: 120,
                double_check: false,
                agy_bin: cli.agy_bin,
                json: false,
            }
        }
    };

    match command {
        Commands::Quota {
            model,
            fallback_model,
            yellow,
            red,
            resume_buffer_secs,
            double_check,
            agy_bin,
            json,
        } => {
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
                println!("{}", serde_json::to_string_pretty(&decision)?);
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

        Commands::Init {
            handoff,
            task_id,
            goal,
            next_action,
            phase,
            working_set,
        } => {
            let state = HandoffState::new(task_id, goal, phase, next_action, working_set);
            state.save_atomic(&handoff)?;
            println!("{}", serde_json::to_string_pretty(&state)?);
            Ok(ExitCode::SUCCESS)
        }

        Commands::Run(args) => run_loop(&args).await,

        Commands::Hook {
            yellow,
            red,
            resume_buffer_secs,
            cache_ttl_secs,
            red_grace_turns,
            cache_dir,
            agy_bin,
        } => {
            let mut raw = String::new();
            let _ = std::io::stdin().read_to_string(&mut raw);
            let input: PreInvocationInput = serde_json::from_str(&raw).unwrap_or_default();
            let cfg = HookConfig {
                thresholds: QuotaThresholds {
                    yellow,
                    red,
                    resume_buffer_secs,
                },
                cache_ttl_secs,
                red_grace_turns,
                agy_bin,
                cache_dir: cache_dir.unwrap_or_else(default_cache_dir),
            };
            let out = run_pre_invocation_hook(&input, &cfg).await;
            println!("{}", serde_json::to_string(&out)?);
            Ok(ExitCode::SUCCESS)
        }

        Commands::InstallIde {
            no_hook,
            red_grace_turns,
            cache_ttl_secs,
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
                )?
            } else {
                let dst_dir = config_dir.join("skills").join("quotanap");
                fs::create_dir_all(&dst_dir)?;
                fs::write(dst_dir.join("SKILL.md"), EMBEDDED_SKILL_MD)?;
                let (_, hooks) = install_ide_in_dir(
                    &config_dir,
                    None,
                    &exe,
                    !no_hook,
                    red_grace_turns,
                    cache_ttl_secs,
                )?;
                (Some(dst_dir), hooks)
            };

            if let Some(sp) = skill_path {
                println!("Installed /quotanap skill: {}", sp.display());
            }
            if let Some(hp) = hooks_path {
                println!(
                    "Registered PreInvocation hook in: {} (grace={red_grace_turns}, cache_ttl={cache_ttl_secs}s)",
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
    }
}

async fn run_loop(args: &RunArgs) -> Result<ExitCode> {
    if args.max_slices == 0 {
        anyhow::bail!("--max-slices must be at least 1");
    }

    let limit = if args.loop_mode { args.max_slices } else { 1 };

    for slice in 1..=limit {
        let (outcome, exit_code) = run_single_slice(args).await?;
        let should_continue = matches!(outcome, SupervisorOutcome::Checkpointed { .. })
            && args.loop_mode
            && !args.dry_run
            && slice < limit;

        if !should_continue {
            if let SupervisorOutcome::Completed { ref handoff, .. } = outcome
                && args.schedule_systemd
                && !args.dry_run
            {
                wake::cleanup_systemd(&handoff.task_id).await;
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

async fn run_single_slice(args: &RunArgs) -> Result<(SupervisorOutcome, ExitCode)> {
    let thresholds = QuotaThresholds {
        yellow: args.yellow,
        red: args.red,
        resume_buffer_secs: args.resume_buffer_secs,
    };
    thresholds.validate()?;

    let handoff_abs = resolve_absolute_path(&args.handoff)?;
    let repo_abs = resolve_absolute_path(&args.repo)?;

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

    let usage_data = fetch_usage(&args.agy_bin, 20, args.double_check).await?;
    let decision = decide_quota(
        &usage_data,
        &args.model,
        args.fallback_model.as_deref(),
        thresholds,
        Utc::now(),
    )?;

    let (active_model, active_eval) = match decision {
        QuotaDecision::Proceed { model, evaluation } => (model, evaluation),
        QuotaDecision::Failover {
            from_model,
            to_model,
            fallback_evaluation,
            ..
        } => {
            eprintln!(
                "[quotanap] primary model {from_model} in Red zone; failing over to {to_model} ({:.1}% remaining)",
                fallback_evaluation.remaining_fraction * 100.0
            );
            (to_model, fallback_evaluation)
        }
        QuotaDecision::Exhausted { evaluation, .. } => {
            let scheduled_unit = if args.schedule_systemd {
                let exe = std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "quotanap".to_string());
                let resume_cmd = wake::build_resume_cmd(
                    &exe,
                    &wake::ResumeCmdSpec {
                        handoff: handoff_abs.clone(),
                        repo: repo_abs.clone(),
                        model: args.model.clone(),
                        fallback_model: args.fallback_model.clone(),
                        mode: args.mode.clone(),
                        yellow: args.yellow,
                        red: args.red,
                        resume_buffer_secs: args.resume_buffer_secs,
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
                );
                Some(
                    wake::schedule_systemd(
                        &initial_handoff.task_id,
                        evaluation.resume_at,
                        &resume_cmd,
                        args.dry_run,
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
        }
    };

    let in_git = git::is_git_repo(&repo_abs).await;
    if in_git && !args.dry_run {
        let branch =
            git::ensure_safe_branch(&repo_abs, &initial_handoff.task_id, args.allow_main).await?;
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
        mode: args.mode.clone(),
        repo_dir: repo_abs.clone(),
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
                git::emergency_stash(&repo_abs, &label).await?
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
                if let Some(sha) = git::commit_checkpoint(&repo_abs, &msg).await? {
                    updated.last_commit_sha = Some(sha);
                    if !is_path_inside_dir(&handoff_abs, &repo_abs) {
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
