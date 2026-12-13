#![cfg(unix)]

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

pub fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_quotanap")
}

pub fn expected_socket_path(runtime_dir: &Path, repo_root: &Path) -> PathBuf {
    quotanap::ipc::watch_socket_path(runtime_dir, repo_root)
}

pub fn expected_metadata_path(runtime_dir: &Path, repo_root: &Path) -> PathBuf {
    quotanap::ipc::watch_metadata_path(runtime_dir, repo_root)
}

pub fn usage_json(
    gemini_weekly: f64,
    gemini_5h: f64,
    gemini_reset: &str,
    third_party_5h: f64,
    third_party_reset: &str,
) -> String {
    json!({
        "conversation_id": "",
        "status": "SUCCESS",
        "usage": { "total_tokens": 0 },
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "description": "Gemini 4 Neon, Gemini 4 Carbon",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": gemini_weekly,
                                "reset_time": "2099-01-10T00:00:00Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": gemini_5h,
                                "reset_time": gemini_reset
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "description": "Claude Opus 5.5, Claude Sonnet 5.5",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 1.0,
                                "reset_time": third_party_reset
                            },
                            {
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": third_party_5h,
                                "reset_time": third_party_reset
                            }
                        ]
                    }
                ]
            }
        }
    })
    .to_string()
}

pub fn green_usage_json() -> String {
    usage_json(
        0.85,
        0.72,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    )
}

pub fn yellow_usage_json() -> String {
    usage_json(
        0.85,
        0.16,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    )
}

pub fn red_usage_json() -> String {
    usage_json(
        0.85,
        0.04,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    )
}

pub fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git command failed");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "e2e@example.com"]);
    run(&["config", "user.name", "E2E"]);
    fs::write(dir.join("README.md"), "seed\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "init"]);
}

pub fn write_exec_script(path: &Path, body: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent).unwrap();
    }
    let tmp_path = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("sh"),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut f = File::create(&tmp_path).unwrap();
        write!(f, "#!/usr/bin/env bash\nset -euo pipefail\n{body}\n").unwrap();
        f.sync_all().unwrap();
    }
    let mut perms = fs::metadata(&tmp_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tmp_path, perms).unwrap();
    fs::rename(&tmp_path, path).unwrap();
    thread::sleep(Duration::from_millis(5));
    path.to_path_buf()
}

pub struct TestEnv {
    pub root: TempDir,
    pub home: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_cache: PathBuf,
    pub xdg_runtime: PathBuf,
    pub runtime_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub repo: PathBuf,
    pub quota_file: PathBuf,
    pub agy_log: PathBuf,
    pub notify_log: PathBuf,
    pub systemctl_log: PathBuf,
    path_env: String,
}

impl TestEnv {
    pub fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("qnap-")
            .tempdir_in("/tmp")
            .unwrap();
        let p = root.path();
        let home = p.join("home");
        let xdg_config = p.join("xdg_config");
        let xdg_cache = p.join("xdg_cache");
        let xdg_runtime = p.join("xdg_runtime");
        let runtime_dir = p.join("runtime");
        let bin_dir = p.join("bin");
        let repo = p.join("repo_a");

        for d in [
            &home,
            &xdg_config,
            &xdg_cache,
            &xdg_runtime,
            &runtime_dir,
            &bin_dir,
        ] {
            fs::create_dir_all(d).unwrap();
        }
        init_git_repo(&repo);

        let quota_file = p.join("quota_state.json");
        fs::write(&quota_file, green_usage_json()).unwrap();

        let agy_log = p.join("agy.log");
        let notify_log = p.join("notify.log");
        let systemctl_log = p.join("systemctl.log");
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let path_env = format!("{}:{orig_path}", bin_dir.display());

        let env = Self {
            root,
            home,
            xdg_config,
            xdg_cache,
            xdg_runtime,
            runtime_dir,
            bin_dir,
            repo,
            quota_file,
            agy_log,
            notify_log,
            systemctl_log,
            path_env,
        };
        env.install_mock_systemctl();
        env
    }

    pub fn new_repo(&self, name: &str) -> PathBuf {
        let dir = self.root.path().join(name);
        init_git_repo(&dir);
        dir
    }

    pub fn set_quota_json(&self, json_body: &str) {
        let tmp = self.root.path().join("quota_state.tmp");
        fs::write(&tmp, json_body).unwrap();
        fs::rename(&tmp, &self.quota_file).unwrap();
    }

    pub fn write_dynamic_mock_agy(&self) -> PathBuf {
        let script = self.bin_dir.join("mock-agy.sh");
        write_exec_script(
            &script,
            &format!(
                r#"
echo "$*" >> "{agy_log}"
if [[ "$*" == *"/usage"* ]]; then
  cat "{quota_file}"
  exit 0
fi
echo '{{"event":"result","result":{{"conversation_id":"conv-mock","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
                agy_log = self.agy_log.display(),
                quota_file = self.quota_file.display()
            ),
        )
    }

    pub fn write_slow_mock_agy(&self, sleep_secs: &str) -> PathBuf {
        let script = self.bin_dir.join("slow-agy.sh");
        write_exec_script(
            &script,
            &format!(
                r#"
echo "START $*" >> "{agy_log}"
sleep {sleep_secs}
cat "{quota_file}"
echo "END $*" >> "{agy_log}"
"#,
                agy_log = self.agy_log.display(),
                quota_file = self.quota_file.display()
            ),
        )
    }

    pub fn write_failing_mock_agy(&self) -> PathBuf {
        let script = self.bin_dir.join("fail-agy.sh");
        write_exec_script(
            &script,
            &format!(
                r#"
echo "FAIL $*" >> "{agy_log}"
echo "agy simulated failure" >&2
exit 42
"#,
                agy_log = self.agy_log.display()
            ),
        )
    }

    pub fn write_sequence_mock_agy(&self, payloads: &[String]) -> PathBuf {
        let seq_dir = self.root.path().join("seq_agy");
        fs::create_dir_all(&seq_dir).unwrap();
        for (i, body) in payloads.iter().enumerate() {
            fs::write(seq_dir.join(format!("{i}.json")), body).unwrap();
        }
        let counter_file = seq_dir.join("idx.txt");
        let last_idx = payloads.len().saturating_sub(1);
        let script = self.bin_dir.join("seq-agy.sh");
        write_exec_script(
            &script,
            &format!(
                r#"
echo "$*" >> "{agy_log}"
idx=0
if [[ -f "{counter}" ]]; then
  idx=$(cat "{counter}")
fi
next=$((idx + 1))
echo "$next" > "{counter}"
if [[ "$idx" -gt {last_idx} ]]; then
  idx={last_idx}
fi
cat "{seq_dir}/$idx.json"
"#,
                agy_log = self.agy_log.display(),
                counter = counter_file.display(),
                seq_dir = seq_dir.display(),
                last_idx = last_idx
            ),
        )
    }

    pub fn write_mock_notify(&self) -> PathBuf {
        let script = self.bin_dir.join("mock-notify-send.sh");
        write_exec_script(
            &script,
            &format!(
                r#"
printf '%s\n' "$*" >> "{notify_log}"
"#,
                notify_log = self.notify_log.display()
            ),
        )
    }

    fn install_mock_systemctl(&self) {
        let script = self.bin_dir.join("systemctl");
        write_exec_script(
            &script,
            &format!(
                r#"
printf '%s\n' "$*" >> "{log}"
exit 0
"#,
                log = self.systemctl_log.display()
            ),
        );
    }

    pub fn base_cmd(&self) -> Command {
        let mut cmd = Command::new(bin_path());
        self.apply_env(&mut cmd);
        cmd
    }

    pub fn apply_env(&self, cmd: &mut Command) {
        cmd.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .env("XDG_RUNTIME_DIR", &self.xdg_runtime)
            .env("QUOTANAP_RUNTIME_DIR", &self.runtime_dir)
            .env("PATH", &self.path_env)
            .env_remove("QUOTANAP_MANAGED");
    }

    pub fn agy_call_count(&self) -> usize {
        fs::read_to_string(&self.agy_log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    #[cfg(target_os = "linux")]
    pub fn systemd_user_dir(&self) -> PathBuf {
        self.xdg_config.join("systemd").join("user")
    }

    pub fn gemini_config_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("config")
    }

    pub fn run_hook(&self, event: Option<&str>, payload_json: &str) -> Output {
        let mut cmd = self.base_cmd();
        cmd.arg("hook");
        if let Some(ev) = event {
            cmd.args(["--event", ev]);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Err(e) = child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload_json.as_bytes())
        {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
        }
        child.wait_with_output().unwrap()
    }

    pub fn run_hook_json(&self, event: Option<&str>, payload_json: &str) -> Value {
        let out = self.run_hook(event, payload_json);
        assert!(
            out.status.success(),
            "hook exited non-zero: status={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "hook stdout was not valid JSON ({e}): stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    pub fn control(&self, repo: &Path, action: &str) -> Output {
        self.base_cmd()
            .args([
                "control",
                "-d",
                repo.to_str().unwrap(),
                "--runtime-dir",
                self.runtime_dir.to_str().unwrap(),
                action,
            ])
            .output()
            .unwrap()
    }

    pub fn control_json(&self, repo: &Path, action: &str) -> Value {
        let out = self.control(repo, action);
        assert!(
            out.status.success(),
            "control {action} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "control {action} stdout not valid JSON ({e}): {:?}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    pub fn wait_for_zone(&self, repo: &Path, expected_zone: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            let out = self.control(repo, "status");
            if out.status.success()
                && let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
            {
                if v["zone"].as_str() == Some(expected_zone) {
                    return;
                }
                last = v;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for zone {expected_zone}; last status={last}");
    }

    pub fn wait_for_remaining_fraction_at_most(
        &self,
        repo: &Path,
        max_frac: f64,
        timeout: Duration,
    ) -> Value {
        let deadline = Instant::now() + timeout;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            let out = self.control(repo, "status");
            if out.status.success()
                && let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
            {
                if v["remaining_fraction"]
                    .as_f64()
                    .is_some_and(|f| f <= max_frac)
                {
                    return v;
                }
                last = v;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for remaining_fraction <= {max_frac}; last status={last}");
    }

    pub fn wait_for_agy_calls_at_least(&self, min_calls: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.agy_call_count() >= min_calls {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for at least {min_calls} agy calls (got {})",
            self.agy_call_count()
        );
    }

    #[cfg(target_os = "linux")]
    pub fn wait_for_file_matching<F>(&self, dir: &Path, timeout: Duration, pred: F) -> PathBuf
    where
        F: Fn(&Path) -> bool,
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if pred(&path) {
                        return path;
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for matching file in {}", dir.display());
    }

    #[cfg(target_os = "linux")]
    pub fn wait_for_file_contains(&self, path: &Path, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut last = String::new();
        while Instant::now() < deadline {
            if let Ok(content) = fs::read_to_string(path) {
                if content.contains(needle) {
                    return content;
                }
                last = content;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for {} to contain {needle:?}; last content:\n{last}",
            path.display()
        );
    }

    pub fn wait_for_file_nonempty(&self, path: &Path, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut last = String::new();
        while Instant::now() < deadline {
            if let Ok(content) = fs::read_to_string(path) {
                if !content.trim().is_empty() {
                    return content;
                }
                last = content;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for {} to become non-empty; last content:\n{last:?}",
            path.display()
        );
    }

    pub fn spawn_watcher(
        &self,
        repo: &Path,
        agy_bin: &Path,
        notify_bin: &Path,
        extra_args: &[&str],
    ) -> WatcherHandle {
        self.spawn_watcher_inner(repo, agy_bin, notify_bin, extra_args, true, false)
    }

    pub fn spawn_watcher_piped_no_plain_flag(
        &self,
        repo: &Path,
        agy_bin: &Path,
        notify_bin: &Path,
        extra_args: &[&str],
    ) -> WatcherHandle {
        self.spawn_watcher_inner(repo, agy_bin, notify_bin, extra_args, false, false)
    }

    pub fn spawn_watcher_watch_subcmd(
        &self,
        repo: &Path,
        agy_bin: &Path,
        notify_bin: &Path,
        extra_args: &[&str],
    ) -> WatcherHandle {
        self.spawn_watcher_inner(repo, agy_bin, notify_bin, extra_args, true, true)
    }

    fn spawn_watcher_inner(
        &self,
        repo: &Path,
        agy_bin: &Path,
        notify_bin: &Path,
        extra_args: &[&str],
        include_plain: bool,
        use_watch_subcmd: bool,
    ) -> WatcherHandle {
        let sock_path = expected_socket_path(&self.runtime_dir, repo);
        let meta_path = expected_metadata_path(&self.runtime_dir, repo);
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let stdout_log = self.root.path().join(format!("watcher-out-{id}.log"));
        let stderr_log = self.root.path().join(format!("watcher-err-{id}.log"));
        let out_file = File::create(&stdout_log).unwrap();
        let err_file = File::create(&stderr_log).unwrap();

        let mut cmd = self.base_cmd();
        if use_watch_subcmd {
            cmd.arg("watch");
        }
        cmd.args([
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            self.runtime_dir.to_str().unwrap(),
            "--agy-bin",
            agy_bin.to_str().unwrap(),
            "--notify-bin",
            notify_bin.to_str().unwrap(),
        ]);
        if include_plain {
            cmd.arg("--plain");
        }
        cmd.args(extra_args);
        cmd.stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file))
            .stdin(Stdio::null());

        let mut child = cmd.spawn().expect("failed to spawn watcher");

        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let err_txt = fs::read_to_string(&stderr_log).unwrap_or_default();
                let out_txt = fs::read_to_string(&stdout_log).unwrap_or_default();
                panic!(
                    "watcher exited prematurely ({status}):\nstdout: {out_txt}\nstderr: {err_txt}"
                );
            }
            if sock_path.exists() {
                let status_out = self.control(repo, "status");
                if status_out.status.success() {
                    break;
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let err_txt = fs::read_to_string(&stderr_log).unwrap_or_default();
                let out_txt = fs::read_to_string(&stdout_log).unwrap_or_default();
                panic!(
                    "timed out waiting for watcher socket {}:\nstdout: {out_txt}\nstderr: {err_txt}",
                    sock_path.display()
                );
            }
            thread::sleep(Duration::from_millis(15));
        }

        WatcherHandle {
            child: Some(child),
            repo: repo.to_path_buf(),
            runtime_dir: self.runtime_dir.clone(),
            sock_path,
            meta_path,
            stdout_log,
            stderr_log,
            env_home: self.home.clone(),
            env_xdg_config: self.xdg_config.clone(),
            env_xdg_cache: self.xdg_cache.clone(),
            env_xdg_runtime: self.xdg_runtime.clone(),
            env_bin_dir: self.bin_dir.clone(),
        }
    }
}

pub struct WatcherHandle {
    child: Option<Child>,
    pub repo: PathBuf,
    pub runtime_dir: PathBuf,
    pub sock_path: PathBuf,
    pub meta_path: PathBuf,
    pub stdout_log: PathBuf,
    pub stderr_log: PathBuf,
    env_home: PathBuf,
    env_xdg_config: PathBuf,
    env_xdg_cache: PathBuf,
    env_xdg_runtime: PathBuf,
    env_bin_dir: PathBuf,
}

impl WatcherHandle {
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("watcher already waited").id()
    }

    pub fn stdout_text(&self) -> String {
        fs::read_to_string(&self.stdout_log).unwrap_or_default()
    }

    pub fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr_log).unwrap_or_default()
    }

    pub fn detach_and_wait(&mut self) -> ExitStatus {
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let _ = Command::new(bin_path())
            .env("HOME", &self.env_home)
            .env("XDG_CONFIG_HOME", &self.env_xdg_config)
            .env("XDG_CACHE_HOME", &self.env_xdg_cache)
            .env("XDG_RUNTIME_DIR", &self.env_xdg_runtime)
            .env("QUOTANAP_RUNTIME_DIR", &self.runtime_dir)
            .env(
                "PATH",
                format!("{}:{orig_path}", self.env_bin_dir.display()),
            )
            .args([
                "control",
                "-d",
                self.repo.to_str().unwrap(),
                "--runtime-dir",
                self.runtime_dir.to_str().unwrap(),
                "detach",
            ])
            .output();
        self.wait_exit(Duration::from_secs(5))
    }

    pub fn send_sigterm_and_wait(&mut self) -> ExitStatus {
        let pid = self.pid();
        let status = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "kill -TERM failed");
        self.wait_exit(Duration::from_secs(5))
    }

    pub fn kill_abruptly(&mut self) {
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let mut child = self.child.take().expect("watcher already waited");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("watcher did not exit within {timeout:?}");
            }
            thread::sleep(Duration::from_millis(15));
        }
    }

    pub fn wait_for_stdout_contains(&self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.stdout_text().contains(needle) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for stdout to contain {needle:?}; stdout:\n{}",
            self.stdout_text()
        );
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.child {
            let pid = child.id();
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

/// Runs `quotanap` inside a real `python3` PTY with explicit `(cols, rows)` and scripted actions.
pub fn run_pty_session(
    env: &TestEnv,
    repo: &Path,
    agy_bin: &Path,
    notify_bin: &Path,
    cols: u16,
    rows: u16,
    python_driver_body: &str,
) -> (i32, String, String) {
    run_pty_session_with_args(
        env,
        repo,
        agy_bin,
        notify_bin,
        cols,
        rows,
        &[],
        python_driver_body,
    )
}

/// Runs `quotanap` inside a real `python3` PTY with explicit `(cols, rows)`, extra CLI args, and scripted actions.
#[allow(clippy::too_many_arguments)]
pub fn run_pty_session_with_args(
    env: &TestEnv,
    repo: &Path,
    agy_bin: &Path,
    notify_bin: &Path,
    cols: u16,
    rows: u16,
    extra_args: &[&str],
    python_driver_body: &str,
) -> (i32, String, String) {
    let py_script = env.root.path().join("pty_driver.py");
    let out_file = env.root.path().join("pty_raw.bin");
    let log_file = env.root.path().join("pty_driver.log");
    let extra_args_json = serde_json::to_string(extra_args).unwrap();

    let script_content = format!(
        r#"import fcntl, json, os, pty, select, signal, struct, subprocess, sys, termios, time

cols, rows = {cols}, {rows}
cmd = [
    {bin_path:?},
    "-d", {repo:?},
    "--runtime-dir", {runtime_dir:?},
    "--agy-bin", {agy_bin:?},
    "--notify-bin", {notify_bin:?},
    "--poll-secs", "1",
] + {extra_args_json}
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

proc_env = dict(os.environ)
proc_env["HOME"] = {home:?}
proc_env["XDG_CONFIG_HOME"] = {xdg_config:?}
proc_env["XDG_CACHE_HOME"] = {xdg_cache:?}
proc_env["XDG_RUNTIME_DIR"] = {xdg_runtime:?}
proc_env["QUOTANAP_RUNTIME_DIR"] = {runtime_dir:?}
proc_env["TERM"] = "xterm-256color"
proc_env.pop("QUOTANAP_MANAGED", None)

proc = subprocess.Popen(
    cmd,
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=proc_env,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)

buf = bytearray()
def drain(dur):
    end = time.monotonic() + dur
    while time.monotonic() < end:
        r, _, _ = select.select([master], [], [], 0.05)
        if master in r:
            try:
                chunk = os.read(master, 8192)
                if not chunk:
                    break
                buf.extend(chunk)
            except OSError:
                break

def wait_for_sock(timeout=6.0):
    sock_path = {sock_path:?}
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if os.path.exists(sock_path):
            return True
        drain(0.03)
    return False

def wait_for_tui_ready(timeout=6.0):
    sock_path = {sock_path:?}
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        drain(0.03)
        if os.path.exists(sock_path) and b"\x1b[?1049h" in buf:
            res = subprocess.run(
                [{bin_path:?}, "control", "-d", {repo:?}, "status"],
                env=proc_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
            if res.returncode == 0:
                try:
                    st = json.loads(res.stdout.decode())
                    if st.get("ok"):
                        return True
                except Exception:
                    pass
    return False

def wait_for_checkpoint_armed(timeout=4.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        drain(0.025)
        res = subprocess.run(
            [{bin_path:?}, "control", "-d", {repo:?}, "status"],
            env=proc_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        if res.returncode == 0:
            try:
                st = json.loads(res.stdout.decode())
                if st.get("manual_checkpoint") is True:
                    return st
            except Exception:
                pass
    raise AssertionError("timed out waiting for manual_checkpoint == True")

def wait_for_zone(zone, timeout=4.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        drain(0.025)
        res = subprocess.run(
            [{bin_path:?}, "control", "-d", {repo:?}, "status"],
            env=proc_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        if res.returncode == 0:
            try:
                st = json.loads(res.stdout.decode())
                if st.get("zone") == zone:
                    return st
            except Exception:
                pass
    raise AssertionError(f"timed out waiting for zone {{zone}}")

def wait_for_agy_calls(min_calls, timeout=4.0):
    agy_log = {agy_log:?}
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        drain(0.025)
        try:
            with open(agy_log, "r") as f:
                if len(f.read().splitlines()) >= min_calls:
                    return True
        except FileNotFoundError:
            pass
    return False

def wait_for_pty_text(needle, timeout=4.0):
    needle_b = needle.encode() if isinstance(needle, str) else needle
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        drain(0.03)
        if needle_b in buf:
            return True
    return False

def wait_exit(timeout=6.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        drain(0.05)
        rc = proc.poll()
        if rc is not None:
            drain(0.1)
            return rc
    proc.kill()
    proc.wait()
    return -9

driver_log = []
rc = -1
try:
{driver_indented}
finally:
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except OSError:
            try:
                proc.terminate()
            except OSError:
                pass
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and proc.poll() is None:
            drain(0.05)
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                try:
                    proc.kill()
                except OSError:
                    pass
            try:
                proc.wait(timeout=2.0)
            except Exception:
                pass
    try:
        os.close(master)
    except OSError:
        pass
    with open({out_file:?}, "wb") as f:
        f.write(bytes(buf))
    with open({log_file:?}, "w") as f:
        f.write("\n".join(driver_log))
print("\n__PTY_RC__=" + str(rc))
"#,
        cols = cols,
        rows = rows,
        bin_path = bin_path(),
        repo = repo.to_str().unwrap(),
        runtime_dir = env.runtime_dir.to_str().unwrap(),
        agy_bin = agy_bin.to_str().unwrap(),
        notify_bin = notify_bin.to_str().unwrap(),
        agy_log = env.agy_log.to_str().unwrap(),
        home = env.home.to_str().unwrap(),
        xdg_config = env.xdg_config.to_str().unwrap(),
        xdg_cache = env.xdg_cache.to_str().unwrap(),
        xdg_runtime = env.xdg_runtime.to_str().unwrap(),
        sock_path = expected_socket_path(&env.runtime_dir, repo)
            .to_str()
            .unwrap(),
        driver_indented = python_driver_body
            .lines()
            .map(|l| format!("    {l}"))
            .collect::<Vec<_>>()
            .join("\n"),
        out_file = out_file.to_str().unwrap(),
        log_file = log_file.to_str().unwrap(),
    );

    fs::write(&py_script, script_content).unwrap();
    let out = Command::new("python3")
        .arg(&py_script)
        .env(
            "PATH",
            format!(
                "{}:{}",
                env.bin_dir.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "pty driver failed: status={} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let rc: i32 = stdout_text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("__PTY_RC__="))
        .and_then(|val| val.trim().parse::<i32>().ok())
        .unwrap_or_else(|| {
            panic!(
                "pty driver missing __PTY_RC__ sentinel: stdout={stdout_text:?} stderr={:?}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    let pty_bytes = fs::read(&out_file).unwrap_or_default();
    let pty_text = String::from_utf8_lossy(&pty_bytes).into_owned();
    let dlog = fs::read_to_string(&log_file).unwrap_or_default();
    (rc, pty_text, dlog)
}

/// Strips ANSI CSI/OSC/control sequences so rendered TUI text can be asserted cleanly.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\r' || c == '\n' {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}
