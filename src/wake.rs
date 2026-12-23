use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, FixedOffset, Local, Timelike, Utc};
use tokio::process::Command;

use crate::git::sanitize_slug;

const REPO_HASH_COMMENT_PREFIX: &str = "# quotanap-repo-hash=";
const XML_REPO_HASH_PREFIX: &str = "<!-- quotanap-repo-hash=";
const XML_REPO_HASH_SUFFIX: &str = "-->";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WakeBackend {
    #[default]
    Auto,
    Systemd,
    Launchd,
    WindowsTaskScheduler,
}

impl WakeBackend {
    pub fn resolve(self) -> ResolvedWakeBackend {
        match self {
            Self::Auto => native_wake_backend(),
            Self::Systemd => ResolvedWakeBackend::Systemd,
            Self::Launchd => ResolvedWakeBackend::Launchd,
            Self::WindowsTaskScheduler => ResolvedWakeBackend::WindowsTaskScheduler,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedWakeBackend {
    Systemd,
    Launchd,
    WindowsTaskScheduler,
}

pub fn native_wake_backend() -> ResolvedWakeBackend {
    if cfg!(target_os = "macos") {
        ResolvedWakeBackend::Launchd
    } else if cfg!(target_os = "windows") {
        ResolvedWakeBackend::WindowsTaskScheduler
    } else {
        ResolvedWakeBackend::Systemd
    }
}

/// Formats a UTC timestamp into systemd `OnCalendar=` syntax (`YYYY-MM-DD HH:MM:SS UTC`).
pub fn format_systemd_calendar(resume_at: DateTime<Utc>) -> String {
    resume_at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

pub fn unit_base_name(task_id: &str) -> String {
    format!("quotanap-resume-{}", sanitize_slug(task_id))
}

fn systemd_user_dir() -> Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg).join("systemd").join("user"));
    }
    let home = std::env::var("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("systemd")
        .join("user"))
}

fn shell_escape_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | '=' | ':'))
    {
        arg.to_string()
    } else {
        let escaped = arg
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace(['\n', '\r'], " ");
        format!("\"{escaped}\"")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResumeCmdSpec {
    pub handoff: PathBuf,
    pub repo: PathBuf,
    pub model: String,
    pub fallback_model: Option<String>,
    pub mode: String,
    pub yellow: f64,
    pub red: f64,
    pub resume_buffer_secs: i64,
    pub double_check: bool,
    pub max_consecutive_errors: u32,
    pub max_turn_tokens: Option<u64>,
    pub turn_timeout_secs: u64,
    pub allow_main: bool,
    pub loop_mode: bool,
    pub max_slices: u32,
    pub cooldown_secs: u64,
    pub agy_bin: String,
}

pub fn build_resume_cmd(exe: &str, spec: &ResumeCmdSpec) -> Vec<String> {
    let mut cmd = vec![
        exe.to_string(),
        "run".to_string(),
        "--handoff".to_string(),
        spec.handoff.to_string_lossy().into_owned(),
        "--repo".to_string(),
        spec.repo.to_string_lossy().into_owned(),
        "--model".to_string(),
        spec.model.clone(),
        "--mode".to_string(),
        spec.mode.clone(),
        "--yellow".to_string(),
        spec.yellow.to_string(),
        "--red".to_string(),
        spec.red.to_string(),
        "--resume-buffer-secs".to_string(),
        spec.resume_buffer_secs.to_string(),
        "--max-consecutive-errors".to_string(),
        spec.max_consecutive_errors.to_string(),
        "--turn-timeout-secs".to_string(),
        spec.turn_timeout_secs.to_string(),
        "--cooldown-secs".to_string(),
        spec.cooldown_secs.to_string(),
        "--agy-bin".to_string(),
        spec.agy_bin.clone(),
        "--schedule-systemd".to_string(),
        "--wait-for-network".to_string(),
    ];

    if spec.double_check {
        cmd.push("--double-check".to_string());
    }
    if let Some(max_tokens) = spec.max_turn_tokens {
        cmd.push("--max-turn-tokens".to_string());
        cmd.push(max_tokens.to_string());
    }
    if let Some(ref fallback) = spec.fallback_model {
        cmd.push("--fallback-model".to_string());
        cmd.push(fallback.clone());
    }
    if spec.allow_main {
        cmd.push("--allow-main".to_string());
    }
    if spec.loop_mode {
        cmd.push("--loop".to_string());
        cmd.push("--max-slices".to_string());
        cmd.push(spec.max_slices.to_string());
    }

    cmd
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BurnPolicyCliOverrides {
    pub max_session_weekly_pct: Option<f64>,
    pub max_burn_rate: Option<f64>,
    pub min_burn_window_secs: Option<u64>,
    pub max_turn_pct: Option<f64>,
    pub spike_runway_multiplier: Option<f64>,
    pub dangerously_skip_permissions: Option<bool>,
}

pub fn build_resume_cmd_with_overrides(
    exe: &str,
    spec: &ResumeCmdSpec,
    overrides: &BurnPolicyCliOverrides,
) -> Vec<String> {
    let mut cmd = build_resume_cmd(exe, spec);
    if let Some(v) = overrides.max_session_weekly_pct {
        cmd.push("--max-session-weekly-pct".to_string());
        cmd.push(v.to_string());
    }
    if let Some(v) = overrides.max_burn_rate {
        cmd.push("--max-burn-rate".to_string());
        cmd.push(v.to_string());
    }
    if let Some(v) = overrides.min_burn_window_secs {
        cmd.push("--min-burn-window-secs".to_string());
        cmd.push(v.to_string());
    }
    if let Some(v) = overrides.max_turn_pct {
        cmd.push("--max-turn-pct".to_string());
        cmd.push(v.to_string());
    }
    if let Some(v) = overrides.spike_runway_multiplier {
        cmd.push("--spike-runway-multiplier".to_string());
        cmd.push(v.to_string());
    }
    if let Some(skip_perms) = overrides.dangerously_skip_permissions {
        if skip_perms {
            cmd.push("--dangerously-skip-permissions".to_string());
        } else {
            cmd.push("--no-skip-permissions".to_string());
        }
    }
    cmd
}

fn extract_repo_from_cmd(cmd: &[String]) -> Option<PathBuf> {
    let mut it = cmd.iter();
    while let Some(arg) = it.next() {
        if arg == "--repo" {
            if let Some(val) = it.next()
                && !val.trim().is_empty()
            {
                return Some(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("--repo=")
            && !val.trim().is_empty()
        {
            return Some(PathBuf::from(val));
        }
    }
    None
}

fn parse_systemd_exec_tokens(exec_line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = exec_line.trim().chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        let mut tok = String::new();
        if c == '"' {
            chars.next();
            while let Some(ch) = chars.next() {
                match ch {
                    '"' => break,
                    '\\' => {
                        if let Some(next) = chars.next() {
                            tok.push(next);
                        }
                    }
                    '%' => {
                        if chars.peek() == Some(&'%') {
                            chars.next();
                        }
                        tok.push('%');
                    }
                    other => tok.push(other),
                }
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_ascii_whitespace() {
                    break;
                }
                chars.next();
                if ch == '%' && chars.peek() == Some(&'%') {
                    chars.next();
                    tok.push('%');
                } else {
                    tok.push(ch);
                }
            }
        }
        tokens.push(tok);
    }
    tokens
}

fn unit_matches_repo(
    service_body: Option<&str>,
    timer_body: Option<&str>,
    target_repo_hash: &str,
) -> bool {
    for body in [service_body, timer_body].into_iter().flatten() {
        for line in body.lines() {
            if let Some(hash) = line.trim().strip_prefix(REPO_HASH_COMMENT_PREFIX) {
                return hash.trim() == target_repo_hash;
            }
        }
    }
    if let Some(svc) = service_body {
        for line in svc.lines() {
            if let Some(exec_cmd) = line.trim().strip_prefix("ExecStart=") {
                let tokens = parse_systemd_exec_tokens(exec_cmd);
                if let Some(repo) = extract_repo_from_cmd(&tokens) {
                    return crate::ipc::repo_hash(&repo) == target_repo_hash;
                }
            }
        }
    }
    false
}

pub fn build_notify_cmd(notify_bin: &str, title: &str, body: &str) -> Vec<String> {
    let bin = if notify_bin.trim().is_empty() {
        "notify-send"
    } else {
        notify_bin.trim()
    };
    let mut cmd = if bin.contains('/') {
        vec![bin.to_string()]
    } else {
        vec!["/usr/bin/env".to_string(), bin.to_string()]
    };
    cmd.extend([
        "-a".to_string(),
        "quotanap".to_string(),
        title.to_string(),
        body.to_string(),
    ]);
    cmd
}

/// Sends a desktop notification via `notify-rust` when `notify_bin` is `None`, or via the
/// specified binary when `Some(bin)` is passed (degrading gracefully if unavailable/headless).
pub async fn notify_desktop(notify_bin: Option<&str>, title: &str, body: &str) -> Result<()> {
    let Some(raw_bin) = notify_bin else {
        let title_owned = title.to_string();
        let body_owned = body.to_string();
        let handle = tokio::task::spawn_blocking(move || {
            notify_rust::Notification::new()
                .appname("quotanap")
                .summary(&title_owned)
                .body(&body_owned)
                .show()
        });
        match tokio::time::timeout(std::time::Duration::from_secs(5), handle).await {
            Ok(Ok(Ok(_))) => {}
            Ok(Ok(Err(err))) => {
                eprintln!("[quotanap] desktop notification failed (continuing): {err}");
            }
            Ok(Err(err)) => {
                eprintln!("[quotanap] desktop notification task failed (continuing): {err}");
            }
            Err(_) => {
                eprintln!("[quotanap] desktop notification timed out after 5s (continuing)");
            }
        }
        return Ok(());
    };

    let bin = raw_bin.trim();
    if bin.is_empty() {
        return Ok(());
    }

    let mut child = None;
    for attempt in 0..4 {
        let spawn_res = Command::new(bin)
            .args(["-a", "quotanap", title, body])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        match spawn_res {
            Ok(c) => {
                child = Some(c);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                eprintln!(
                    "[quotanap] notify binary '{bin}' not found; skipping desktop notification"
                );
                return Ok(());
            }
            Err(err) if err.raw_os_error() == Some(26) && attempt < 3 => {
                // Retry transient ETXTBSY when a test or caller just wrote a script
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(err) => {
                eprintln!("[quotanap] failed to spawn '{bin}' (skipping notification): {err}");
                return Ok(());
            }
        }
    }
    let Some(child) = child else {
        return Ok(());
    };

    match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output()).await {
        Ok(Ok(out)) => {
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!(
                    "[quotanap] '{bin}' exited with {} (continuing): {}",
                    out.status,
                    stderr.trim()
                );
            }
        }
        Ok(Err(err)) => {
            eprintln!("[quotanap] waiting for '{bin}' failed (continuing): {err}");
        }
        Err(_) => {
            eprintln!("[quotanap] '{bin}' timed out after 5s (continuing)");
        }
    }

    Ok(())
}

pub fn render_unit_files(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
) -> (String, String) {
    render_unit_files_with_notify(task_id, resume_at, resume_cmd, &[])
}

pub fn render_unit_files_with_notify(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    notify_cmd: &[String],
) -> (String, String) {
    let exec_start = resume_cmd
        .iter()
        .map(|a| shell_escape_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let exec_start_pre = if notify_cmd.is_empty() {
        String::new()
    } else {
        let escaped = notify_cmd
            .iter()
            .map(|a| shell_escape_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        format!("ExecStartPre=-{escaped}\n")
    };
    let repo_header = extract_repo_from_cmd(resume_cmd)
        .map(|repo| {
            format!(
                "{REPO_HASH_COMMENT_PREFIX}{}\n",
                crate::ipc::repo_hash(&repo)
            )
        })
        .unwrap_or_default();
    let on_calendar = format_systemd_calendar(resume_at);
    let safe_task_id = task_id.replace('%', "%%").replace(['\r', '\n'], " ");
    let safe_task_id = safe_task_id.trim_end_matches('\\');

    let service = format!(
        "{repo_header}\
         [Unit]\n\
         Description=quotanap resume for task {safe_task_id}\n\
         StartLimitIntervalSec=600\n\
         StartLimitBurst=5\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         Restart=on-failure\n\
         RestartSec=30s\n\
         {exec_start_pre}\
         ExecStart={exec_start}\n"
    );

    let timer = format!(
        "{repo_header}\
         [Unit]\n\
         Description=quotanap wake timer for task {safe_task_id}\n\
         \n\
         [Timer]\n\
         OnCalendar={on_calendar}\n\
         Persistent=true\n\
         AccuracySec=15s\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    );

    (service, timer)
}

/// Schedules a reboot-safe persistent systemd user timer (`Persistent=true`)
/// under `~/.config/systemd/user/quotanap-resume-<task_id>.{service,timer}`.
/// In `dry_run` mode, returns the planned timer unit name without writing or calling `systemctl`.
pub async fn schedule_systemd(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    dry_run: bool,
) -> Result<String> {
    schedule_systemd_in_dir(task_id, resume_at, resume_cmd, dry_run, None).await
}

pub async fn schedule_systemd_in_dir(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    dry_run: bool,
    dir_override: Option<&Path>,
) -> Result<String> {
    schedule_systemd_with_notify_in_dir(task_id, resume_at, resume_cmd, &[], dry_run, dir_override)
        .await
}

pub async fn schedule_systemd_with_notify(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    notify_cmd: &[String],
    dry_run: bool,
) -> Result<String> {
    schedule_systemd_with_notify_in_dir(task_id, resume_at, resume_cmd, notify_cmd, dry_run, None)
        .await
}

pub async fn schedule_systemd_with_notify_in_dir(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    notify_cmd: &[String],
    dry_run: bool,
    dir_override: Option<&Path>,
) -> Result<String> {
    if resume_cmd.is_empty() {
        bail!("resume_cmd must not be empty");
    }

    let base = unit_base_name(task_id);
    let timer_unit = format!("{base}.timer");
    let (service_body, timer_body) =
        render_unit_files_with_notify(task_id, resume_at, resume_cmd, notify_cmd);

    if dry_run {
        eprintln!(
            "[quotanap] dry-run persistent timer {timer_unit} (OnCalendar={})",
            format_systemd_calendar(resume_at)
        );
        return Ok(timer_unit);
    }

    #[cfg(not(target_os = "linux"))]
    if dir_override.is_none() {
        bail!("systemd wake scheduler requires Linux unless --wake-dir/--systemd-dir is set");
    }

    if let Some(ref repo_root) = extract_repo_from_cmd(resume_cmd) {
        let _ =
            cleanup_stale_systemd_for_repo_in_dir(repo_root, Some(task_id), dir_override, false)
                .await;
    }

    let unit_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => systemd_user_dir()?,
    };
    fs::create_dir_all(&unit_dir)
        .with_context(|| format!("failed to create {}", unit_dir.display()))?;

    let service_path = unit_dir.join(format!("{base}.service"));
    let timer_path = unit_dir.join(&timer_unit);
    #[cfg(target_os = "linux")]
    if dir_override.is_none() && timer_path.exists() {
        let _ = run_systemctl(&["--user", "stop", &timer_unit]).await;
    }

    fs::write(&service_path, service_body)
        .with_context(|| format!("failed to write {}", service_path.display()))?;
    fs::write(&timer_path, timer_body)
        .with_context(|| format!("failed to write {}", timer_path.display()))?;

    #[cfg(target_os = "linux")]
    if dir_override.is_none() {
        run_systemctl(&["--user", "daemon-reload"]).await?;
        run_systemctl(&["--user", "enable", "--now", &timer_unit]).await?;
    }

    Ok(timer_unit)
}

/// Cleans up stale `quotanap-resume-*` units belonging to `repo_root` inside `dir_override`
/// (or the default systemd user directory when `dir_override` is `None`), optionally keeping
/// `keep_task_id`. Never touches unattributed units or units belonging to other repositories.
pub async fn cleanup_stale_systemd_for_repo_in_dir(
    repo_root: &Path,
    keep_task_id: Option<&str>,
    dir_override: Option<&Path>,
    reload_daemon: bool,
) -> Result<Vec<String>> {
    #[cfg(not(target_os = "linux"))]
    if dir_override.is_none() {
        bail!("systemd wake cleanup requires Linux unless --wake-dir/--systemd-dir is set");
    }

    let unit_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => systemd_user_dir()?,
    };
    if !unit_dir.exists() {
        return Ok(Vec::new());
    }

    let target_hash = crate::ipc::repo_hash(repo_root);
    let keep_base = keep_task_id.map(unit_base_name);

    let mut stems = BTreeSet::new();
    for entry in
        fs::read_dir(&unit_dir).with_context(|| format!("failed to read {}", unit_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("quotanap-resume-") {
            continue;
        }
        if let Some(stem) = name_str
            .strip_suffix(".service")
            .or_else(|| name_str.strip_suffix(".timer"))
        {
            stems.insert(stem.to_string());
        }
    }

    let mut removed = Vec::new();
    for base in stems {
        if keep_base.as_deref() == Some(base.as_str()) {
            continue;
        }
        let service_path = unit_dir.join(format!("{base}.service"));
        let timer_unit = format!("{base}.timer");
        let timer_path = unit_dir.join(&timer_unit);

        let service_body = match fs::read_to_string(&service_path) {
            Ok(s) => Some(s),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to read {}", service_path.display()));
            }
        };
        let timer_body = match fs::read_to_string(&timer_path) {
            Ok(s) => Some(s),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to read {}", timer_path.display()));
            }
        };

        if !unit_matches_repo(service_body.as_deref(), timer_body.as_deref(), &target_hash) {
            continue;
        }

        #[cfg(target_os = "linux")]
        if dir_override.is_none() {
            let _ = run_systemctl(&["--user", "disable", "--now", &timer_unit]).await;
        }

        for path in [&timer_path, &service_path] {
            if let Err(err) = fs::remove_file(path)
                && err.kind() != ErrorKind::NotFound
            {
                return Err(err).with_context(|| format!("failed to remove {}", path.display()));
            }
        }

        removed.push(timer_unit);
    }

    #[cfg(target_os = "linux")]
    if !removed.is_empty() && reload_daemon && dir_override.is_none() {
        let _ = run_systemctl(&["--user", "daemon-reload"]).await;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = reload_daemon;

    Ok(removed)
}

/// Disables and removes any persistent resume timer/service for `task_id` in `dir_override`
/// (or the default systemd user directory when `dir_override` is `None`).
/// Returns `Ok(true)` if at least one unit file existed and was removed, or `Ok(false)` otherwise.
pub async fn cleanup_systemd_in_dir(task_id: &str, dir_override: Option<&Path>) -> Result<bool> {
    #[cfg(not(target_os = "linux"))]
    if dir_override.is_none() {
        bail!("systemd wake cleanup requires Linux unless --wake-dir/--systemd-dir is set");
    }

    let unit_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => systemd_user_dir()?,
    };
    let base = unit_base_name(task_id);
    let timer_unit = format!("{base}.timer");
    let timer_path = unit_dir.join(&timer_unit);
    let service_path = unit_dir.join(format!("{base}.service"));

    if !timer_path.exists() && !service_path.exists() {
        return Ok(false);
    }

    #[cfg(target_os = "linux")]
    if dir_override.is_none() {
        let _ = run_systemctl(&["--user", "disable", "--now", &timer_unit]).await;
    }

    for path in [&timer_path, &service_path] {
        if let Err(err) = fs::remove_file(path)
            && err.kind() != ErrorKind::NotFound
        {
            return Err(err).with_context(|| format!("failed to remove {}", path.display()));
        }
    }

    #[cfg(target_os = "linux")]
    if dir_override.is_none() {
        let _ = run_systemctl(&["--user", "daemon-reload"]).await;
    }

    Ok(true)
}

/// Disables and removes any persistent resume timer/service for `task_id` once completed.
pub async fn cleanup_systemd(task_id: &str) {
    let _ = cleanup_systemd_in_dir(task_id, None).await;
}

#[cfg(target_os = "linux")]
async fn run_systemctl(args: &[&str]) -> Result<()> {
    let child = Command::new("systemctl")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to execute systemctl {:?}", args))?;
    let out = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("systemctl {:?} timed out after 10s", args))?
        .with_context(|| format!("failed waiting for systemctl {:?}", args))?;
    if !out.status.success() {
        bail!(
            "systemctl {:?} failed ({}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

// ============================================================================
// XML Escaping & Attribute Extraction Helpers
// ============================================================================

pub fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch < '\u{20}' && !matches!(ch, '\t' | '\n' | '\r') {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

pub fn unescape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx..];
        if let Some(r) = after_amp.strip_prefix("&amp;") {
            out.push('&');
            rest = r;
        } else if let Some(r) = after_amp.strip_prefix("&lt;") {
            out.push('<');
            rest = r;
        } else if let Some(r) = after_amp.strip_prefix("&gt;") {
            out.push('>');
            rest = r;
        } else if let Some(r) = after_amp.strip_prefix("&quot;") {
            out.push('"');
            rest = r;
        } else if let Some(r) = after_amp.strip_prefix("&apos;") {
            out.push('\'');
            rest = r;
        } else {
            out.push('&');
            rest = &after_amp[1..];
        }
    }
    out.push_str(rest);
    out
}

fn sanitize_single_line(raw: &str) -> String {
    raw.replace(['\r', '\n', '\t'], " ")
}

fn extract_xml_repo_hash_comment(body: &str) -> Option<&str> {
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(inner) = trimmed
            .strip_prefix(XML_REPO_HASH_PREFIX)
            .and_then(|rest| rest.strip_suffix(XML_REPO_HASH_SUFFIX))
        {
            return Some(inner.trim());
        }
    }
    None
}

fn extract_xml_tag_text<'a>(body: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = start + body[start..].find(&close)?;
    Some(&body[start..end])
}

// ============================================================================
// macOS launchd LaunchAgent Scheduler
// ============================================================================

pub fn launchd_label(task_id: &str) -> String {
    format!("com.quotanap.resume.{}", sanitize_slug(task_id))
}

pub fn launchd_plist_filename(task_id: &str) -> String {
    format!("{}.plist", launchd_label(task_id))
}

pub fn launchd_agents_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join("Library").join("LaunchAgents"))
}

pub fn render_launchd_plist_with_offset(
    task_id: &str,
    resume_at_local: DateTime<FixedOffset>,
    resume_cmd: &[String],
) -> String {
    let rounded = if resume_at_local.second() > 0 || resume_at_local.nanosecond() > 0 {
        let truncated = resume_at_local
            .with_nanosecond(0)
            .unwrap_or(resume_at_local);
        truncated + ChronoDuration::seconds(60 - i64::from(truncated.second()))
    } else {
        resume_at_local
    };

    let label = escape_xml(&sanitize_single_line(&launchd_label(task_id)));
    let repo_opt = extract_repo_from_cmd(resume_cmd);
    let repo_comment = repo_opt
        .as_ref()
        .map(|repo| {
            format!(
                "{XML_REPO_HASH_PREFIX}{} {XML_REPO_HASH_SUFFIX}\n",
                crate::ipc::repo_hash(repo)
            )
        })
        .unwrap_or_default();

    let mut prog_args = String::new();
    for arg in resume_cmd {
        let clean = escape_xml(&arg.replace(['\r', '\n'], " "));
        prog_args.push_str(&format!("    <string>{clean}</string>\n"));
    }

    let working_dir_block = repo_opt
        .as_ref()
        .map(|repo| {
            let escaped = escape_xml(&sanitize_single_line(&repo.to_string_lossy()));
            format!("  <key>WorkingDirectory</key>\n  <string>{escaped}</string>\n")
        })
        .unwrap_or_default();

    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "{repo_comment}",
            "<dict>\n",
            "  <key>Label</key>\n",
            "  <string>{label}</string>\n",
            "  <key>ProgramArguments</key>\n",
            "  <array>\n",
            "{prog_args}",
            "  </array>\n",
            "{working_dir_block}",
            "  <key>StartCalendarInterval</key>\n",
            "  <dict>\n",
            "    <key>Month</key>\n",
            "    <integer>{month}</integer>\n",
            "    <key>Day</key>\n",
            "    <integer>{day}</integer>\n",
            "    <key>Hour</key>\n",
            "    <integer>{hour}</integer>\n",
            "    <key>Minute</key>\n",
            "    <integer>{minute}</integer>\n",
            "  </dict>\n",
            "  <key>RunAtLoad</key>\n",
            "  <false/>\n",
            "</dict>\n",
            "</plist>\n",
        ),
        repo_comment = repo_comment,
        label = label,
        prog_args = prog_args,
        working_dir_block = working_dir_block,
        month = rounded.month(),
        day = rounded.day(),
        hour = rounded.hour(),
        minute = rounded.minute(),
    )
}

pub fn render_launchd_plist(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
) -> String {
    let local_dt = resume_at.with_timezone(&Local).fixed_offset();
    render_launchd_plist_with_offset(task_id, local_dt, resume_cmd)
}

fn plist_matches_repo(body: &str, target_repo_hash: &str) -> bool {
    if let Some(hash) = extract_xml_repo_hash_comment(body) {
        return hash == target_repo_hash;
    }

    if let Some(wd_idx) = body.find("<key>WorkingDirectory</key>") {
        let tail = &body[wd_idx + "<key>WorkingDirectory</key>".len()..];
        if let Some(raw_wd) = extract_xml_tag_text(tail, "string") {
            let wd = unescape_xml(raw_wd);
            if !wd.trim().is_empty() {
                return crate::ipc::repo_hash(Path::new(&wd)) == target_repo_hash;
            }
        }
    }

    if let Some(pa_idx) = body.find("<key>ProgramArguments</key>") {
        let tail = &body[pa_idx + "<key>ProgramArguments</key>".len()..];
        if let Some(arr_inner) = extract_xml_tag_text(tail, "array") {
            let mut tokens = Vec::new();
            let mut cursor = arr_inner;
            while let Some(start_tag) = cursor.find("<string>") {
                let after_open = &cursor[start_tag + "<string>".len()..];
                let Some(end_tag) = after_open.find("</string>") else {
                    break;
                };
                tokens.push(unescape_xml(&after_open[..end_tag]));
                cursor = &after_open[end_tag + "</string>".len()..];
            }
            if let Some(repo) = extract_repo_from_cmd(&tokens) {
                return crate::ipc::repo_hash(&repo) == target_repo_hash;
            }
        }
    }

    false
}

pub async fn schedule_launchd_in_dir(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    dry_run: bool,
    dir_override: Option<&Path>,
) -> Result<String> {
    if resume_cmd.is_empty() {
        bail!("resume_cmd must not be empty");
    }

    let label = launchd_label(task_id);
    let plist_name = launchd_plist_filename(task_id);
    let plist_body = render_launchd_plist(task_id, resume_at, resume_cmd);

    if dry_run {
        eprintln!(
            "[quotanap] dry-run launchd agent {label} (StartCalendarInterval at {})",
            resume_at.to_rfc3339()
        );
        return Ok(plist_name);
    }

    #[cfg(not(target_os = "macos"))]
    if dir_override.is_none() {
        bail!("launchd wake scheduler requires macOS unless --wake-dir is set");
    }

    if let Some(ref repo_root) = extract_repo_from_cmd(resume_cmd) {
        let _ = cleanup_stale_launchd_for_repo_in_dir(repo_root, Some(task_id), dir_override).await;
    }

    let agents_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => launchd_agents_dir()?,
    };
    fs::create_dir_all(&agents_dir)
        .with_context(|| format!("failed to create {}", agents_dir.display()))?;

    let plist_path = agents_dir.join(&plist_name);

    #[cfg(target_os = "macos")]
    if dir_override.is_none() {
        let uid = current_uid_for_launchd();
        let target = format!("gui/{uid}/{label}");
        let _ = run_launchctl(&["bootout", &target]).await;
    }

    fs::write(&plist_path, plist_body)
        .with_context(|| format!("failed to write {}", plist_path.display()))?;

    #[cfg(target_os = "macos")]
    if dir_override.is_none() {
        let uid = current_uid_for_launchd();
        let domain = format!("gui/{uid}");
        let plist_str = plist_path.to_string_lossy().into_owned();
        run_launchctl(&["bootstrap", &domain, &plist_str]).await?;
    }

    Ok(plist_name)
}

pub async fn cleanup_stale_launchd_for_repo_in_dir(
    repo_root: &Path,
    keep_task_id: Option<&str>,
    dir_override: Option<&Path>,
) -> Result<Vec<String>> {
    #[cfg(not(target_os = "macos"))]
    if dir_override.is_none() {
        bail!("launchd wake cleanup requires macOS unless --wake-dir is set");
    }

    let agents_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => launchd_agents_dir()?,
    };
    if !agents_dir.exists() {
        return Ok(Vec::new());
    }

    let target_hash = crate::ipc::repo_hash(repo_root);
    let keep_filename = keep_task_id.map(launchd_plist_filename);

    let mut candidates = BTreeSet::new();
    for entry in fs::read_dir(&agents_dir)
        .with_context(|| format!("failed to read {}", agents_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with("com.quotanap.resume.") && name_str.ends_with(".plist") {
            candidates.insert(name_str.to_string());
        }
    }

    let mut removed = Vec::new();
    for filename in candidates {
        if keep_filename.as_deref() == Some(filename.as_str()) {
            continue;
        }
        let path = agents_dir.join(&filename);
        let body = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        if !plist_matches_repo(&body, &target_hash) {
            continue;
        }

        #[cfg(target_os = "macos")]
        if dir_override.is_none() {
            let label = filename.trim_end_matches(".plist");
            let uid = current_uid_for_launchd();
            let target = format!("gui/{uid}/{label}");
            let _ = run_launchctl(&["bootout", &target]).await;
        }

        if let Err(err) = fs::remove_file(&path)
            && err.kind() != ErrorKind::NotFound
        {
            return Err(err).with_context(|| format!("failed to remove {}", path.display()));
        }
        removed.push(filename);
    }

    Ok(removed)
}

pub async fn cleanup_launchd_in_dir(task_id: &str, dir_override: Option<&Path>) -> Result<bool> {
    #[cfg(not(target_os = "macos"))]
    if dir_override.is_none() {
        bail!("launchd wake cleanup requires macOS unless --wake-dir is set");
    }

    let agents_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => launchd_agents_dir()?,
    };
    let filename = launchd_plist_filename(task_id);
    let path = agents_dir.join(&filename);
    if !path.exists() {
        return Ok(false);
    }

    #[cfg(target_os = "macos")]
    if dir_override.is_none() {
        let label = launchd_label(task_id);
        let uid = current_uid_for_launchd();
        let target = format!("gui/{uid}/{label}");
        let _ = run_launchctl(&["bootout", &target]).await;
    }

    if let Err(err) = fs::remove_file(&path)
        && err.kind() != ErrorKind::NotFound
    {
        return Err(err).with_context(|| format!("failed to remove {}", path.display()));
    }
    Ok(true)
}

#[cfg(target_os = "macos")]
fn current_uid_for_launchd() -> u32 {
    if let Ok(uid) = std::env::var("UID")
        && let Ok(parsed) = uid.trim().parse::<u32>()
    {
        return parsed;
    }
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(501)
}

#[cfg(target_os = "macos")]
async fn run_launchctl(args: &[&str]) -> Result<()> {
    let child = Command::new("launchctl")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to execute launchctl {:?}", args))?;
    let out = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("launchctl {:?} timed out after 10s", args))?
        .with_context(|| format!("failed waiting for launchctl {:?}", args))?;
    if !out.status.success() {
        bail!(
            "launchctl {:?} failed ({}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

// ============================================================================
// Windows Task Scheduler XML Backend
// ============================================================================

pub fn windows_task_name(task_id: &str) -> String {
    format!("quotanap\\quotanap-resume-{}", sanitize_slug(task_id))
}

pub fn windows_task_filename(task_id: &str) -> String {
    format!("quotanap-resume-{}.xml", sanitize_slug(task_id))
}

pub fn windows_tasks_dir() -> Result<PathBuf> {
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return Ok(PathBuf::from(local).join("quotanap").join("tasks"));
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return Ok(PathBuf::from(profile)
            .join("AppData")
            .join("Local")
            .join("quotanap")
            .join("tasks"));
    }
    Ok(std::env::temp_dir().join("quotanap-tasks"))
}

pub fn windows_escape_arg(arg: &str) -> String {
    let sanitized = arg.replace(['\r', '\n'], " ");
    if sanitized.is_empty() {
        return "\"\"".to_string();
    }
    if !sanitized.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        return sanitized;
    }

    let mut out = String::with_capacity(sanitized.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in sanitized.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push(other);
                backslashes = 0;
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn parse_windows_cmd_tokens(cmdline: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = cmdline.chars().collect();
    let mut i = 0usize;
    let len = chars.len();

    while i < len {
        while i < len && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let mut token = String::new();
        let mut in_quotes = false;
        while i < len {
            let ch = chars[i];
            if !in_quotes && matches!(ch, ' ' | '\t') {
                break;
            }
            if ch == '\\' {
                let mut bs = 0usize;
                while i < len && chars[i] == '\\' {
                    bs += 1;
                    i += 1;
                }
                if i < len && chars[i] == '"' {
                    for _ in 0..(bs / 2) {
                        token.push('\\');
                    }
                    if bs % 2 == 1 {
                        token.push('"');
                        i += 1;
                    } else {
                        if in_quotes && i + 1 < len && chars[i + 1] == '"' {
                            token.push('"');
                            i += 2;
                        } else {
                            in_quotes = !in_quotes;
                            i += 1;
                        }
                    }
                } else {
                    for _ in 0..bs {
                        token.push('\\');
                    }
                }
            } else if ch == '"' {
                if in_quotes && i + 1 < len && chars[i + 1] == '"' {
                    token.push('"');
                    i += 2;
                } else {
                    in_quotes = !in_quotes;
                    i += 1;
                }
            } else {
                token.push(ch);
                i += 1;
            }
        }
        tokens.push(token);
    }

    tokens
}

pub fn render_windows_task_xml(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
) -> String {
    let repo_opt = extract_repo_from_cmd(resume_cmd);
    let repo_comment = repo_opt
        .as_ref()
        .map(|repo| {
            format!(
                "{XML_REPO_HASH_PREFIX}{} {XML_REPO_HASH_SUFFIX}\n",
                crate::ipc::repo_hash(repo)
            )
        })
        .unwrap_or_default();

    let safe_task_id = escape_xml(&sanitize_single_line(task_id));
    let start_boundary = resume_at.format("%Y-%m-%dT%H:%M:%SZ");

    let command_exe = resume_cmd
        .first()
        .map(|exe| escape_xml(&sanitize_single_line(exe)))
        .unwrap_or_default();
    let joined_args = if resume_cmd.len() > 1 {
        resume_cmd[1..]
            .iter()
            .map(|a| windows_escape_arg(a))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    let escaped_args = escape_xml(&joined_args);
    let args_line = if escaped_args.is_empty() {
        String::new()
    } else {
        format!("      <Arguments>{escaped_args}</Arguments>\n")
    };
    let working_dir_line = repo_opt
        .as_ref()
        .map(|repo| {
            let escaped = escape_xml(&sanitize_single_line(&repo.to_string_lossy()));
            format!("      <WorkingDirectory>{escaped}</WorkingDirectory>\n")
        })
        .unwrap_or_default();

    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "{repo_comment}",
            "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n",
            "  <RegistrationInfo>\n",
            "    <Description>quotanap resume for task {safe_task_id}</Description>\n",
            "  </RegistrationInfo>\n",
            "  <Triggers>\n",
            "    <TimeTrigger>\n",
            "      <StartBoundary>{start_boundary}</StartBoundary>\n",
            "      <Enabled>true</Enabled>\n",
            "    </TimeTrigger>\n",
            "  </Triggers>\n",
            "  <Principals>\n",
            "    <Principal id=\"Author\">\n",
            "      <LogonType>InteractiveToken</LogonType>\n",
            "      <RunLevel>LeastPrivilege</RunLevel>\n",
            "    </Principal>\n",
            "  </Principals>\n",
            "  <Settings>\n",
            "    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n",
            "    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n",
            "    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n",
            "    <AllowHardTerminate>true</AllowHardTerminate>\n",
            "    <StartWhenAvailable>true</StartWhenAvailable>\n",
            "    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n",
            "    <IdleSettings>\n",
            "      <StopOnIdleEnd>false</StopOnIdleEnd>\n",
            "      <RestartOnIdle>false</RestartOnIdle>\n",
            "    </IdleSettings>\n",
            "    <AllowStartOnDemand>true</AllowStartOnDemand>\n",
            "    <Enabled>true</Enabled>\n",
            "    <Hidden>false</Hidden>\n",
            "    <RunOnlyIfIdle>false</RunOnlyIfIdle>\n",
            "    <WakeToRun>true</WakeToRun>\n",
            "    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n",
            "    <Priority>7</Priority>\n",
            "    <RestartOnFailure>\n",
            "      <Interval>PT1M</Interval>\n",
            "      <Count>5</Count>\n",
            "    </RestartOnFailure>\n",
            "  </Settings>\n",
            "  <Actions Context=\"Author\">\n",
            "    <Exec>\n",
            "      <Command>{command_exe}</Command>\n",
            "{args_line}",
            "{working_dir_line}",
            "    </Exec>\n",
            "  </Actions>\n",
            "</Task>\n",
        ),
        repo_comment = repo_comment,
        safe_task_id = safe_task_id,
        start_boundary = start_boundary,
        command_exe = command_exe,
        args_line = args_line,
        working_dir_line = working_dir_line,
    )
}

fn xml_matches_repo(body: &str, target_repo_hash: &str) -> bool {
    if let Some(hash) = extract_xml_repo_hash_comment(body) {
        return hash == target_repo_hash;
    }

    if let Some(raw_wd) = extract_xml_tag_text(body, "WorkingDirectory") {
        let wd = unescape_xml(raw_wd);
        if !wd.trim().is_empty() {
            return crate::ipc::repo_hash(Path::new(&wd)) == target_repo_hash;
        }
    }

    if let Some(raw_args) = extract_xml_tag_text(body, "Arguments") {
        let decoded = unescape_xml(raw_args);
        let tokens = parse_windows_cmd_tokens(&decoded);
        if let Some(repo) = extract_repo_from_cmd(&tokens) {
            return crate::ipc::repo_hash(&repo) == target_repo_hash;
        }
    }

    false
}

pub async fn schedule_windows_task_in_dir(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    dry_run: bool,
    dir_override: Option<&Path>,
) -> Result<String> {
    if resume_cmd.is_empty() {
        bail!("resume_cmd must not be empty");
    }

    let task_name = windows_task_name(task_id);
    let filename = windows_task_filename(task_id);
    let xml_body = render_windows_task_xml(task_id, resume_at, resume_cmd);

    if dry_run {
        eprintln!(
            "[quotanap] dry-run Windows scheduled task {task_name} (StartBoundary={})",
            resume_at.format("%Y-%m-%dT%H:%M:%SZ")
        );
        return Ok(task_name);
    }

    #[cfg(not(target_os = "windows"))]
    if dir_override.is_none() {
        bail!("Windows Task Scheduler backend requires Windows unless --wake-dir is set");
    }

    if let Some(ref repo_root) = extract_repo_from_cmd(resume_cmd) {
        let _ = cleanup_stale_windows_tasks_for_repo_in_dir(repo_root, Some(task_id), dir_override)
            .await;
    }

    let tasks_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => windows_tasks_dir()?,
    };
    fs::create_dir_all(&tasks_dir)
        .with_context(|| format!("failed to create {}", tasks_dir.display()))?;

    let xml_path = tasks_dir.join(&filename);
    fs::write(&xml_path, xml_body)
        .with_context(|| format!("failed to write {}", xml_path.display()))?;

    #[cfg(target_os = "windows")]
    if dir_override.is_none() {
        let xml_str = xml_path.to_string_lossy().into_owned();
        run_schtasks(&["/Create", "/TN", &task_name, "/XML", &xml_str, "/F"]).await?;
    }

    Ok(if dir_override.is_some() {
        filename
    } else {
        task_name
    })
}

pub async fn cleanup_stale_windows_tasks_for_repo_in_dir(
    repo_root: &Path,
    keep_task_id: Option<&str>,
    dir_override: Option<&Path>,
) -> Result<Vec<String>> {
    #[cfg(not(target_os = "windows"))]
    if dir_override.is_none() {
        bail!("Windows Task Scheduler cleanup requires Windows unless --wake-dir is set");
    }

    let tasks_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => windows_tasks_dir()?,
    };
    if !tasks_dir.exists() {
        return Ok(Vec::new());
    }

    let target_hash = crate::ipc::repo_hash(repo_root);
    let keep_filename = keep_task_id.map(windows_task_filename);

    let mut candidates = BTreeSet::new();
    for entry in fs::read_dir(&tasks_dir)
        .with_context(|| format!("failed to read {}", tasks_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with("quotanap-resume-") && name_str.ends_with(".xml") {
            candidates.insert(name_str.to_string());
        }
    }

    let mut removed = Vec::new();
    for filename in candidates {
        if keep_filename.as_deref() == Some(filename.as_str()) {
            continue;
        }
        let path = tasks_dir.join(&filename);
        let body = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        if !xml_matches_repo(&body, &target_hash) {
            continue;
        }

        #[cfg(target_os = "windows")]
        if dir_override.is_none() {
            let stem = filename.trim_end_matches(".xml");
            let task_name = format!("quotanap\\{stem}");
            let _ = run_schtasks(&["/Delete", "/TN", &task_name, "/F"]).await;
        }

        if let Err(err) = fs::remove_file(&path)
            && err.kind() != ErrorKind::NotFound
        {
            return Err(err).with_context(|| format!("failed to remove {}", path.display()));
        }
        removed.push(filename);
    }

    Ok(removed)
}

pub async fn cleanup_windows_task_in_dir(
    task_id: &str,
    dir_override: Option<&Path>,
) -> Result<bool> {
    #[cfg(not(target_os = "windows"))]
    if dir_override.is_none() {
        bail!("Windows Task Scheduler cleanup requires Windows unless --wake-dir is set");
    }

    let tasks_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => windows_tasks_dir()?,
    };
    let filename = windows_task_filename(task_id);
    let path = tasks_dir.join(&filename);
    if !path.exists() {
        return Ok(false);
    }

    #[cfg(target_os = "windows")]
    if dir_override.is_none() {
        let task_name = windows_task_name(task_id);
        let _ = run_schtasks(&["/Delete", "/TN", &task_name, "/F"]).await;
    }

    if let Err(err) = fs::remove_file(&path)
        && err.kind() != ErrorKind::NotFound
    {
        return Err(err).with_context(|| format!("failed to remove {}", path.display()));
    }
    Ok(true)
}

#[cfg(target_os = "windows")]
async fn run_schtasks(args: &[&str]) -> Result<()> {
    let child = Command::new("schtasks.exe")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to execute schtasks.exe {:?}", args))?;
    let out = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("schtasks.exe {:?} timed out after 10s", args))?
        .with_context(|| format!("failed waiting for schtasks.exe {:?}", args))?;
    if !out.status.success() {
        bail!(
            "schtasks.exe {:?} failed ({}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

// ============================================================================
// Unified Cross-Platform Wake Scheduler Dispatch
// ============================================================================

pub async fn schedule_wake_in_dir(
    backend: ResolvedWakeBackend,
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
    notify_cmd: &[String],
    dry_run: bool,
    dir_override: Option<&Path>,
) -> Result<String> {
    match backend {
        ResolvedWakeBackend::Systemd => {
            schedule_systemd_with_notify_in_dir(
                task_id,
                resume_at,
                resume_cmd,
                notify_cmd,
                dry_run,
                dir_override,
            )
            .await
        }
        ResolvedWakeBackend::Launchd => {
            schedule_launchd_in_dir(task_id, resume_at, resume_cmd, dry_run, dir_override).await
        }
        ResolvedWakeBackend::WindowsTaskScheduler => {
            schedule_windows_task_in_dir(task_id, resume_at, resume_cmd, dry_run, dir_override)
                .await
        }
    }
}

pub async fn cleanup_stale_wake_for_repo_in_dir(
    backend: ResolvedWakeBackend,
    repo_root: &Path,
    keep_task_id: Option<&str>,
    dir_override: Option<&Path>,
    reload_daemon: bool,
) -> Result<Vec<String>> {
    match backend {
        ResolvedWakeBackend::Systemd => {
            cleanup_stale_systemd_for_repo_in_dir(
                repo_root,
                keep_task_id,
                dir_override,
                reload_daemon,
            )
            .await
        }
        ResolvedWakeBackend::Launchd => {
            cleanup_stale_launchd_for_repo_in_dir(repo_root, keep_task_id, dir_override).await
        }
        ResolvedWakeBackend::WindowsTaskScheduler => {
            cleanup_stale_windows_tasks_for_repo_in_dir(repo_root, keep_task_id, dir_override).await
        }
    }
}

pub async fn cleanup_wake_in_dir(
    backend: ResolvedWakeBackend,
    task_id: &str,
    dir_override: Option<&Path>,
) -> Result<bool> {
    match backend {
        ResolvedWakeBackend::Systemd => cleanup_systemd_in_dir(task_id, dir_override).await,
        ResolvedWakeBackend::Launchd => cleanup_launchd_in_dir(task_id, dir_override).await,
        ResolvedWakeBackend::WindowsTaskScheduler => {
            cleanup_windows_task_in_dir(task_id, dir_override).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn formats_calendar_in_utc() {
        let dt = DateTime::parse_from_rfc3339("2026-12-05T04:05:54Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(format_systemd_calendar(dt), "2026-12-05 04:05:54 UTC");
    }

    #[test]
    fn shell_escape_arg_handles_empty_percent_quotes_and_newlines() {
        assert_eq!(shell_escape_arg(""), "\"\"");
        assert_eq!(shell_escape_arg("/usr/bin/quotanap"), "/usr/bin/quotanap");
        assert_eq!(shell_escape_arg("100%done"), "\"100%%done\"");
        assert_eq!(
            shell_escape_arg("a\\b\"c%n\nd\re"),
            "\"a\\\\b\\\"c%%n d e\""
        );
    }

    #[test]
    fn render_unit_files_sanitizes_task_id_in_description() {
        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd = vec!["/bin/true".to_string(), "".to_string(), "x%y".to_string()];
        let (service, timer) = render_unit_files("task%1\nExecStart=evil\r", dt, &cmd);
        assert!(service.contains("Description=quotanap resume for task task%%1 ExecStart=evil \n"));
        assert!(
            timer.contains("Description=quotanap wake timer for task task%%1 ExecStart=evil \n")
        );
        assert!(service.contains("ExecStart=/bin/true \"\" \"x%%y\"\n"));

        let (svc_bs, tmr_bs) = render_unit_files("task-trailing\\", dt, &cmd);
        assert!(svc_bs.contains("Description=quotanap resume for task task-trailing\n"));
        assert!(tmr_bs.contains("Description=quotanap wake timer for task task-trailing\n"));
    }

    #[tokio::test]
    async fn writes_and_cleans_up_persistent_service_and_timer_units() {
        let tmp = TempDir::new().unwrap();
        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd = vec![
            "/usr/local/bin/quotanap".to_string(),
            "run".to_string(),
            "--handoff".to_string(),
            "/tmp/my handoff.json".to_string(),
        ];

        assert!(
            !cleanup_systemd_in_dir("Task 99", Some(tmp.path()))
                .await
                .unwrap()
        );

        let unit = schedule_systemd_in_dir("Task 99", dt, &cmd, false, Some(tmp.path()))
            .await
            .unwrap();
        assert_eq!(unit, "quotanap-resume-task-99.timer");

        let timer_path = tmp.path().join("quotanap-resume-task-99.timer");
        let service_path = tmp.path().join("quotanap-resume-task-99.service");

        let timer = fs::read_to_string(&timer_path).unwrap();
        assert!(timer.contains("Persistent=true"));
        assert!(timer.contains("OnCalendar=2099-01-01 05:02:00 UTC"));

        let service = fs::read_to_string(&service_path).unwrap();
        assert!(service.contains("\"/tmp/my handoff.json\""));

        assert!(
            cleanup_systemd_in_dir("Task 99", Some(tmp.path()))
                .await
                .unwrap()
        );
        assert!(!timer_path.exists());
        assert!(!service_path.exists());
        assert!(
            !cleanup_systemd_in_dir("Task 99", Some(tmp.path()))
                .await
                .unwrap()
        );
    }

    #[test]
    fn build_resume_cmd_emits_required_and_optional_flags() {
        let base_spec = ResumeCmdSpec {
            handoff: PathBuf::from("/tmp/h.json"),
            repo: PathBuf::from("/tmp/repo"),
            model: "gemini-4-neon-medium".to_string(),
            fallback_model: None,
            mode: "accept-edits".to_string(),
            yellow: 0.2,
            red: 0.08,
            resume_buffer_secs: 120,
            double_check: false,
            max_consecutive_errors: 3,
            max_turn_tokens: None,
            turn_timeout_secs: 900,
            allow_main: false,
            loop_mode: false,
            max_slices: 20,
            cooldown_secs: 2,
            agy_bin: "agy".to_string(),
        };

        let minimal = build_resume_cmd("/bin/quotanap", &base_spec);
        assert!(minimal.contains(&"--schedule-systemd".to_string()));
        assert!(!minimal.contains(&"--double-check".to_string()));
        assert!(!minimal.contains(&"--max-turn-tokens".to_string()));
        assert!(!minimal.contains(&"--fallback-model".to_string()));
        assert!(!minimal.contains(&"--allow-main".to_string()));
        assert!(!minimal.contains(&"--loop".to_string()));
        assert!(!minimal.contains(&"--max-slices".to_string()));

        let full_spec = ResumeCmdSpec {
            fallback_model: Some("gemini-flash".to_string()),
            double_check: true,
            max_turn_tokens: Some(50_000),
            allow_main: true,
            loop_mode: true,
            max_slices: 12,
            ..base_spec
        };
        let full = build_resume_cmd("/bin/quotanap", &full_spec);
        assert!(full.contains(&"--double-check".to_string()));
        assert!(full.windows(2).any(|w| w == ["--max-turn-tokens", "50000"]));
        assert!(
            full.windows(2)
                .any(|w| w == ["--fallback-model", "gemini-flash"])
        );
        assert!(full.contains(&"--allow-main".to_string()));
        assert!(full.contains(&"--loop".to_string()));
        assert!(full.windows(2).any(|w| w == ["--max-slices", "12"]));
    }

    #[test]
    fn render_unit_files_with_notify_escapes_percent_and_emits_exec_start_pre() {
        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let resume_cmd = vec![
            "/bin/quotanap".to_string(),
            "run".to_string(),
            "--handoff".to_string(),
            "/tmp/100%repo/.quotanap/handoff.json".to_string(),
        ];
        let notify_cmd = build_notify_cmd(
            "notify-send",
            "quotanap wake 100%",
            "Line1\nLine2\rQuota refreshed",
        );

        let (service, timer) = render_unit_files_with_notify("demo", dt, &resume_cmd, &notify_cmd);
        assert!(service.contains("ExecStartPre=-/usr/bin/env notify-send -a quotanap \"quotanap wake 100%%\" \"Line1 Line2 Quota refreshed\"\n"));
        assert!(service.contains(
            "ExecStart=/bin/quotanap run --handoff \"/tmp/100%%repo/.quotanap/handoff.json\"\n"
        ));
        assert!(timer.contains("Persistent=true"));
        assert!(timer.contains("OnCalendar=2099-01-01 05:02:00 UTC"));
    }

    #[tokio::test]
    async fn notify_desktop_none_and_missing_bin_fail_open_without_blocking() {
        notify_desktop(None, "Title", "Body").await.unwrap();
        notify_desktop(Some("/nonexistent/notify-send-missing"), "Title", "Body")
            .await
            .unwrap();
        notify_desktop(Some("   "), "Title", "Body").await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notify_desktop_degrades_gracefully_and_invokes_mock_bin() {
        // Missing binary -> Ok(())
        notify_desktop(Some("/nonexistent/notify-send-missing"), "Title", "Body")
            .await
            .unwrap();

        // Failing binary -> Ok(())
        notify_desktop(Some("false"), "Title", "Body")
            .await
            .unwrap();

        // Mock binary receives expected args
        let tmp = TempDir::new().unwrap();
        let log = tmp.path().join("notify.log");
        let script = tmp.path().join("mock-notify.sh");
        let script_tmp = tmp
            .path()
            .join(format!(".mock-notify.{}.tmp", std::process::id()));
        {
            use std::io::Write;
            let mut f = fs::File::create(&script_tmp).unwrap();
            writeln!(
                f,
                "#!/usr/bin/env bash\nprintf '%s\\n' \"$@\" > \"{}\"",
                log.display()
            )
            .unwrap();
            f.sync_all().unwrap();
        }
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_tmp).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_tmp, perms).unwrap();
        fs::rename(&script_tmp, &script).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        notify_desktop(
            Some(script.to_str().unwrap()),
            "Quota Reset",
            "Resuming task",
        )
        .await
        .unwrap();

        let recorded = fs::read_to_string(&log).unwrap();
        assert_eq!(recorded, "-a\nquotanap\nQuota Reset\nResuming task\n");
    }

    #[test]
    fn build_resume_cmd_with_overrides_forwards_permission_flags_cleanly() {
        let spec = ResumeCmdSpec {
            handoff: PathBuf::from("/tmp/h.json"),
            repo: PathBuf::from("/tmp/repo"),
            model: "gemini-4-neon-medium".to_string(),
            fallback_model: None,
            mode: "accept-edits".to_string(),
            yellow: 0.2,
            red: 0.08,
            resume_buffer_secs: 120,
            double_check: false,
            max_consecutive_errors: 3,
            max_turn_tokens: None,
            turn_timeout_secs: 900,
            allow_main: false,
            loop_mode: false,
            max_slices: 20,
            cooldown_secs: 2,
            agy_bin: "agy".to_string(),
        };

        let none_cmd = build_resume_cmd_with_overrides(
            "/bin/quotanap",
            &spec,
            &BurnPolicyCliOverrides::default(),
        );
        assert!(!none_cmd.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!none_cmd.contains(&"--no-skip-permissions".to_string()));

        let skip_cmd = build_resume_cmd_with_overrides(
            "/bin/quotanap",
            &spec,
            &BurnPolicyCliOverrides {
                dangerously_skip_permissions: Some(true),
                ..Default::default()
            },
        );
        assert!(skip_cmd.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!skip_cmd.contains(&"--no-skip-permissions".to_string()));

        let no_skip_cmd = build_resume_cmd_with_overrides(
            "/bin/quotanap",
            &spec,
            &BurnPolicyCliOverrides {
                dangerously_skip_permissions: Some(false),
                ..Default::default()
            },
        );
        assert!(!no_skip_cmd.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(no_skip_cmd.contains(&"--no-skip-permissions".to_string()));
        assert!(!no_skip_cmd.contains(&"--min-burn-window-secs".to_string()));

        let window_cmd = build_resume_cmd_with_overrides(
            "/bin/quotanap",
            &spec,
            &BurnPolicyCliOverrides {
                min_burn_window_secs: Some(45),
                ..Default::default()
            },
        );
        let idx = window_cmd
            .iter()
            .position(|arg| arg == "--min-burn-window-secs")
            .expect("expected --min-burn-window-secs flag in resume cmd");
        assert_eq!(window_cmd.get(idx + 1).map(String::as_str), Some("45"));
    }

    #[test]
    fn render_unit_files_emits_restart_and_start_limit_directives() {
        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd = vec![
            "/bin/quotanap".to_string(),
            "run".to_string(),
            "--repo".to_string(),
            "/tmp/demo-repo".to_string(),
        ];
        let (service, timer) = render_unit_files_with_notify("demo", dt, &cmd, &[]);
        assert!(service.contains("StartLimitIntervalSec=600\n"));
        assert!(service.contains("StartLimitBurst=5\n"));
        assert!(service.contains("Restart=on-failure\n"));
        assert!(service.contains("RestartSec=30s\n"));
        assert!(service.contains("# quotanap-repo-hash="));
        assert!(timer.contains("# quotanap-repo-hash="));
    }

    #[tokio::test]
    async fn schedule_and_cleanup_remove_stale_same_repo_timers_only() {
        let tmp = TempDir::new().unwrap();
        let unit_dir = tmp.path().join("systemd");
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let repo_special = if cfg!(windows) {
            tmp.path().join("my '100%' repo")
        } else {
            tmp.path().join("my \"100%\" repo")
        };
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        fs::create_dir_all(&repo_special).unwrap();

        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd_for = |repo: &Path| {
            vec![
                "/bin/quotanap".to_string(),
                "run".to_string(),
                "--handoff".to_string(),
                repo.join(".quotanap/handoff.json")
                    .to_string_lossy()
                    .into_owned(),
                "--repo".to_string(),
                repo.to_string_lossy().into_owned(),
            ]
        };

        // Schedule task-a for repo_a and task-b for repo_b
        schedule_systemd_in_dir("task-a", dt, &cmd_for(&repo_a), false, Some(&unit_dir))
            .await
            .unwrap();
        schedule_systemd_in_dir("task-b", dt, &cmd_for(&repo_b), false, Some(&unit_dir))
            .await
            .unwrap();
        assert!(unit_dir.join("quotanap-resume-task-a.timer").exists());
        assert!(unit_dir.join("quotanap-resume-task-b.timer").exists());

        // Write unattributed foreign unit and unrelated user unit
        fs::write(
            unit_dir.join("quotanap-resume-foreign.service"),
            "[Unit]\nDescription=foreign\n[Service]\nExecStart=/bin/true\n",
        )
        .unwrap();
        fs::write(
            unit_dir.join("quotanap-resume-foreign.timer"),
            "[Unit]\nDescription=foreign\n[Timer]\nPersistent=true\n",
        )
        .unwrap();
        fs::write(unit_dir.join("user-backup.timer"), "[Timer]\n").unwrap();

        // dry_run must NOT remove stale task-a
        schedule_systemd_in_dir("task-a2", dt, &cmd_for(&repo_a), true, Some(&unit_dir))
            .await
            .unwrap();
        assert!(unit_dir.join("quotanap-resume-task-a.timer").exists());

        // Scheduling task-a2 for repo_a removes task-a, leaves task-b, foreign, and user-backup intact
        schedule_systemd_in_dir("task-a2", dt, &cmd_for(&repo_a), false, Some(&unit_dir))
            .await
            .unwrap();
        assert!(!unit_dir.join("quotanap-resume-task-a.timer").exists());
        assert!(!unit_dir.join("quotanap-resume-task-a.service").exists());
        assert!(unit_dir.join("quotanap-resume-task-a2.timer").exists());
        assert!(unit_dir.join("quotanap-resume-task-b.timer").exists());
        assert!(unit_dir.join("quotanap-resume-foreign.timer").exists());
        assert!(unit_dir.join("user-backup.timer").exists());

        // Orphaned .timer (no .service) tagged with repo_a hash is cleaned up too
        fs::remove_file(unit_dir.join("quotanap-resume-task-a2.service")).unwrap();
        let removed = cleanup_stale_systemd_for_repo_in_dir(&repo_a, None, Some(&unit_dir), false)
            .await
            .unwrap();
        assert_eq!(removed, vec!["quotanap-resume-task-a2.timer".to_string()]);
        assert!(!unit_dir.join("quotanap-resume-task-a2.timer").exists());
        assert!(unit_dir.join("quotanap-resume-task-b.timer").exists());

        // Legacy ExecStart= unit without hash comment is matched via escaped --repo parsing
        let escaped_special = shell_escape_arg(repo_special.to_str().unwrap());
        fs::write(
            unit_dir.join("quotanap-resume-legacy.service"),
            format!("[Unit]\nDescription=legacy\n[Service]\nExecStart=/bin/quotanap run --repo {escaped_special}\n"),
        )
        .unwrap();
        fs::write(
            unit_dir.join("quotanap-resume-legacy.timer"),
            "[Unit]\nDescription=legacy\n[Timer]\nPersistent=true\n",
        )
        .unwrap();

        schedule_systemd_in_dir(
            "modern-special",
            dt,
            &cmd_for(&repo_special),
            false,
            Some(&unit_dir),
        )
        .await
        .unwrap();
        assert!(!unit_dir.join("quotanap-resume-legacy.service").exists());
        assert!(!unit_dir.join("quotanap-resume-legacy.timer").exists());
        assert!(
            unit_dir
                .join("quotanap-resume-modern-special.timer")
                .exists()
        );
        assert!(unit_dir.join("quotanap-resume-task-b.timer").exists());
        assert!(unit_dir.join("quotanap-resume-foreign.timer").exists());
        assert!(unit_dir.join("user-backup.timer").exists());
    }

    #[test]
    fn render_launchd_plist_formats_calendar_rounds_up_seconds_and_escapes_xml() {
        let cmd = vec![
            "/usr/local/bin/quotanap".to_string(),
            "run".to_string(),
            "--handoff".to_string(),
            "/tmp/my & <repo>/.quotanap/handoff.json".to_string(),
            "--repo".to_string(),
            "/tmp/my & <repo>".to_string(),
        ];

        // Exact minute boundary (second == 0) does not round up
        let dt_exact = DateTime::parse_from_rfc3339("2099-01-01T05:02:00-05:00").unwrap();
        let plist_exact = render_launchd_plist_with_offset("task & <1>", dt_exact, &cmd);
        assert!(plist_exact.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(plist_exact.contains("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\""));
        assert!(plist_exact.contains("<!-- quotanap-repo-hash="));
        assert!(
            plist_exact.contains("<key>Label</key>\n  <string>com.quotanap.resume.task-1</string>")
        );
        assert!(
            plist_exact
                .contains("<string>/tmp/my &amp; &lt;repo&gt;/.quotanap/handoff.json</string>")
        );
        assert!(plist_exact.contains("<key>StartCalendarInterval</key>"));
        assert!(plist_exact.contains("<key>Month</key>\n    <integer>1</integer>"));
        assert!(plist_exact.contains("<key>Day</key>\n    <integer>1</integer>"));
        assert!(plist_exact.contains("<key>Hour</key>\n    <integer>5</integer>"));
        assert!(plist_exact.contains("<key>Minute</key>\n    <integer>2</integer>"));
        assert!(!plist_exact.contains("<key>Year</key>"));
        assert!(!plist_exact.contains("<key>Second</key>"));
        assert!(plist_exact.contains("<key>RunAtLoad</key>\n  <false/>"));

        // Non-zero seconds round up so launchd never fires early
        let dt_sec = DateTime::parse_from_rfc3339("2099-01-01T05:02:01-05:00").unwrap();
        let plist_sec = render_launchd_plist_with_offset("demo", dt_sec, &cmd);
        assert!(plist_sec.contains("<key>Hour</key>\n    <integer>5</integer>"));
        assert!(plist_sec.contains("<key>Minute</key>\n    <integer>3</integer>"));

        // Midnight rollover rounds Hour=0, Minute=0, Day=2
        let dt_roll = DateTime::parse_from_rfc3339("2099-01-01T23:59:30-05:00").unwrap();
        let plist_roll = render_launchd_plist_with_offset("demo", dt_roll, &cmd);
        assert!(plist_roll.contains("<key>Day</key>\n    <integer>2</integer>"));
        assert!(plist_roll.contains("<key>Hour</key>\n    <integer>0</integer>"));
        assert!(plist_roll.contains("<key>Minute</key>\n    <integer>0</integer>"));
    }

    #[tokio::test]
    async fn schedule_and_cleanup_launchd_plists_in_dir_respects_repo_isolation() {
        let tmp = TempDir::new().unwrap();
        let agents_dir = tmp.path().join("LaunchAgents");
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let repo_legacy = tmp.path().join("repo & legacy");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        fs::create_dir_all(&repo_legacy).unwrap();

        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd_for = |repo: &Path| {
            vec![
                "/bin/quotanap".to_string(),
                "run".to_string(),
                "--handoff".to_string(),
                repo.join(".quotanap/handoff.json")
                    .to_string_lossy()
                    .into_owned(),
                "--repo".to_string(),
                repo.to_string_lossy().into_owned(),
            ]
        };

        let unit_a =
            schedule_launchd_in_dir("task-a", dt, &cmd_for(&repo_a), false, Some(&agents_dir))
                .await
                .unwrap();
        assert_eq!(unit_a, "com.quotanap.resume.task-a.plist");
        schedule_launchd_in_dir("task-b", dt, &cmd_for(&repo_b), false, Some(&agents_dir))
            .await
            .unwrap();

        // Foreign and non-quotanap plists
        fs::write(
            agents_dir.join("com.quotanap.resume.foreign.plist"),
            "<plist><dict><key>Label</key><string>foreign</string></dict></plist>",
        )
        .unwrap();
        fs::write(agents_dir.join("com.apple.unrelated.plist"), "<plist/>").unwrap();

        // dry_run does not delete task-a
        schedule_launchd_in_dir("task-a2", dt, &cmd_for(&repo_a), true, Some(&agents_dir))
            .await
            .unwrap();
        assert!(agents_dir.join("com.quotanap.resume.task-a.plist").exists());

        // Scheduling task-a2 cleans task-a only
        schedule_launchd_in_dir("task-a2", dt, &cmd_for(&repo_a), false, Some(&agents_dir))
            .await
            .unwrap();
        assert!(!agents_dir.join("com.quotanap.resume.task-a.plist").exists());
        assert!(
            agents_dir
                .join("com.quotanap.resume.task-a2.plist")
                .exists()
        );
        assert!(agents_dir.join("com.quotanap.resume.task-b.plist").exists());
        assert!(
            agents_dir
                .join("com.quotanap.resume.foreign.plist")
                .exists()
        );
        assert!(agents_dir.join("com.apple.unrelated.plist").exists());

        // Legacy plist without hash comment is matched via XML-unescaped ProgramArguments --repo
        let escaped_legacy = escape_xml(&repo_legacy.to_string_lossy());
        fs::write(
            agents_dir.join("com.quotanap.resume.legacy.plist"),
            format!(
                "<plist><dict><key>ProgramArguments</key><array><string>/bin/quotanap</string><string>run</string><string>--repo</string><string>{escaped_legacy}</string></array></dict></plist>"
            ),
        )
        .unwrap();
        schedule_launchd_in_dir(
            "modern-legacy",
            dt,
            &cmd_for(&repo_legacy),
            false,
            Some(&agents_dir),
        )
        .await
        .unwrap();
        assert!(!agents_dir.join("com.quotanap.resume.legacy.plist").exists());
        assert!(
            agents_dir
                .join("com.quotanap.resume.modern-legacy.plist")
                .exists()
        );

        assert!(
            cleanup_launchd_in_dir("task-a2", Some(&agents_dir))
                .await
                .unwrap()
        );
        assert!(
            !cleanup_launchd_in_dir("task-a2", Some(&agents_dir))
                .await
                .unwrap()
        );
    }

    #[test]
    fn windows_escape_arg_and_parser_roundtrip_edge_cases() {
        let cases = vec![
            "".to_string(),
            "run".to_string(),
            r"C:\repo\handoff.json".to_string(),
            r"C:\my repo\".to_string(),
            r#"say "hello" \world\"#.to_string(),
            "xml & <tag> 'quote'".to_string(),
        ];
        let joined = cases
            .iter()
            .map(|a| windows_escape_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        let parsed = parse_windows_cmd_tokens(&joined);
        assert_eq!(parsed, cases);

        assert_eq!(windows_escape_arg(""), "\"\"");
        assert_eq!(windows_escape_arg(r"C:\my repo\"), r#""C:\my repo\\""#);
    }

    #[test]
    fn render_windows_task_xml_includes_required_schema_and_escapes_args() {
        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd = vec![
            r"C:\Program Files\quotanap\quotanap.exe".to_string(),
            "run".to_string(),
            "--handoff".to_string(),
            r"C:\my & <repo>\.quotanap\handoff.json".to_string(),
            "--repo".to_string(),
            r"C:\my & <repo>\".to_string(),
        ];
        let xml = render_windows_task_xml("win & <1>", dt, &cmd);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(xml.contains("<!-- quotanap-repo-hash="));
        assert!(xml.contains("<StartBoundary>2099-01-01T05:02:00Z</StartBoundary>"));
        assert!(xml.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
        assert!(xml.contains("<WakeToRun>true</WakeToRun>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<RestartOnFailure>\n      <Interval>PT1M</Interval>\n      <Count>5</Count>\n    </RestartOnFailure>"));
        assert!(xml.contains(r"<Command>C:\Program Files\quotanap\quotanap.exe</Command>"));
        assert!(xml.contains("<WorkingDirectory>C:\\my &amp; &lt;repo&gt;\\</WorkingDirectory>"));
        assert!(xml.contains("&amp; &lt;repo&gt;\\\\"));
    }

    #[tokio::test]
    async fn schedule_and_cleanup_windows_tasks_in_dir_respects_repo_isolation() {
        let tmp = TempDir::new().unwrap();
        let tasks_dir = tmp.path().join("tasks");
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let repo_legacy = tmp.path().join("repo with space");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        fs::create_dir_all(&repo_legacy).unwrap();

        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd_for = |repo: &Path| {
            vec![
                r"C:\bin\quotanap.exe".to_string(),
                "run".to_string(),
                "--handoff".to_string(),
                repo.join(".quotanap/handoff.json")
                    .to_string_lossy()
                    .into_owned(),
                "--repo".to_string(),
                repo.to_string_lossy().into_owned(),
            ]
        };

        let unit_a =
            schedule_windows_task_in_dir("task-a", dt, &cmd_for(&repo_a), false, Some(&tasks_dir))
                .await
                .unwrap();
        assert_eq!(unit_a, "quotanap-resume-task-a.xml");
        schedule_windows_task_in_dir("task-b", dt, &cmd_for(&repo_b), false, Some(&tasks_dir))
            .await
            .unwrap();

        fs::write(
            tasks_dir.join("quotanap-resume-foreign.xml"),
            "<Task><Actions><Exec><Command>cmd.exe</Command></Exec></Actions></Task>",
        )
        .unwrap();

        // dry_run leaves task-a intact and returns task name
        let dry_name =
            schedule_windows_task_in_dir("task-a2", dt, &cmd_for(&repo_a), true, Some(&tasks_dir))
                .await
                .unwrap();
        assert_eq!(dry_name, r"quotanap\quotanap-resume-task-a2");
        assert!(tasks_dir.join("quotanap-resume-task-a.xml").exists());

        schedule_windows_task_in_dir("task-a2", dt, &cmd_for(&repo_a), false, Some(&tasks_dir))
            .await
            .unwrap();
        assert!(!tasks_dir.join("quotanap-resume-task-a.xml").exists());
        assert!(tasks_dir.join("quotanap-resume-task-a2.xml").exists());
        assert!(tasks_dir.join("quotanap-resume-task-b.xml").exists());
        assert!(tasks_dir.join("quotanap-resume-foreign.xml").exists());

        // Legacy XML without hash comment matched via <Arguments>
        let legacy_args = escape_xml(&format!(
            "run --repo {}",
            windows_escape_arg(&repo_legacy.to_string_lossy())
        ));
        fs::write(
            tasks_dir.join("quotanap-resume-legacy.xml"),
            format!("<Task><Actions><Exec><Command>quotanap.exe</Command><Arguments>{legacy_args}</Arguments></Exec></Actions></Task>"),
        )
        .unwrap();
        schedule_windows_task_in_dir(
            "modern-legacy",
            dt,
            &cmd_for(&repo_legacy),
            false,
            Some(&tasks_dir),
        )
        .await
        .unwrap();
        assert!(!tasks_dir.join("quotanap-resume-legacy.xml").exists());
        assert!(tasks_dir.join("quotanap-resume-modern-legacy.xml").exists());

        assert!(
            cleanup_windows_task_in_dir("task-a2", Some(&tasks_dir))
                .await
                .unwrap()
        );
        assert!(
            !cleanup_windows_task_in_dir("task-a2", Some(&tasks_dir))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn unified_wake_backend_dispatches_and_rejects_foreign_live_os_daemons() {
        assert_eq!(WakeBackend::Auto.resolve(), native_wake_backend());
        assert_eq!(WakeBackend::Systemd.resolve(), ResolvedWakeBackend::Systemd);
        assert_eq!(WakeBackend::Launchd.resolve(), ResolvedWakeBackend::Launchd);
        assert_eq!(
            WakeBackend::WindowsTaskScheduler.resolve(),
            ResolvedWakeBackend::WindowsTaskScheduler
        );

        let dt = DateTime::parse_from_rfc3339("2099-01-01T05:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cmd = vec![
            "/bin/quotanap".to_string(),
            "run".to_string(),
            "--repo".to_string(),
            "/tmp/demo".to_string(),
        ];

        let foreign_backend = if cfg!(target_os = "macos") {
            ResolvedWakeBackend::WindowsTaskScheduler
        } else {
            ResolvedWakeBackend::Launchd
        };
        let err = schedule_wake_in_dir(foreign_backend, "demo", dt, &cmd, &[], false, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("requires"),
            "unexpected foreign backend error: {err:#}"
        );
    }
}
