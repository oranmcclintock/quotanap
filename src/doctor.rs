use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::load_config;
use crate::hook::{default_gemini_config_dir, run_hook_sync};
use crate::ipc::{self, HookEventKind};

#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub dir: PathBuf,
    pub global: bool,
    pub runtime_dir: Option<PathBuf>,
    pub gemini_dir: Option<PathBuf>,
    pub agy_bin_override: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
    pub elapsed_ms: u64,
}

pub fn run_doctor(opts: &DoctorOptions) -> DoctorReport {
    let started = Instant::now();
    let mut checks = Vec::with_capacity(6);

    // 1. agy_cli
    checks.push(check_agy_cli(opts));

    // 2. config
    let (config_check, loaded_keep_cache_warm) = check_config(opts);
    checks.push(config_check);

    // Resolve gemini_dir once for checks 3 & 4
    let gemini_dir = match &opts.gemini_dir {
        Some(dir) => Ok(dir.clone()),
        None => default_gemini_config_dir(),
    };

    // 3. ide_hooks
    checks.push(check_ide_hooks(
        gemini_dir.as_deref(),
        loaded_keep_cache_warm,
    ));

    // 4. skill
    checks.push(check_skill(gemini_dir.as_deref()));

    // 5. daemon_socket
    checks.push(check_daemon_socket(opts));

    // 6. hook_smoke
    checks.push(check_hook_smoke());

    let ok = checks.iter().all(|c| c.status != CheckStatus::Fail);
    let elapsed_ms = started.elapsed().as_millis() as u64;

    DoctorReport {
        ok,
        checks,
        elapsed_ms,
    }
}

fn check_agy_cli(opts: &DoctorOptions) -> DoctorCheck {
    const HINT: &str = "Install Antigravity CLI (agy) and ensure it is on PATH";
    if let Some(ref override_path) = opts.agy_bin_override {
        if override_path.exists() {
            return DoctorCheck {
                name: "agy_cli".to_string(),
                status: CheckStatus::Pass,
                detail: override_path.display().to_string(),
                hint: None,
            };
        }
        return DoctorCheck {
            name: "agy_cli".to_string(),
            status: CheckStatus::Fail,
            detail: format!("agy binary not found at {}", override_path.display()),
            hint: Some(HINT.to_string()),
        };
    }

    match which::which("agy") {
        Ok(path) => DoctorCheck {
            name: "agy_cli".to_string(),
            status: CheckStatus::Pass,
            detail: path.display().to_string(),
            hint: None,
        },
        Err(err) => DoctorCheck {
            name: "agy_cli".to_string(),
            status: CheckStatus::Fail,
            detail: format!("agy not found on PATH ({err})"),
            hint: Some(HINT.to_string()),
        },
    }
}

fn check_config(opts: &DoctorOptions) -> (DoctorCheck, bool) {
    const HINT: &str =
        "Fix syntax/thresholds in .quotanap/config.toml or ~/.config/quotanap/config.toml";
    match load_config(&opts.dir) {
        Ok(cfg) => {
            let keep_cache_warm = cfg.keep_cache_warm;
            let detail = format!(
                "yellow={:.2}, red={:.2}, keep_cache_warm={}",
                cfg.thresholds.yellow, cfg.thresholds.red, keep_cache_warm
            );
            (
                DoctorCheck {
                    name: "config".to_string(),
                    status: CheckStatus::Pass,
                    detail,
                    hint: None,
                },
                keep_cache_warm,
            )
        }
        Err(err) => (
            DoctorCheck {
                name: "config".to_string(),
                status: CheckStatus::Fail,
                detail: err.to_string(),
                hint: Some(HINT.to_string()),
            },
            false,
        ),
    }
}

fn check_ide_hooks(
    gemini_dir: Result<&Path, &anyhow::Error>,
    keep_cache_warm: bool,
) -> DoctorCheck {
    const HINT: &str = "Run: quotanap install-ide --keep-cache-warm";
    let dir = match gemini_dir {
        Ok(d) => d,
        Err(err) => {
            return DoctorCheck {
                name: "ide_hooks".to_string(),
                status: CheckStatus::Fail,
                detail: format!("cannot resolve gemini config dir: {err}"),
                hint: Some(HINT.to_string()),
            };
        }
    };

    let hooks_path = dir.join("hooks.json");
    let raw = match fs::read_to_string(&hooks_path) {
        Ok(s) => s,
        Err(err) => {
            return DoctorCheck {
                name: "ide_hooks".to_string(),
                status: CheckStatus::Fail,
                detail: format!("missing or unreadable {}: {err}", hooks_path.display()),
                hint: Some(HINT.to_string()),
            };
        }
    };

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return DoctorCheck {
                name: "ide_hooks".to_string(),
                status: CheckStatus::Fail,
                detail: format!("invalid JSON in {}: {err}", hooks_path.display()),
                hint: Some(HINT.to_string()),
            };
        }
    };

    let Some(qn) = parsed.get("quotanap").and_then(Value::as_object) else {
        return DoctorCheck {
            name: "ide_hooks".to_string(),
            status: CheckStatus::Fail,
            detail: format!("missing \"quotanap\" section in {}", hooks_path.display()),
            hint: Some(HINT.to_string()),
        };
    };

    let mut required = vec!["PreInvocation", "PostToolUse", "PostInvocation", "Stop"];
    if keep_cache_warm {
        required.push("PreToolUse");
    }

    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|key| !qn.contains_key(*key))
        .collect();
    if !missing.is_empty() {
        return DoctorCheck {
            name: "ide_hooks".to_string(),
            status: CheckStatus::Fail,
            detail: format!(
                "missing hook event(s) in {}: {}",
                hooks_path.display(),
                missing.join(", ")
            ),
            hint: Some(HINT.to_string()),
        };
    }

    if let Some(cmd) = extract_first_hook_command(qn)
        && let Some(bin) = extract_binary_from_command(&cmd)
    {
        let bin_path = Path::new(&bin);
        if bin_path.is_absolute() && !bin_path.exists() {
            return DoctorCheck {
                name: "ide_hooks".to_string(),
                status: CheckStatus::Fail,
                detail: format!("hook binary does not exist: {}", bin_path.display()),
                hint: Some(HINT.to_string()),
            };
        }
    }

    DoctorCheck {
        name: "ide_hooks".to_string(),
        status: CheckStatus::Pass,
        detail: format!("{} ({} events)", hooks_path.display(), required.len()),
        hint: None,
    }
}

fn extract_first_hook_command(qn: &serde_json::Map<String, Value>) -> Option<String> {
    for event_val in qn.values() {
        if let Some(arr) = event_val.as_array() {
            for entry in arr {
                if let Some(cmd) = entry.get("command").and_then(Value::as_str) {
                    return Some(cmd.to_string());
                }
                if let Some(inner) = entry.get("hooks").and_then(Value::as_array) {
                    for h in inner {
                        if let Some(cmd) = h.get("command").and_then(Value::as_str) {
                            return Some(cmd.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn extract_binary_from_command(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_string());
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some(rest[..end].to_string());
    }
    trimmed.split_whitespace().next().map(ToString::to_string)
}

fn check_skill(gemini_dir: Result<&Path, &anyhow::Error>) -> DoctorCheck {
    const HINT: &str = "Run: quotanap install-ide";
    let dir = match gemini_dir {
        Ok(d) => d,
        Err(err) => {
            return DoctorCheck {
                name: "skill".to_string(),
                status: CheckStatus::Warn,
                detail: format!("cannot resolve gemini config dir: {err}"),
                hint: Some(HINT.to_string()),
            };
        }
    };

    let skill_path = dir.join("skills").join("quotanap").join("SKILL.md");
    if skill_path.exists() {
        DoctorCheck {
            name: "skill".to_string(),
            status: CheckStatus::Pass,
            detail: skill_path.display().to_string(),
            hint: None,
        }
    } else {
        DoctorCheck {
            name: "skill".to_string(),
            status: CheckStatus::Warn,
            detail: format!("missing {}", skill_path.display()),
            hint: Some(HINT.to_string()),
        }
    }
}

fn check_daemon_socket(opts: &DoctorOptions) -> DoctorCheck {
    const WARN_HINT: &str = "Run: quotanap daemon start --global --keep-cache-warm";
    #[cfg(unix)]
    const PERM_HINT: &str = "Socket permissions are too permissive; restart daemon with quotanap daemon stop && quotanap daemon start";

    let runtime_dir = ipc::resolve_runtime_dir(opts.runtime_dir.as_deref());
    let repo_sock = ipc::watch_socket_path(&runtime_dir, &opts.dir);
    let global_sock = ipc::global_watch_socket_path(&runtime_dir);

    let found_sock = if opts.global {
        if global_sock.exists() {
            Some(global_sock)
        } else if repo_sock.exists() {
            Some(repo_sock)
        } else {
            None
        }
    } else if repo_sock.exists() {
        Some(repo_sock)
    } else if global_sock.exists() {
        Some(global_sock)
    } else {
        None
    };

    let Some(sock) = found_sock else {
        return DoctorCheck {
            name: "daemon_socket".to_string(),
            status: CheckStatus::Warn,
            detail: format!("no active watcher socket in {}", runtime_dir.display()),
            hint: Some(WARN_HINT.to_string()),
        };
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match fs::metadata(&sock) {
            Ok(meta) => {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return DoctorCheck {
                        name: "daemon_socket".to_string(),
                        status: CheckStatus::Fail,
                        detail: format!("{} has mode {:04o}", sock.display(), mode),
                        hint: Some(PERM_HINT.to_string()),
                    };
                }
                DoctorCheck {
                    name: "daemon_socket".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!("{} (mode {:04o})", sock.display(), mode),
                    hint: None,
                }
            }
            Err(err) => DoctorCheck {
                name: "daemon_socket".to_string(),
                status: CheckStatus::Fail,
                detail: format!("failed to stat {}: {err}", sock.display()),
                hint: Some(PERM_HINT.to_string()),
            },
        }
    }

    #[cfg(not(unix))]
    {
        DoctorCheck {
            name: "daemon_socket".to_string(),
            status: CheckStatus::Pass,
            detail: sock.display().to_string(),
            hint: None,
        }
    }
}

fn check_hook_smoke() -> DoctorCheck {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let smoke_rt = std::env::temp_dir().join(format!(
        "quotanap-doctor-smoke-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&smoke_rt);

    let unwatched_cwd = smoke_rt.join("nonexistent-unwatched-repo");
    let payload = json!({
        "hookEventName": "PreToolUse",
        "cwd": unwatched_cwd.to_string_lossy(),
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "true" }
        }
    })
    .to_string();

    let started = Instant::now();
    let output = run_hook_sync(&payload, Some(HookEventKind::PreToolUse), Some(&smoke_rt));
    let latency_ms = started.elapsed().as_millis() as u64;

    let _ = fs::remove_dir_all(&smoke_rt);

    if output.get("decision").and_then(Value::as_str) == Some("allow") {
        DoctorCheck {
            name: "hook_smoke".to_string(),
            status: CheckStatus::Pass,
            detail: format!("PreToolUse pass-through allow in {latency_ms}ms"),
            hint: None,
        }
    } else {
        DoctorCheck {
            name: "hook_smoke".to_string(),
            status: CheckStatus::Fail,
            detail: format!("unexpected hook smoke output: {output}"),
            hint: Some("Verify quotanap hook dispatcher returns decision=allow".to_string()),
        }
    }
}

pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    let name_width = report
        .checks
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(12);

    for check in &report.checks {
        let badge = match check.status {
            CheckStatus::Pass => "[PASS]",
            CheckStatus::Warn => "[WARN]",
            CheckStatus::Fail => "[FAIL]",
        };
        out.push_str(&format!(
            "{badge} {:<width$}  {}\n",
            check.name,
            check.detail,
            width = name_width
        ));
        if matches!(check.status, CheckStatus::Warn | CheckStatus::Fail)
            && let Some(ref hint) = check.hint
        {
            out.push_str(&format!("       fix: {hint}\n"));
        }
    }

    let summary = if report.ok { "OK" } else { "FAILED" };
    out.push_str(&format!(
        "\nDoctor: {summary} ({} checks in {}ms)",
        report.checks.len(),
        report.elapsed_ms
    ));
    out
}
