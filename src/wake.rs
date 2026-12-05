use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use tokio::process::Command;

use crate::git::sanitize_slug;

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

pub fn render_unit_files(
    task_id: &str,
    resume_at: DateTime<Utc>,
    resume_cmd: &[String],
) -> (String, String) {
    let exec_start = resume_cmd
        .iter()
        .map(|a| shell_escape_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let on_calendar = format_systemd_calendar(resume_at);
    let safe_task_id = task_id.replace('%', "%%").replace(['\r', '\n'], " ");

    let service = format!(
        "[Unit]\n\
         Description=quotanap resume for task {safe_task_id}\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={exec_start}\n"
    );

    let timer = format!(
        "[Unit]\n\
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
    if resume_cmd.is_empty() {
        bail!("resume_cmd must not be empty");
    }

    let base = unit_base_name(task_id);
    let timer_unit = format!("{base}.timer");
    let (service_body, timer_body) = render_unit_files(task_id, resume_at, resume_cmd);

    if dry_run {
        eprintln!(
            "[quotanap] dry-run persistent timer {timer_unit} (OnCalendar={})",
            format_systemd_calendar(resume_at)
        );
        return Ok(timer_unit);
    }

    let unit_dir = match dir_override {
        Some(p) => p.to_path_buf(),
        None => systemd_user_dir()?,
    };
    fs::create_dir_all(&unit_dir)
        .with_context(|| format!("failed to create {}", unit_dir.display()))?;

    let service_path = unit_dir.join(format!("{base}.service"));
    let timer_path = unit_dir.join(&timer_unit);
    fs::write(&service_path, service_body)
        .with_context(|| format!("failed to write {}", service_path.display()))?;
    fs::write(&timer_path, timer_body)
        .with_context(|| format!("failed to write {}", timer_path.display()))?;

    if dir_override.is_none() {
        run_systemctl(&["--user", "daemon-reload"]).await?;
        run_systemctl(&["--user", "enable", "--now", &timer_unit]).await?;
    }

    Ok(timer_unit)
}

/// Disables and removes any persistent resume timer/service for `task_id` in `dir_override`
/// (or the default systemd user directory when `dir_override` is `None`).
/// Returns `Ok(true)` if at least one unit file existed and was removed, or `Ok(false)` otherwise.
pub async fn cleanup_systemd_in_dir(task_id: &str, dir_override: Option<&Path>) -> Result<bool> {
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

    if dir_override.is_none() {
        let _ = run_systemctl(&["--user", "disable", "--now", &timer_unit]).await;
    }

    for path in [&timer_path, &service_path] {
        if let Err(err) = fs::remove_file(path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err).with_context(|| format!("failed to remove {}", path.display()));
        }
    }

    if dir_override.is_none() {
        let _ = run_systemctl(&["--user", "daemon-reload"]).await;
    }

    Ok(true)
}

/// Disables and removes any persistent resume timer/service for `task_id` once completed.
pub async fn cleanup_systemd(task_id: &str) {
    let _ = cleanup_systemd_in_dir(task_id, None).await;
}

async fn run_systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .await
        .with_context(|| format!("failed to execute systemctl {:?}", args))?;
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
}
