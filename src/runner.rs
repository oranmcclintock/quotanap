use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::sys::signal::{Signal, kill};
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

pub fn build_prompt(handoff: &HandoffState, handoff_path: &Path, zone: QuotaZone) -> String {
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

    format!(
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
    )
}

pub async fn run_supervised_turn(cfg: &RunConfig, handoff: &HandoffState) -> Result<WorkerOutcome> {
    let prompt = build_prompt(handoff, &cfg.handoff_path, cfg.zone);

    let mut cmd = Command::new(&cfg.agy_bin);
    cmd.env("QUOTANAP_MANAGED", "1")
        .current_dir(&cfg.repo_dir)
        .args([
            "-p",
            &prompt,
            "--output-format",
            "stream-json",
            "--mode",
            &cfg.mode,
            "--model",
            &cfg.model,
        ])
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
