use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(unix)]
use nix::sys::signal::{Signal, kill};
#[cfg(unix)]
use nix::unistd::Pid;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::quota::QuotaZone;
use crate::schema::{HandoffState, UsageSummary};

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub agy_bin: String,
    pub model: String,
    pub mode: String,
    pub dangerously_skip_permissions: bool,
    pub repo_dir: PathBuf,
    pub handoff_path: PathBuf,
    pub zone: QuotaZone,
    pub max_consecutive_errors: u32,
    pub max_turn_tokens: Option<u64>,
    pub turn_timeout: Duration,
}

#[derive(Debug, Clone)]
pub enum WorkerOutcome {
    Finished {
        exit_code: i32,
        conversation_id: Option<String>,
        usage: UsageSummary,
    },
    CircuitTripped {
        reason: String,
        usage: UsageSummary,
    },
}

/// Dyn-compatible runner trait for executing a single supervised agent turn.
pub trait AgentRunner: Send + Sync {
    fn run_turn<'a>(
        &'a self,
        cfg: &'a RunConfig,
        handoff: &'a HandoffState,
    ) -> Pin<Box<dyn Future<Output = Result<WorkerOutcome>> + Send + 'a>>;
}

/// Default `AgentRunner` backed by `run_supervised_turn`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AgyAgentRunner;

impl AgentRunner for AgyAgentRunner {
    fn run_turn<'a>(
        &'a self,
        cfg: &'a RunConfig,
        handoff: &'a HandoffState,
    ) -> Pin<Box<dyn Future<Output = Result<WorkerOutcome>> + Send + 'a>> {
        Box::pin(run_supervised_turn(cfg, handoff))
    }
}

pub fn build_prompt(handoff: &HandoffState, handoff_path: &Path, zone: QuotaZone) -> String {
    build_prompt_with_drift(handoff, handoff_path, zone, &[])
}

pub fn build_prompt_with_drift(
    handoff: &HandoffState,
    handoff_path: &Path,
    zone: QuotaZone,
    drifted_files: &[String],
) -> String {
    let working_set = if handoff.working_set.is_empty() {
        "(none specified)".to_string()
    } else {
        handoff.working_set.join(", ")
    };

    let blockers = if handoff.blockers.is_empty() {
        "(none)".to_string()
    } else {
        handoff.blockers.join("; ")
    };

    let zone_constraint = match zone {
        QuotaZone::Yellow => {
            "\nQUOTA CONSTRAINT (YELLOW ZONE): Quota is running low. Restrict this turn to a single small file edit, targeted test, or verification step. Do NOT start broad refactors or large repo-wide searches.\n"
        }
        _ => "",
    };

    let mut prompt = format!(
        "You are executing one bounded autonomous work slice under quotanap.\n\
         Task ID: {task_id}\n\
         Goal: {goal}\n\
         Current Phase: {phase}\n\
         Working Set: {working_set}\n\
         Known Blockers: {blockers}\n\
         Next Action: {next_action}\n\
         {zone_constraint}\n\
         REQUIRED HANDOFF PROTOCOL:\n\
         1. Complete ONLY the discrete Next Action above and verify your change.\n\
         2. Before exiting, update `{handoff_file}` with valid JSON preserving schema version 1:\n\
            - Append what you verified to `completed_steps`.\n\
            - Update `working_set`, `current_phase`, `next_action`, and `blockers`.\n\
            - Set `\"completed\": true` ONLY if the entire Goal is finished and verified.\n\
         3. Exit cleanly as soon as the handoff file is updated.",
        task_id = handoff.task_id,
        goal = handoff.goal,
        phase = handoff.current_phase,
        next_action = handoff.next_action,
        handoff_file = handoff_path.display(),
    );

    if !drifted_files.is_empty() {
        prompt.push_str(&format!(
            "\nDRIFT NOTICE: The following files changed since the last WIP commit. Re-read them before editing: {}",
            drifted_files.join(", ")
        ));
    }

    prompt
}

pub fn build_run_args(cfg: &RunConfig, prompt: &str) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        prompt.to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--mode".to_string(),
        cfg.mode.clone(),
        "--model".to_string(),
        cfg.model.clone(),
    ];
    if cfg.dangerously_skip_permissions {
        args.push("--dangerously-skip-permissions".to_string());
    }
    args
}

pub fn is_windows_batch_script(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

pub fn sanitize_prompt_for_batch_shim(prompt: &str) -> String {
    prompt.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

pub async fn run_supervised_turn(cfg: &RunConfig, handoff: &HandoffState) -> Result<WorkerOutcome> {
    let _sleep_guard = crate::inhibit::SleepInhibitGuard::acquire();
    let resolved_bin = crate::quota::resolve_binary(&cfg.agy_bin);
    let drifted =
        crate::schema::detect_touched_file_drift(&cfg.repo_dir, &handoff.touched_file_hashes);
    let prompt = build_prompt_with_drift(handoff, &cfg.handoff_path, cfg.zone, &drifted);
    #[cfg(windows)]
    let prompt = if is_windows_batch_script(&resolved_bin) {
        sanitize_prompt_for_batch_shim(&prompt)
    } else {
        prompt
    };
    let args = build_run_args(cfg, &prompt);

    let mut cmd = Command::new(&resolved_bin);
    cmd.env("QUOTANAP_MANAGED", "1")
        .current_dir(&cfg.repo_dir)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn '{}'", cfg.agy_bin))?;

    let stdout = child
        .stdout
        .take()
        .context("failed to capture agy stdout")?;
    let stderr = child
        .stderr
        .take()
        .context("failed to capture agy stderr")?;

    // Drain stderr asynchronously to prevent pipe backpressure deadlocks.
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            eprintln!("[agy stderr] {line}");
        }
    });

    let mut stdout_lines = BufReader::new(stdout).lines();
    let mut consecutive_errors: u32 = 0;
    let mut usage = UsageSummary::default();
    let mut conversation_id: Option<String> = None;

    let deadline = tokio::time::sleep(cfg.turn_timeout);
    tokio::pin!(deadline);

    let trip_reason: Option<String> = loop {
        tokio::select! {
            _ = &mut deadline => {
                break Some(format!("turn exceeded wall-clock timeout ({:?})", cfg.turn_timeout));
            }
            line_res = stdout_lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                            inspect_stream_event(
                                &val,
                                &mut consecutive_errors,
                                &mut usage,
                                &mut conversation_id,
                            );

                            if cfg.max_consecutive_errors > 0
                                && consecutive_errors >= cfg.max_consecutive_errors
                            {
                                break Some(format!(
                                    "circuit breaker tripped: {consecutive_errors} consecutive tool/step errors"
                                ));
                            }

                            if let Some(cap) = cfg.max_turn_tokens
                                && usage.total_tokens > cap
                            {
                                break Some(format!(
                                    "circuit breaker tripped: token burn {} exceeded cap {cap}",
                                    usage.total_tokens
                                ));
                            }
                        }
                    }
                    Ok(None) => break None,
                    Err(err) => {
                        break Some(format!("failed reading agy stream-json stdout: {err}"));
                    }
                }
            }
        }
    };

    if let Some(reason) = trip_reason {
        terminate_gracefully(&mut child).await;
        stderr_task.abort();
        return Ok(WorkerOutcome::CircuitTripped { reason, usage });
    }

    let status = child.wait().await.context("failed waiting for agy child")?;
    let _ = stderr_task.await;

    Ok(WorkerOutcome::Finished {
        exit_code: status.code().unwrap_or(-1),
        conversation_id,
        usage,
    })
}

pub fn inspect_stream_event(
    val: &Value,
    consecutive_errors: &mut u32,
    usage: &mut UsageSummary,
    conversation_id: &mut Option<String>,
) {
    let event = val.get("event").and_then(Value::as_str).unwrap_or("");

    // Track consecutive tool or step errors across common stream-json shapes.
    let is_tool_event =
        event.contains("tool") || val.get("type").and_then(Value::as_str) == Some("tool_result");
    let is_error = val.get("is_error").and_then(Value::as_bool) == Some(true)
        || val.get("status").and_then(Value::as_str) == Some("ERROR")
        || event == "error"
        || event == "tool_error";

    if is_error {
        *consecutive_errors = consecutive_errors.saturating_add(1);
    } else if is_tool_event {
        *consecutive_errors = 0;
    }

    // Extract usage & conversation_id from either top-level or nested `result` object.
    let target = val.get("result").unwrap_or(val);
    if let Some(cid) = target.get("conversation_id").and_then(Value::as_str)
        && !cid.is_empty()
    {
        *conversation_id = Some(cid.to_string());
    }
    if let Some(turns) = target.get("num_turns").and_then(Value::as_u64) {
        usage.num_turns = turns as u32;
    }
    if let Some(u) = target.get("usage") {
        let get_u64 = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        let total = get_u64("total_tokens");
        if total >= usage.total_tokens {
            usage.input_tokens = get_u64("input_tokens");
            usage.output_tokens = get_u64("output_tokens");
            usage.thinking_tokens = get_u64("thinking_tokens");
            usage.cache_read_tokens = get_u64("cache_read_tokens");
            usage.total_tokens = total;
        }
    }
}

async fn terminate_gracefully(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGINT);
        }
        match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
            Ok(_) => {}
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_run_args_never_passes_agent_or_system_prompt_append() {
        let cfg = RunConfig {
            agy_bin: "agy".to_string(),
            model: "gemini-4-neon-medium".to_string(),
            mode: "accept-edits".to_string(),
            dangerously_skip_permissions: true,
            repo_dir: PathBuf::from("/tmp/repo"),
            handoff_path: PathBuf::from("/tmp/repo/.quotanap/handoff.json"),
            zone: QuotaZone::Green,
            max_consecutive_errors: 3,
            max_turn_tokens: None,
            turn_timeout: Duration::from_secs(60),
        };
        let args = build_run_args(&cfg, "finish next action");
        assert!(
            !args
                .iter()
                .any(|a| a == "--agent" || a.starts_with("--agent="))
        );
        assert!(!args.iter().any(|a| a.contains("systemPrompt")));
        assert!(!args.iter().any(|a| a == "--permission-mode"
            || a.starts_with("--permission-mode=")
            || a == "--allow-all-tools"));
    }

    #[test]
    fn build_run_args_respects_dangerously_skip_permissions_flag() {
        let mut cfg = RunConfig {
            agy_bin: "agy".to_string(),
            model: "gemini-4-neon-medium".to_string(),
            mode: "accept-edits".to_string(),
            dangerously_skip_permissions: true,
            repo_dir: PathBuf::from("/tmp/repo"),
            handoff_path: PathBuf::from("/tmp/repo/.quotanap/handoff.json"),
            zone: QuotaZone::Green,
            max_consecutive_errors: 3,
            max_turn_tokens: None,
            turn_timeout: Duration::from_secs(60),
        };

        let enabled = build_run_args(&cfg, "do step");
        assert!(enabled.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!enabled.contains(&"--permission-mode".to_string()));
        assert!(!enabled.contains(&"--allow-all-tools".to_string()));

        cfg.dangerously_skip_permissions = false;
        let disabled = build_run_args(&cfg, "do step");
        assert!(!disabled.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!disabled.contains(&"--permission-mode".to_string()));
        assert!(!disabled.contains(&"--allow-all-tools".to_string()));
    }

    #[test]
    fn build_prompt_has_zero_zone_constraint_in_green() {
        let h = HandoffState::new(
            "task-1".to_string(),
            "Goal".to_string(),
            "impl".to_string(),
            "Do step".to_string(),
            vec!["src/lib.rs".to_string()],
        );
        let p_green = build_prompt(&h, Path::new(".quotanap/handoff.json"), QuotaZone::Green);
        assert!(!p_green.contains("QUOTA CONSTRAINT"));
        let p_yellow = build_prompt(&h, Path::new(".quotanap/handoff.json"), QuotaZone::Yellow);
        assert!(p_yellow.contains("QUOTA CONSTRAINT (YELLOW ZONE)"));
    }

    #[test]
    fn windows_batch_script_detection_and_newline_collapse() {
        assert!(is_windows_batch_script(Path::new("C:\\bin\\agy.cmd")));
        assert!(is_windows_batch_script(Path::new("C:\\bin\\AGY.BAT")));
        assert!(!is_windows_batch_script(Path::new("C:\\bin\\agy.exe")));
        assert!(!is_windows_batch_script(Path::new("/usr/local/bin/agy")));

        let collapsed = sanitize_prompt_for_batch_shim("line1\r\nline2\nline3\rline4");
        assert_eq!(collapsed, "line1 line2 line3 line4");
        assert!(!collapsed.contains(['\r', '\n']));
    }

    #[test]
    fn build_prompt_with_drift_matches_build_prompt_when_empty_and_appends_when_non_empty() {
        let h = HandoffState::new(
            "task-1".to_string(),
            "Goal".to_string(),
            "impl".to_string(),
            "Do step".to_string(),
            vec!["src/lib.rs".to_string()],
        );
        let path = Path::new(".quotanap/handoff.json");
        let base = build_prompt(&h, path, QuotaZone::Green);
        let empty_drift = build_prompt_with_drift(&h, path, QuotaZone::Green, &[]);
        assert_eq!(base, empty_drift);
        assert!(!empty_drift.contains("DRIFT NOTICE:"));

        let drifted = vec!["src/quota.rs".to_string(), "src/runner.rs".to_string()];
        let with_drift = build_prompt_with_drift(&h, path, QuotaZone::Green, &drifted);
        assert!(with_drift.starts_with(&base));
        assert!(with_drift.ends_with(
            "\nDRIFT NOTICE: The following files changed since the last WIP commit. Re-read them before editing: src/quota.rs, src/runner.rs"
        ));
    }

    #[test]
    fn agy_agent_runner_is_dyn_compatible_trait_object() {
        let runner: Box<dyn AgentRunner> = Box::new(AgyAgentRunner);
        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<dyn AgentRunner>();
        let _ = runner;
    }
}
