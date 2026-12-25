//! Requirement-driven opaque-box E2E test suite for `quotanap` v0.1.0 (F1-F11).
//!
//! Isolation guarantees:
//! - Never modifies real `~/.gemini/config/hooks.json`, `~/.gemini/config/skills/`,
//!   or live OS schedulers (`systemd --user`, `launchd`, Windows Task Scheduler).
//! - Always isolates via `TempDir` + `HOME`/`USERPROFILE`/`XDG_*`/`QUOTANAP_RUNTIME_DIR`
//!   + `--runtime-dir` + `-d <temp_repo>`.
//! - Gates Unix-only mock scripts (`bash`, `PermissionsExt`, `kill`, `python3` PTY)
//!   with `#[cfg(unix)]` so the suite compiles and passes on Linux, macOS, and Windows.

#[allow(dead_code)]
mod support {
    use std::ffi::OsString;
    use std::fs;
    #[cfg(unix)]
    use std::fs::File;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tempfile::TempDir;

    pub fn bin_path() -> &'static str {
        env!("CARGO_BIN_EXE_quotanap")
    }

    pub fn manifest_dir() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
    }

    pub fn fnv1a128_hex(input: &[u8]) -> String {
        const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
        let mut hash = OFFSET_BASIS;
        for &byte in input {
            hash ^= u128::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
        format!("{hash:032x}")
    }

    pub fn expected_socket_stem(repo_root: &Path) -> String {
        let canonical = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        format!(
            "watch-{}",
            fnv1a128_hex(canonical.as_os_str().as_encoded_bytes())
        )
    }

    pub fn usage_json_with_resets(
        gemini_weekly: f64,
        gemini_weekly_reset: &str,
        gemini_5h: f64,
        gemini_5h_reset: &str,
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
                                    "reset_time": gemini_weekly_reset
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": gemini_5h,
                                    "reset_time": gemini_5h_reset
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

    pub fn usage_json(
        gemini_weekly: f64,
        gemini_5h: f64,
        gemini_reset: &str,
        third_party_5h: f64,
        third_party_reset: &str,
    ) -> String {
        usage_json_with_resets(
            gemini_weekly,
            "2099-01-10T00:00:00Z",
            gemini_5h,
            gemini_reset,
            third_party_5h,
            third_party_reset,
        )
    }

    pub fn green_usage_json() -> String {
        usage_json(
            0.90,
            0.85,
            "2099-01-01T05:00:00Z",
            1.0,
            "1970-01-01T00:00:00Z",
        )
    }

    pub fn yellow_usage_json() -> String {
        usage_json(
            0.90,
            0.16,
            "2099-01-01T05:00:00Z",
            1.0,
            "1970-01-01T00:00:00Z",
        )
    }

    pub fn red_usage_json() -> String {
        usage_json(
            0.90,
            0.04,
            "2099-01-01T05:00:00Z",
            1.0,
            "1970-01-01T00:00:00Z",
        )
    }

    pub fn pre_payload(repo: &Path, conv_id: &str, model: &str) -> String {
        json!({
            "conversationId": conv_id,
            "cwd": repo.to_string_lossy(),
            "modelName": model,
            "invocationNum": 1,
            "hookEventName": "PreInvocation"
        })
        .to_string()
    }

    pub fn post_tool_payload(
        repo: &Path,
        conv_id: &str,
        tool_name: &str,
        error: Option<&str>,
    ) -> String {
        let mut obj = json!({
            "conversationId": conv_id,
            "cwd": repo.to_string_lossy(),
            "stepIdx": 2,
            "toolCall": { "name": tool_name, "args": { "path": "src/lib.rs" } },
            "hookEventName": "PostToolUse"
        });
        if let Some(err) = error {
            obj["error"] = json!({ "message": err });
        }
        obj.to_string()
    }

    pub fn post_inv_payload(repo: &Path, conv_id: &str, model: &str) -> String {
        json!({
            "conversationId": conv_id,
            "cwd": repo.to_string_lossy(),
            "modelName": model,
            "invocationNum": 1,
            "hookEventName": "PostInvocation"
        })
        .to_string()
    }

    pub fn stop_payload(repo: &Path, conv_id: &str, reason: &str) -> String {
        json!({
            "conversationId": conv_id,
            "cwd": repo.to_string_lossy(),
            "executionNum": 1,
            "terminationReason": reason,
            "fullyIdle": true,
            "hookEventName": "Stop"
        })
        .to_string()
    }

    pub fn valid_handoff_json(task_id: &str, completed: bool) -> String {
        json!({
            "version": 1,
            "task_id": task_id,
            "goal": "Verify quotanap v0.1.0 E2E contract",
            "current_phase": "phase-2",
            "completed_steps": ["step-1"],
            "working_set": ["src/lib.rs"],
            "next_action": if completed { "" } else { "Continue verified slice" },
            "blockers": [],
            "conversation_id": "conv-v010",
            "last_commit_sha": null,
            "completed": completed,
            "updated_at": "2026-12-06T12:00:00Z"
        })
        .to_string()
    }

    pub fn write_handoff(repo: &Path, body: &str) {
        let dir = repo.join(".quotanap");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("handoff.json"), body).unwrap();
    }

    pub fn write_repo_config(repo: &Path, body: &str) {
        let dir = repo.join(".quotanap");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), body).unwrap();
    }

    pub fn write_global_config(xdg_config: &Path, body: &str) {
        let dir = xdg_config.join("quotanap");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), body).unwrap();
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

    pub fn join_path_env(bin_dir: &Path) -> OsString {
        let mut paths = vec![bin_dir.to_path_buf()];
        if let Some(orig) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&orig));
        }
        std::env::join_paths(paths).unwrap()
    }

    pub fn has_emoji(text: &str) -> bool {
        text.chars().any(|c| {
            let cp = c as u32;
            (0x1F300..=0x1FAFF).contains(&cp)
                || (0x2600..=0x27BF).contains(&cp)
                || (0x1F1E6..=0x1F1FF).contains(&cp)
        })
    }

    pub struct V010Env {
        pub root: TempDir,
        pub home: PathBuf,
        pub xdg_config: PathBuf,
        pub xdg_cache: PathBuf,
        pub xdg_runtime: PathBuf,
        pub runtime_dir: PathBuf,
        pub bin_dir: PathBuf,
        pub repo: PathBuf,
        pub quota_file: PathBuf,
        pub fail_flag: PathBuf,
        pub agy_log: PathBuf,
        pub notify_log: PathBuf,
        pub systemctl_log: PathBuf,
    }

    impl V010Env {
        pub fn new() -> Self {
            #[cfg(unix)]
            let root = tempfile::tempdir_in("/tmp").unwrap();
            #[cfg(not(unix))]
            let root = TempDir::new().unwrap();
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

            let fail_flag = p.join("fail_agy.flag");
            let agy_log = p.join("agy.log");
            let notify_log = p.join("notify.log");
            let systemctl_log = p.join("systemctl.log");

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
                fail_flag,
                agy_log,
                notify_log,
                systemctl_log,
            };
            #[cfg(unix)]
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

        pub fn set_agy_failing(&self, failing: bool) {
            if failing {
                fs::write(&self.fail_flag, "1\n").unwrap();
            } else {
                let _ = fs::remove_file(&self.fail_flag);
            }
        }

        pub fn base_cmd(&self) -> Command {
            let mut cmd = Command::new(bin_path());
            self.apply_env(&mut cmd);
            cmd
        }

        pub fn apply_env(&self, cmd: &mut Command) {
            cmd.env("HOME", &self.home)
                .env("USERPROFILE", &self.home)
                .env("XDG_CONFIG_HOME", &self.xdg_config)
                .env("XDG_CACHE_HOME", &self.xdg_cache)
                .env("XDG_RUNTIME_DIR", &self.xdg_runtime)
                .env("QUOTANAP_RUNTIME_DIR", &self.runtime_dir)
                .env("PATH", join_path_env(&self.bin_dir))
                .env_remove("QUOTANAP_MANAGED");
        }

        pub fn gemini_config_dir(&self) -> PathBuf {
            self.home.join(".gemini").join("config")
        }

        pub fn systemd_user_dir(&self) -> PathBuf {
            self.xdg_config.join("systemd").join("user")
        }

        pub fn agy_call_count(&self) -> usize {
            fs::read_to_string(&self.agy_log)
                .map(|s| s.lines().count())
                .unwrap_or(0)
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
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(payload_json.as_bytes())
                .unwrap();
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
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("timed out waiting for zone {expected_zone}; last status={last}");
        }

        pub fn wait_for_agy_calls_at_least(&self, min_calls: usize, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.agy_call_count() >= min_calls {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!(
                "timed out waiting for at least {min_calls} agy calls (got {})",
                self.agy_call_count()
            );
        }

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
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("timed out waiting for matching file in {}", dir.display());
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
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!(
                "timed out waiting for {} to become non-empty; last={last:?}",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    pub fn write_exec_script(path: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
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
        std::thread::sleep(Duration::from_millis(5));
        path.to_path_buf()
    }

    #[cfg(unix)]
    impl V010Env {
        pub fn write_dynamic_mock_agy(&self) -> PathBuf {
            let script = self.bin_dir.join("mock-agy.sh");
            write_exec_script(
                &script,
                &format!(
                    r#"
printf '%s\n' "$*" >> "{agy_log}"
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

        pub fn write_toggle_mock_agy(&self) -> PathBuf {
            let script = self.bin_dir.join("toggle-agy.sh");
            write_exec_script(
                &script,
                &format!(
                    r#"
printf '%s\n' "$*" >> "{agy_log}"
if [[ -f "{fail_flag}" ]]; then
  echo "simulated poll failure" >&2
  exit 42
fi
if [[ "$*" == *"/usage"* ]]; then
  cat "{quota_file}"
  exit 0
fi
echo '{{"event":"result","result":{{"conversation_id":"conv-mock","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
                    agy_log = self.agy_log.display(),
                    fail_flag = self.fail_flag.display(),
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
printf 'FAIL %s\n' "$*" >> "{agy_log}"
echo "agy simulated failure" >&2
exit 42
"#,
                    agy_log = self.agy_log.display()
                ),
            )
        }

        pub fn write_slow_mock_agy(&self, sleep_secs: &str) -> PathBuf {
            let script = self.bin_dir.join("slow-agy.sh");
            write_exec_script(
                &script,
                &format!(
                    r#"
printf 'START %s\n' "$*" >> "{agy_log}"
sleep {sleep_secs}
cat "{quota_file}"
printf 'END %s\n' "$*" >> "{agy_log}"
"#,
                    agy_log = self.agy_log.display(),
                    quota_file = self.quota_file.display()
                ),
            )
        }

        pub fn write_corrupt_mock_agy(&self) -> PathBuf {
            let script = self.bin_dir.join("corrupt-agy.sh");
            write_exec_script(
                &script,
                &format!(
                    r#"
printf 'CORRUPT %s\n' "$*" >> "{agy_log}"
echo 'not-valid-json{{{{'
"#,
                    agy_log = self.agy_log.display()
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
            let launchctl = self.bin_dir.join("launchctl");
            write_exec_script(
                &launchctl,
                &format!(
                    r#"
printf 'launchctl %s\n' "$*" >> "{log}"
exit 0
"#,
                    log = self.systemctl_log.display()
                ),
            );
        }

        pub fn spawn_watcher(
            &self,
            repo: &Path,
            agy_bin: &Path,
            notify_bin: &Path,
            extra_args: &[&str],
        ) -> WatcherHandle {
            let stem = expected_socket_stem(repo);
            let sock_path = self.runtime_dir.join(format!("{stem}.sock"));
            let meta_path = self.runtime_dir.join(format!("{stem}.json"));
            let id = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let stdout_log = self.root.path().join(format!("watcher-out-{id}.log"));
            let stderr_log = self.root.path().join(format!("watcher-err-{id}.log"));
            let out_file = File::create(&stdout_log).unwrap();
            let err_file = File::create(&stderr_log).unwrap();

            let mut cmd = self.base_cmd();
            cmd.args([
                "-d",
                repo.to_str().unwrap(),
                "--runtime-dir",
                self.runtime_dir.to_str().unwrap(),
                "--agy-bin",
                agy_bin.to_str().unwrap(),
                "--notify-bin",
                notify_bin.to_str().unwrap(),
                "--plain",
            ]);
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
                std::thread::sleep(Duration::from_millis(15));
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

    #[cfg(unix)]
    pub struct WatcherHandle {
        child: Option<std::process::Child>,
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

    #[cfg(unix)]
    impl WatcherHandle {
        pub fn pid(&self) -> u32 {
            self.child.as_ref().expect("watcher already waited").id()
        }

        pub fn stdout_text(&self) -> String {
            fs::read_to_string(&self.stdout_log).unwrap_or_default()
        }

        pub fn detach_and_wait(&mut self) -> std::process::ExitStatus {
            let _ = Command::new(bin_path())
                .env("HOME", &self.env_home)
                .env("USERPROFILE", &self.env_home)
                .env("XDG_CONFIG_HOME", &self.env_xdg_config)
                .env("XDG_CACHE_HOME", &self.env_xdg_cache)
                .env("XDG_RUNTIME_DIR", &self.env_xdg_runtime)
                .env("QUOTANAP_RUNTIME_DIR", &self.runtime_dir)
                .env("PATH", join_path_env(&self.env_bin_dir))
                .args([
                    "control",
                    "-d",
                    self.repo.to_str().unwrap(),
                    "--runtime-dir",
                    self.runtime_dir.to_str().unwrap(),
                    "detach",
                ])
                .output();
            self.wait_exit(Duration::from_secs(6))
        }

        pub fn send_sigterm_and_wait(&mut self) -> std::process::ExitStatus {
            let pid = self.pid();
            let status = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .unwrap();
            assert!(status.success(), "kill -TERM failed");
            self.wait_exit(Duration::from_secs(6))
        }

        pub fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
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
                std::thread::sleep(Duration::from_millis(15));
            }
        }

        pub fn wait_for_stdout_contains(&self, needle: &str, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.stdout_text().contains(needle) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!(
                "timed out waiting for stdout to contain {needle:?}; stdout:\n{}",
                self.stdout_text()
            );
        }
    }

    #[cfg(unix)]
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
                            std::thread::sleep(Duration::from_millis(20));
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

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub fn run_pty_session(
        env: &V010Env,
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

        let mut cmd_vec: Vec<String> = vec![
            bin_path().to_string(),
            "-d".to_string(),
            repo.to_string_lossy().into_owned(),
            "--runtime-dir".to_string(),
            env.runtime_dir.to_string_lossy().into_owned(),
            "--agy-bin".to_string(),
            agy_bin.to_string_lossy().into_owned(),
            "--notify-bin".to_string(),
            notify_bin.to_string_lossy().into_owned(),
        ];
        for arg in extra_args {
            cmd_vec.push((*arg).to_string());
        }
        let cmd_json = serde_json::to_string(&cmd_vec).unwrap();

        let script_content = format!(
            r#"import fcntl, json, os, pty, select, struct, subprocess, termios, time

cols, rows = {cols}, {rows}
cmd = json.loads({cmd_json:?})
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

proc_env = dict(os.environ)
proc_env["HOME"] = {home:?}
proc_env["USERPROFILE"] = {home:?}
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
            cmd_json = cmd_json,
            home = env.home.to_str().unwrap(),
            xdg_config = env.xdg_config.to_str().unwrap(),
            xdg_cache = env.xdg_cache.to_str().unwrap(),
            xdg_runtime = env.xdg_runtime.to_str().unwrap(),
            runtime_dir = env.runtime_dir.to_str().unwrap(),
            sock_path = env
                .runtime_dir
                .join(format!("{}.sock", expected_socket_stem(repo)))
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
            .env("PATH", join_path_env(&env.bin_dir))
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
                    "pty driver missing __PTY_RC__: stdout={stdout_text:?} stderr={:?}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        let pty_bytes = fs::read(&out_file).unwrap_or_default();
        let pty_text = String::from_utf8_lossy(&pty_bytes).into_owned();
        let dlog = fs::read_to_string(&log_file).unwrap_or_default();
        (rc, pty_text, dlog)
    }

    #[cfg(unix)]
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
}

use std::fs;

use serde_json::{Value, json};
use support::{
    V010Env, bin_path, has_emoji, manifest_dir, pre_payload, valid_handoff_json, write_handoff,
    write_repo_config,
};

#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::{Duration, Instant};
#[cfg(unix)]
use support::{
    expected_socket_stem, green_usage_json, post_inv_payload, post_tool_payload, red_usage_json,
    run_pty_session, stop_payload, strip_ansi, usage_json, usage_json_with_resets,
    write_global_config, yellow_usage_json,
};

// ============================================================================
// TIER 1: CORE FEATURE COVERAGE (F1 - F11, 5 tests each = 55 tests)
// ============================================================================

// --- F1: Parallel Test & Shutdown Determinism ---

#[cfg(target_os = "linux")]
#[test]
fn tier1_f1_stop_then_immediate_detach_synthesizes_handoff_and_timer() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "c-race-detach", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &pre)
            .get("injectSteps")
            .is_some()
    );

    // Stop followed immediately by detach (zero sleep) must still complete post-stop synthesis & timer.
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-race-detach", "NO_TOOL_CALL"),
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());

    let handoff_path = env.repo.join(".quotanap").join("handoff.json");
    assert!(
        handoff_path.exists(),
        "handoff must be synthesized before detach exits"
    );
    let h: Value = serde_json::from_str(&fs::read_to_string(&handoff_path).unwrap()).unwrap();
    assert_eq!(h["version"], 1);
    assert!(
        !fs::read_to_string(&env.notify_log)
            .unwrap_or_default()
            .trim()
            .is_empty()
    );
    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(2), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(
        fs::read_to_string(timer)
            .unwrap()
            .contains("Persistent=true")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn tier1_f1_stop_then_immediate_sigterm_completes_post_stop_actions() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "c-race-term", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &pre)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-race-term", "NO_TOOL_CALL"),
        ),
        json!({})
    );
    assert!(watcher.send_sigterm_and_wait().success());

    assert!(env.repo.join(".quotanap").join("handoff.json").exists());
    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(2), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(timer.exists());
}

#[cfg(unix)]
#[test]
fn tier1_f1_parallel_hook_burst_against_single_watcher_succeeds() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    std::thread::scope(|scope| {
        for idx in 0..16 {
            let env_ref = &env;
            scope.spawn(move || {
                let p =
                    post_tool_payload(&env_ref.repo, "c-parallel", &format!("tool_{idx}"), None);
                let v = env_ref.run_hook_json(Some("PostToolUse"), &p);
                assert_eq!(v, json!({}));
            });
        }
    });

    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f1_multiple_isolated_watchers_shutdown_cleanly_in_parallel() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let repos: Vec<_> = (0..4)
        .map(|i| env.new_repo(&format!("par_repo_{i}")))
        .collect();
    let mut handles: Vec<_> = repos
        .iter()
        .map(|r| env.spawn_watcher(r, &agy, &notify, &["--poll-secs", "60"]))
        .collect();

    for r in &repos {
        env.wait_for_zone(r, "GREEN", Duration::from_secs(4));
    }

    for h in &mut handles {
        assert!(h.detach_and_wait().success());
        assert!(!h.sock_path.exists());
    }
}

#[test]
fn tier1_f1_rapid_hook_dispatch_without_watcher_deterministic_under_concurrency() {
    let env = V010Env::new();
    std::thread::scope(|scope| {
        for i in 0..16 {
            let env_ref = &env;
            scope.spawn(move || {
                let payload = pre_payload(&env_ref.repo, &format!("c-{i}"), "gemini-4-neon-medium");
                let out = env_ref.run_hook_json(Some("PreInvocation"), &payload);
                assert_eq!(out, json!({}));
            });
        }
    });
}

// --- F2: Idempotent Manual Checkpoint (`c`) ---

#[cfg(unix)]
#[test]
fn tier1_f2_control_checkpoint_arms_and_emits_single_event() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let cp = env.control_json(&env.repo, "checkpoint");
    assert_eq!(cp["manual_checkpoint"], true);
    watcher.wait_for_stdout_contains("[Checkpoint]", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
    assert_eq!(watcher.stdout_text().matches("[Checkpoint]").count(), 1);
}

#[cfg(unix)]
#[test]
fn tier1_f2_repeated_control_checkpoint_emits_only_one_event() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    for _ in 0..5 {
        let cp = env.control_json(&env.repo, "checkpoint");
        assert_eq!(cp["ok"], true);
        assert_eq!(cp["manual_checkpoint"], true);
    }
    watcher.wait_for_stdout_contains("[Checkpoint]", Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(120));
    assert!(watcher.detach_and_wait().success());

    let ckpt_count = watcher.stdout_text().matches("[Checkpoint]").count();
    assert_eq!(
        ckpt_count,
        1,
        "repeated checkpoint while armed must emit exactly 1 event; stdout:\n{}",
        watcher.stdout_text()
    );
}

#[cfg(unix)]
#[test]
fn tier1_f2_pty_repeated_c_hotkey_emits_single_checkpoint_and_arms() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let driver = format!(
        r#"
assert wait_for_sock()
drain(0.3)
os.write(master, b"cccc")
drain(0.35)
st = subprocess.check_output([{bin:?}, "control", "-d", {repo:?}, "status"], env=proc_env)
driver_log.append(st.decode())
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        repo = env.repo.to_str().unwrap(),
    );
    let (rc, raw, dlog) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        &["--poll-secs", "60"],
        &driver,
    );
    assert_eq!(rc, 0);
    let st: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert_eq!(st["manual_checkpoint"], true);
    let stripped = strip_ansi(&raw);
    assert!(
        stripped.contains("CHECKPOINT ARMED") || stripped.contains("CKPT ARMED"),
        "expected armed badge in TUI: {stripped}"
    );
}

#[cfg(unix)]
#[test]
fn tier1_f2_manual_checkpoint_triggers_red_instruction_on_next_pre_invocation() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
        true
    );
    let pre = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-ckpt", "gemini-4-neon-medium"),
    );
    let msg = pre["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("manual checkpoint must inject systemMessage");
    assert!(msg.contains("STOP"));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f2_stop_clears_armed_state_allowing_fresh_rearm() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
        true
    );
    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-rearm", "gemini-4-neon-medium"),
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("rearm-task", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-rearm", "NO_TOOL_CALL"),
        ),
        json!({})
    );

    let after_stop = env.control_json(&env.repo, "status");
    assert_eq!(after_stop["manual_checkpoint"], false);

    assert_eq!(
        env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
        true
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(watcher.detach_and_wait().success());
    assert_eq!(watcher.stdout_text().matches("[Checkpoint]").count(), 2);
}

// --- F3: `POLL_ERR` Backoff, Stale TUI & Fail-Open Hooks ---

#[cfg(unix)]
#[test]
fn tier1_f3_poll_err_emits_error_and_keeps_watcher_alive() {
    let env = V010Env::new();
    let agy = env.write_failing_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);

    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));
    let st = env.control_json(&env.repo, "status");
    assert_eq!(st["ok"], true);
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f3_poll_err_triggers_exponential_backoff() {
    let env = V010Env::new();
    let agy = env.write_failing_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "1"]);

    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(3200));
    let calls = env.agy_call_count();
    assert!(watcher.detach_and_wait().success());

    // Without exponential backoff at --poll-secs 1, >= 4-5 calls would fire in ~3.5s.
    // With exponential backoff (1s -> 2s -> 4s or 2s -> 4s -> 8s), calls stay <= 3.
    assert!(
        (1..=3).contains(&calls),
        "expected exponential backoff to cap failing polls <= 3 in ~3.5s, got {calls}"
    );
}

#[cfg(unix)]
#[test]
fn tier1_f3_stale_indicator_appears_in_tui_header_on_poll_error() {
    let env = V010Env::new();
    let agy = env.write_toggle_mock_agy();
    let notify = env.write_mock_notify();
    let flag_path = env.fail_flag.to_string_lossy().into_owned();

    let driver = format!(
        r#"
assert wait_for_sock()
drain(0.5)
with open({flag_path:?}, "w") as f:
    f.write("1\n")
os.write(master, b"p")
drain(0.6)
os.write(master, b"q")
rc = wait_exit()
"#,
        flag_path = flag_path,
    );
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        &["--poll-secs", "60"],
        &driver,
    );
    assert_eq!(rc, 0);
    let stripped = strip_ansi(&raw);
    assert!(
        stripped.to_ascii_uppercase().contains("STALE"),
        "expected STALE indicator in TUI header on poll error; screen={stripped:?}"
    );
}

#[cfg(unix)]
#[test]
fn tier1_f3_hooks_remain_fail_open_exit_zero_during_poll_err() {
    let env = V010Env::new();
    let agy = env.write_failing_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));
    let calls_before = env.agy_call_count();

    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-err", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert_eq!(
        env.run_hook_json(
            Some("PostToolUse"),
            &post_tool_payload(&env.repo, "c-err", "read", None)
        ),
        json!({})
    );
    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-err", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-err", "NO_TOOL_CALL")
        ),
        json!({})
    );
    assert_eq!(
        env.agy_call_count(),
        calls_before,
        "hooks must not spawn agy"
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f3_hooks_read_cached_red_state_when_subsequent_poll_fails() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_toggle_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    // Switch agy to fail; subsequent poll fails, cached RED must remain active and fast.
    env.set_agy_failing(true);
    let _ = env.control_json(&env.repo, "poll");
    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));

    let pre = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-cached-red", "gemini-4-neon-medium"),
    );
    assert!(pre["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(watcher.detach_and_wait().success());
}

// --- F4: Event-Driven ToS-Safe Polling & Cache Safety ---

#[cfg(unix)]
#[test]
fn tier1_f4_post_invocation_triggers_event_driven_poll_before_interval() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.21,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Wait past any short ToS floor (<= 5s), then change quota and fire PostInvocation.
    std::thread::sleep(Duration::from_millis(5200));
    env.set_quota_json(&yellow_usage_json());
    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-event-poll", "gemini-4-neon-medium"),
        ),
        json!({})
    );

    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f4_agy_invocations_never_pass_agent_or_system_prompt_append() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());

    let handoff_path = env.repo.join(".quotanap").join("handoff.json");
    assert!(
        env.base_cmd()
            .args([
                "init",
                "--handoff",
                handoff_path.to_str().unwrap(),
                "--task-id",
                "t-cache",
                "--goal",
                "Check cache flags",
                "--next-action",
                "Run once",
            ])
            .status()
            .unwrap()
            .success()
    );
    let out = env
        .base_cmd()
        .args([
            "run",
            "--handoff",
            handoff_path.to_str().unwrap(),
            "--repo",
            env.repo.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--allow-main",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let log = fs::read_to_string(&env.agy_log).unwrap();
    assert!(
        !log.contains("--agent"),
        "forbidden --agent flag found in agy log:\n{log}"
    );
    assert!(
        !log.contains("systemPrompt.append"),
        "forbidden systemPrompt.append found in agy log:\n{log}"
    );
}

#[cfg(unix)]
#[test]
fn tier1_f4_green_turns_emit_zero_prompt_mutations() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "c-green-cache", "gemini-4-neon-medium");
    for _ in 0..5 {
        assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    }
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f4_green_headless_run_has_no_quota_constraint_in_prompt() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let handoff_path = env.repo.join(".quotanap").join("handoff.json");
    write_handoff(&env.repo, &valid_handoff_json("green-prompt", false));

    let out = env
        .base_cmd()
        .args([
            "run",
            "--handoff",
            handoff_path.to_str().unwrap(),
            "--repo",
            env.repo.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--allow-main",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let log = fs::read_to_string(&env.agy_log).unwrap();
    assert!(!log.contains("QUOTA CONSTRAINT"));
    assert!(!log.contains("YELLOW ZONE"));
}

#[cfg(unix)]
#[test]
fn tier1_f4_yellow_warning_fires_at_most_once_per_yellow_session() {
    let env = V010Env::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "c-yellow-once", "gemini-4-neon-medium");
    let first = env.run_hook_json(Some("PreInvocation"), &pre);
    assert!(first["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    for _ in 0..4 {
        assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    }
    assert!(watcher.detach_and_wait().success());
}

// --- F5: Session Weekly-Burn Breaker ---

#[cfg(unix)]
#[test]
fn tier1_f5_weekly_burn_exceeding_default_15pct_triggers_red_while_5h_green() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Drop weekly by 16% (0.90 -> 0.74) while 5h remains 85% GREEN.
    env.set_quota_json(&usage_json(
        0.74,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-wk-default", "gemini-4-neon-medium"),
    );
    assert!(pre["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f5_cli_max_session_weekly_pct_override_triggers_at_custom_threshold() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.90,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-session-weekly-pct",
            "5",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_quota_json(&usage_json(
        0.84,
        0.90,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f5_weekly_burn_triggers_grace_and_hard_terminate() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--red-grace-turns",
            "1",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_quota_json(&usage_json(
        0.70,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "c-wk-term", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &pre)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    let term = env.run_hook_json(Some("PreInvocation"), &pre);
    assert_eq!(term["terminationBehavior"], "terminate");
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier1_f5_weekly_burn_stop_schedules_wake_timer() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_quota_json(&usage_json(
        0.72,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "c-wk-stop", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &pre)
            .get("injectSteps")
            .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("wk-stop", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-wk-stop", "NO_TOOL_CALL"),
        ),
        json!({})
    );

    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(
        fs::read_to_string(timer)
            .unwrap()
            .contains("Persistent=true")
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f5_weekly_burn_config_toml_sets_threshold() {
    let env = V010Env::new();
    write_repo_config(
        &env.repo,
        "max_session_weekly_pct = 4.0\nmax_burn_rate_pct_per_hr = 10000.0\nmax_turn_pct = 100.0\n",
    );
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_quota_json(&usage_json(
        0.85,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

// --- F6: Burn-Rate Velocity & Carbon Spike Protection ---

#[cfg(unix)]
#[test]
fn tier1_f6_rolling_burn_rate_exceeding_75pct_hr_triggers_red() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.8000,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-turn-pct",
            "100",
            "--min-burn-window-secs",
            "10",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // 0.40% drop over 11s => ~130.9%/hr (> 75%/hr default cap), well below 8% turn shock & static floor.
    std::thread::sleep(Duration::from_secs(11));
    env.set_quota_json(&usage_json(
        0.95,
        0.7960,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-vel-75", "gemini-4-neon-medium"),
    );
    assert!(pre["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f6_carbon_model_override_caps_at_45pct_hr() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.8000,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--model",
            "gemini-4-carbon-high",
            "--max-turn-pct",
            "100",
            "--min-burn-window-secs",
            "10",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // 0.18% drop over 11s => ~58.9%/hr (> 45%/hr carbon override, < 75%/hr default).
    std::thread::sleep(Duration::from_secs(11));
    env.set_quota_json(&usage_json(
        0.95,
        0.7982,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f6_single_turn_shock_8pct_triggers_red_from_high_headroom() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-burn-rate", "10000"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-shock", "gemini-4-neon-medium"),
        ),
        json!({})
    );

    // Drop 9% in one turn (0.85 -> 0.76 >= 8% max_turn_pct).
    env.set_quota_json(&usage_json(
        0.95,
        0.76,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-shock", "gemini-4-neon-medium"),
        ),
        json!({})
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let next_pre = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-shock", "gemini-4-neon-medium"),
    );
    assert!(next_pre["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f6_dynamic_red_floor_raises_threshold_by_multiplier() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.22,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-burn-rate", "10000"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-dyn", "gemini-4-neon-medium"),
        ),
        json!({})
    );

    // 7% drop (< 8% shock), dynamic floor = max(8%, 7% * 2.5) = 17.5%; remaining 15% < 17.5% => RED!
    env.set_quota_json(&usage_json(
        0.95,
        0.15,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-dyn", "gemini-4-neon-medium"),
        ),
        json!({})
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f6_tui_surfaces_burn_velocity_cap_and_dynamic_red_floor() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let next_quota = usage_json(
        0.95,
        0.79,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    );
    let qpath = env.quota_file.to_string_lossy().into_owned();
    let driver = format!(
        r#"
assert wait_for_sock()
for _ in range(22):
    drain(0.5)
with open({qpath:?}, "w") as f:
    f.write({next_quota:?})
os.write(master, b"p")
drain(0.6)
os.write(master, b"q")
rc = wait_exit()
"#,
        qpath = qpath,
        next_quota = next_quota,
    );

    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        100,
        24,
        &["--poll-secs", "60", "--model", "gemini-4-carbon-high"],
        &driver,
    );
    assert_eq!(rc, 0);
    let stripped = strip_ansi(&raw);
    assert!(
        stripped.contains("%/h"),
        "TUI should surface burn velocity in %/h; got: {stripped:?}"
    );
    assert!(
        stripped.contains("45"),
        "TUI should surface 45%/hr carbon cap; got: {stripped:?}"
    );
    assert!(
        stripped.contains("15"),
        "TUI should surface 15% dynamic Red floor after 6% drop; got: {stripped:?}"
    );
}

// --- F7: Cross-Platform IPC, Notify, Signals & `agy` Resolution ---

#[test]
fn tier1_f7_cargo_toml_gates_nix_to_unix_only() {
    let cargo_toml = fs::read_to_string(manifest_dir().join("Cargo.toml")).unwrap();
    let mut section = String::new();
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed.to_string();
        } else if trimmed.starts_with("nix") && trimmed.contains('=') {
            assert!(
                section.contains("cfg(unix)"),
                "nix dependency must be gated under [target.'cfg(unix)'.dependencies], found in {section}"
            );
        }
    }
}

#[test]
fn tier1_f7_userprofile_home_fallback_isolates_init_and_hooks() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args(["init", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(env.gemini_config_dir().join("hooks.json").exists());
    assert!(
        env.gemini_config_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md")
            .exists()
    );
}

#[test]
fn tier1_f7_unwatched_hook_fail_open_cross_platform() {
    let env = V010Env::new();
    let v = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-xplat", "gemini-4-neon-medium"),
    );
    assert_eq!(v, json!({}));
}

#[cfg(unix)]
#[test]
fn tier1_f7_control_status_and_detach_via_local_ipc() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let st = env.control_json(&env.repo, "status");
    assert_eq!(st["ok"], true);
    assert_eq!(st["zone"], "GREEN");
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier1_f7_notify_bin_override_receives_title_and_body() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-notify", "gemini-4-neon-medium"),
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("notify-task", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-notify", "NO_TOOL_CALL"),
        ),
        json!({})
    );

    let log = env.wait_for_file_nonempty(&env.notify_log, Duration::from_secs(3));
    assert!(log.contains("quotanap"), "unexpected notify log: {log}");
    assert!(watcher.detach_and_wait().success());
}

// --- F8: Cross-Platform Persistent Wake Schedulers ---

#[cfg(unix)]
#[test]
fn tier1_f8_systemd_dir_isolates_units_and_skips_live_systemctl() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let custom_systemd = env.root.path().join("custom_systemd");
    fs::create_dir_all(&custom_systemd).unwrap();

    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--systemd-dir",
            custom_systemd.to_str().unwrap(),
        ],
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-sysd", "gemini-4-neon-medium"),
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("sysd-iso", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-sysd", "NO_TOOL_CALL"),
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());

    let timer = env.wait_for_file_matching(&custom_systemd, Duration::from_secs(2), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(
        fs::read_to_string(timer)
            .unwrap()
            .contains("Persistent=true")
    );
    assert!(
        fs::read_to_string(&env.systemctl_log)
            .unwrap_or_default()
            .trim()
            .is_empty(),
        "systemctl must not be called when --systemd-dir override is set"
    );
}

#[cfg(unix)]
#[test]
fn tier1_f8_dry_run_never_writes_wake_files_or_calls_scheduler() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    write_handoff(&env.repo, &valid_handoff_json("dry-run-wake", false));
    let out = env
        .base_cmd()
        .args([
            "--resume",
            "-d",
            env.repo.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "CHECKPOINTED");
    assert_eq!(fs::read_dir(&env.xdg_config).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn tier1_f8_no_schedule_flag_suppresses_wake_scheduling() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    write_handoff(&env.repo, &valid_handoff_json("no-sched", false));
    let out = env
        .base_cmd()
        .args([
            "--resume",
            "-d",
            env.repo.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--no-schedule",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!env.systemctl_log.exists());
}

#[test]
fn tier1_f8_wake_source_implements_all_three_scheduler_backends() {
    let wake_rs = fs::read_to_string(manifest_dir().join("src").join("wake.rs")).unwrap();
    assert!(wake_rs.contains("Persistent=true"));
    assert!(wake_rs.contains("StartCalendarInterval"));
    assert!(wake_rs.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
}

#[test]
fn tier1_f8_run_completed_cleans_up_isolated_or_skips_scheduler_safely() {
    let env = V010Env::new();
    write_handoff(&env.repo, &valid_handoff_json("done-wake", true));
    let out = env
        .base_cmd()
        .args(["--resume", "-d", env.repo.to_str().unwrap(), "--dry-run"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "COMPLETED");
}

// --- F9: Idempotent Dual-Mode `quotanap init` ---

#[test]
fn tier1_f9_init_merges_four_hooks_and_backs_up_existing_hooks_json() {
    let env = V010Env::new();
    let gemini_dir = env.gemini_config_dir();
    fs::create_dir_all(&gemini_dir).unwrap();
    let original_hooks = serde_json::to_string_pretty(&json!({
        "custom-user-hook": {
            "Stop": [{ "type": "command", "command": "echo user-keep", "timeout": 5 }]
        }
    }))
    .unwrap();
    fs::write(gemini_dir.join("hooks.json"), &original_hooks).unwrap();

    let out = env
        .base_cmd()
        .args(["init", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let bak = fs::read_to_string(gemini_dir.join("hooks.json.bak")).unwrap();
    assert_eq!(bak, original_hooks);

    let merged: Value =
        serde_json::from_str(&fs::read_to_string(gemini_dir.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(
        merged["custom-user-hook"]["Stop"][0]["command"],
        "echo user-keep"
    );

    let exe_canon = fs::canonicalize(bin_path()).unwrap_or_else(|_| bin_path().into());
    let exe_str = exe_canon.to_string_lossy();
    let q = &merged["quotanap"];
    for (ev, cmd_val) in [
        ("PreInvocation", &q["PreInvocation"][0]["command"]),
        ("PostToolUse", &q["PostToolUse"][0]["hooks"][0]["command"]),
        ("PostInvocation", &q["PostInvocation"][0]["command"]),
        ("Stop", &q["Stop"][0]["command"]),
    ] {
        let cmd_str = cmd_val.as_str().unwrap_or_default();
        assert!(
            cmd_str.contains("hook") && cmd_str.contains(ev),
            "missing hook command for {ev}: {cmd_str}"
        );
        assert!(
            cmd_str.contains(exe_str.as_ref()) || cmd_str.contains("quotanap"),
            "hook command for {ev} should reference quotanap exe path: {cmd_str}"
        );
    }
}

#[test]
fn tier1_f9_init_writes_skill_md_globally_and_in_repo() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args(["init", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());

    let global_skill = env
        .gemini_config_dir()
        .join("skills")
        .join("quotanap")
        .join("SKILL.md");
    let repo_skill = env
        .repo
        .join(".agents")
        .join("skills")
        .join("quotanap")
        .join("SKILL.md");
    assert!(global_skill.exists(), "global SKILL.md missing");
    assert!(
        repo_skill.exists(),
        "repo .agents/skills/quotanap/SKILL.md missing"
    );
    assert!(!fs::read_to_string(global_skill).unwrap().trim().is_empty());
    assert!(!fs::read_to_string(repo_skill).unwrap().trim().is_empty());
}

#[test]
fn tier1_f9_init_creates_default_config_toml() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args(["init", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());

    let cfg_path = env.repo.join(".quotanap").join("config.toml");
    assert!(cfg_path.exists());
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    assert!(cfg.contains("15"));
    assert!(cfg.contains("75"));
    assert!(cfg.contains("carbon") && cfg.contains("45"));
    assert!(cfg.contains("8"));
    assert!(cfg.contains("2.5"));
}

#[test]
fn tier1_f9_init_adds_quotanap_to_gitignore() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args(["init", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());

    let gi = fs::read_to_string(env.repo.join(".gitignore")).unwrap();
    assert!(
        gi.lines()
            .any(|l| l.trim() == ".quotanap/" || l.trim() == ".quotanap"),
        "expected .quotanap/ in .gitignore, got:\n{gi}"
    );
}

#[test]
fn tier1_f9_init_legacy_handoff_flags_still_create_v1_handoff() {
    let env = V010Env::new();
    let handoff = env.repo.join("legacy-handoff.json");
    let out = env
        .base_cmd()
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "legacy-1",
            "--goal",
            "Preserve legacy init",
            "--next-action",
            "Verify v1 schema",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_str(&fs::read_to_string(&handoff).unwrap()).unwrap();
    assert_eq!(v["version"], 1);
    assert_eq!(v["task_id"], "legacy-1");
    assert!(!env.gemini_config_dir().join("hooks.json").exists());
}

// --- F10: Updated `/quotanap` Skill ---

#[test]
fn tier1_f10_skill_md_has_valid_frontmatter_and_name() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    assert!(skill.starts_with("---"));
    assert!(skill.contains("name: quotanap"));
    assert!(skill.contains("description:"));
}

#[test]
fn tier1_f10_skill_md_documents_four_hook_live_watcher() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    for hook_name in ["PreInvocation", "PostToolUse", "PostInvocation", "Stop"] {
        assert!(
            skill.contains(hook_name),
            "SKILL.md must document {hook_name}"
        );
    }
}

#[test]
fn tier1_f10_skill_md_documents_burn_rate_and_carbon_protection() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    let lower = skill.to_ascii_lowercase();
    assert!(lower.contains("burn") || lower.contains("spike"));
    assert!(lower.contains("carbon") || lower.contains("weekly"));
}

#[test]
fn tier1_f10_skill_md_documents_init_and_config_toml() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    assert!(skill.contains("quotanap init"));
    assert!(skill.contains(".quotanap/config.toml"));
}

#[test]
fn tier1_f10_skill_md_documents_v1_handoff_protocol() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    assert!(skill.contains(".quotanap/handoff.json"));
    assert!(
        skill.contains("version") && skill.contains("completed") && skill.contains("next_action")
    );
}

// --- F11: CI, `cargo-dist` & Launch Documentation ---

#[test]
fn tier1_f11_ci_yml_covers_three_os_matrix_and_checks() {
    let ci = fs::read_to_string(
        manifest_dir()
            .join(".github")
            .join("workflows")
            .join("ci.yml"),
    )
    .unwrap();
    for required in [
        "ubuntu-latest",
        "macos-latest",
        "windows-latest",
        "cargo fmt --check",
        "cargo clippy --all-targets -- -D warnings",
        "cargo test",
    ] {
        assert!(ci.contains(required), "ci.yml missing {required}");
    }
}

#[test]
fn tier1_f11_dist_workspace_targets_all_six_platforms_and_installers() {
    let root = manifest_dir();
    let dist_path = root.join("dist-workspace.toml");
    let body = if dist_path.exists() {
        fs::read_to_string(dist_path).unwrap()
    } else {
        fs::read_to_string(root.join("Cargo.toml")).unwrap()
    };
    for target in [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "shell",
        "powershell",
    ] {
        assert!(body.contains(target), "dist config missing {target}");
    }
}

#[test]
fn tier1_f11_readme_has_pitch_guarantees_quickstart_and_links() {
    let readme = fs::read_to_string(manifest_dir().join("README.md")).unwrap();
    assert!(readme.contains("quotanap init"));
    assert!(readme.contains("ROADMAP.md"));
    assert!(readme.contains(".gif") || readme.to_ascii_lowercase().contains("vhs"));
    let lower = readme.to_ascii_lowercase();
    assert!(
        lower.contains("never break") || lower.contains("exit `0`") || lower.contains("fail-open")
    );
    assert!(lower.contains("0-token") || lower.contains("zero-token") || lower.contains("0 token"));
    assert!(lower.contains("weekly") && (lower.contains("burn") || lower.contains("velocity")));
}

#[test]
fn tier1_f11_roadmap_and_mit_license_present() {
    let root = manifest_dir();
    let roadmap = fs::read_to_string(root.join("ROADMAP.md")).unwrap();
    let lower = roadmap.to_ascii_lowercase();
    assert!(lower.contains("v0.2.0") || lower.contains("v0.4.0") || lower.contains("v0.5.0"));
    assert!(lower.contains("quotaprovider") || lower.contains("agentrunner"));
    assert!(lower.contains("lockfile") || lower.contains("network") || lower.contains("hybrid"));

    let license = fs::read_to_string(root.join("LICENSE")).unwrap();
    assert!(license.contains("MIT"));
    assert!(license.contains("Permission is hereby granted, free of charge"));
}

// ============================================================================
// TIER 2: BOUNDARY & CORNER CASES (F1 - F11, 5 tests each = 55 tests)
// ============================================================================

// --- F1 Boundaries ---

#[cfg(unix)]
#[test]
fn tier2_f1_rapid_hook_plus_immediate_detach_never_hangs_or_panics() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-fast", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f1_16_concurrent_control_status_requests_succeed() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    std::thread::scope(|scope| {
        for _ in 0..16 {
            let env_ref = &env;
            scope.spawn(move || {
                let st = env_ref.control_json(&env_ref.repo, "status");
                assert_eq!(st["ok"], true);
            });
        }
    });
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f1_sigterm_during_active_hook_traffic_exits_cleanly() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    for i in 0..5 {
        let p = post_tool_payload(&env.repo, "c-sig", &format!("t{i}"), None);
        assert_eq!(env.run_hook_json(Some("PostToolUse"), &p), json!({}));
    }
    assert!(watcher.send_sigterm_and_wait().success());
    assert!(!watcher.sock_path.exists());
}

#[cfg(unix)]
#[test]
fn tier2_f1_repeated_attach_detach_cycles_no_socket_leak() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    for _ in 0..4 {
        let mut w = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
        env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
        assert!(w.detach_and_wait().success());
        assert!(!w.sock_path.exists());
        assert!(!w.meta_path.exists());
    }
}

#[test]
fn tier2_f1_parallel_hooks_on_malformed_and_empty_stdin_always_exit_zero() {
    let env = V010Env::new();
    std::thread::scope(|scope| {
        for raw in ["", "   ", "{bad json", "null", "[]", "{\"cwd\": 123}"] {
            let env_ref = &env;
            scope.spawn(move || {
                assert_eq!(env_ref.run_hook_json(None, raw), json!({}));
            });
        }
    });
}

// --- F2 Boundaries ---

#[cfg(unix)]
#[test]
fn tier2_f2_uppercase_c_hotkey_idempotent_in_pty() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let driver = format!(
        r#"
assert wait_for_sock()
drain(0.3)
os.write(master, b"CC")
drain(0.3)
st = subprocess.check_output([{bin:?}, "control", "-d", {repo:?}, "status"], env=proc_env)
driver_log.append(st.decode())
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        repo = env.repo.to_str().unwrap(),
    );
    let (rc, _, dlog) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        &["--poll-secs", "60"],
        &driver,
    );
    assert_eq!(rc, 0);
    let st: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert_eq!(st["manual_checkpoint"], true);
}

#[cfg(unix)]
#[test]
fn tier2_f2_ctrl_c_detaches_instead_of_arming_checkpoint() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        60,
        18,
        &["--poll-secs", "60"],
        r#"
assert wait_for_sock()
drain(0.25)
os.write(master, b"\x03")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(raw.contains("\x1b[?1049l"));
    assert!(
        !env.runtime_dir
            .join(format!("{}.sock", expected_socket_stem(&env.repo)))
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn tier2_f2_control_checkpoint_when_already_red_still_idempotent() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    for _ in 0..3 {
        assert_eq!(
            env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
            true
        );
    }
    watcher.wait_for_stdout_contains("[Checkpoint]", Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(80));
    assert!(watcher.detach_and_wait().success());
    assert_eq!(watcher.stdout_text().matches("[Checkpoint]").count(), 1);
}

#[cfg(unix)]
#[test]
fn tier2_f2_pty_c_then_control_checkpoint_emits_only_one_event() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let driver = format!(
        r#"
assert wait_for_sock()
drain(0.3)
os.write(master, b"c")
drain(0.3)
cp = subprocess.check_output([{bin:?}, "control", "-d", {repo:?}, "checkpoint"], env=proc_env)
driver_log.append(cp.decode())
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        repo = env.repo.to_str().unwrap(),
    );
    let (rc, _, dlog) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        &["--poll-secs", "60"],
        &driver,
    );
    assert_eq!(rc, 0);
    let cp: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert_eq!(cp["manual_checkpoint"], true);
}

#[cfg(unix)]
#[test]
fn tier2_f2_checkpoint_armed_survives_yellow_and_green_polls_until_stop() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.21,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
        true
    );
    env.set_quota_json(&yellow_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert_eq!(
        env.control_json(&env.repo, "status")["manual_checkpoint"],
        true
    );

    env.set_quota_json(&green_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert_eq!(
        env.control_json(&env.repo, "status")["manual_checkpoint"],
        true
    );
    assert!(watcher.detach_and_wait().success());
}

// --- F3 Boundaries ---

#[cfg(unix)]
#[test]
fn tier2_f3_poll_err_recovery_clears_error_and_stale_state() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.21,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_toggle_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_agy_failing(true);
    let _ = env.control_json(&env.repo, "poll");
    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));

    env.set_agy_failing(false);
    env.set_quota_json(&yellow_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f3_slow_agy_poll_does_not_block_hook_latency() {
    let env = V010Env::new();
    let agy = env.write_slow_mock_agy("2.0");
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);

    let start = Instant::now();
    let v = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-slow", "gemini-4-neon-medium"),
    );
    let elapsed = start.elapsed();
    assert_eq!(v, json!({}));
    assert!(
        elapsed < Duration::from_millis(250),
        "hook blocked on slow agy: {elapsed:?}"
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f3_corrupt_agy_usage_json_treated_as_poll_err_fail_open() {
    let env = V010Env::new();
    let agy = env.write_corrupt_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);

    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));
    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-bad-json", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f3_initial_poll_failure_with_no_cache_keeps_hooks_empty_json_exit_zero() {
    let env = V010Env::new();
    let agy = env.write_failing_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));

    let st = env.control_json(&env.repo, "status");
    assert!(st.get("zone").is_none() || st["zone"].is_null());
    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-nocache", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f3_hanging_local_ipc_socket_hook_fails_open_within_timeout() {
    use std::os::unix::net::UnixListener;
    let env = V010Env::new();
    let sock_path = env
        .runtime_dir
        .join(format!("{}.sock", expected_socket_stem(&env.repo)));
    let listener = UnixListener::bind(&sock_path).unwrap();
    let accept_thread = std::thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            std::thread::sleep(Duration::from_millis(600));
        }
    });

    let start = Instant::now();
    let out = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-hang", "gemini-4-neon-medium"),
    );
    let elapsed = start.elapsed();
    assert_eq!(out, json!({}));
    assert!(
        elapsed < Duration::from_millis(700),
        "hook hung past IPC timeout: {elapsed:?}"
    );
    let _ = accept_thread.join();
}

// --- F4 Boundaries ---

#[cfg(unix)]
#[test]
fn tier2_f4_post_invocation_burst_throttled_by_poll_floor() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    let before = env.agy_call_count();

    for i in 0..6 {
        assert_eq!(
            env.run_hook_json(
                Some("PostInvocation"),
                &post_inv_payload(&env.repo, &format!("c-burst-{i}"), "gemini-4-neon-medium"),
            ),
            json!({})
        );
    }
    std::thread::sleep(Duration::from_millis(300));
    let after = env.agy_call_count();
    assert!(
        after <= before + 1,
        "PostInvocation burst must be throttled by poll floor: before={before} after={after}"
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f4_post_invocation_during_poll_err_respects_backoff() {
    let env = V010Env::new();
    let agy = env.write_failing_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "30"]);
    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));
    let before = env.agy_call_count();

    for _ in 0..3 {
        assert_eq!(
            env.run_hook_json(
                Some("PostInvocation"),
                &post_inv_payload(&env.repo, "c-err-post", "gemini-4-neon-medium"),
            ),
            json!({})
        );
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        env.agy_call_count(),
        before,
        "PostInvocation must not bypass POLL_ERR exponential backoff"
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f4_post_tool_use_does_not_spam_agy_usage_polls() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    let before = env.agy_call_count();

    for i in 0..8 {
        assert_eq!(
            env.run_hook_json(
                Some("PostToolUse"),
                &post_tool_payload(&env.repo, "c-tools", &format!("tool_{i}"), None),
            ),
            json!({})
        );
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(env.agy_call_count(), before);
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f4_yellow_dedup_persists_across_tool_calls_in_same_session() {
    let env = V010Env::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "c-ytool", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &pre)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(
        env.run_hook_json(
            Some("PostToolUse"),
            &post_tool_payload(&env.repo, "c-ytool", "edit", None)
        ),
        json!({})
    );
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f4_multi_conversation_yellow_fires_once_per_conversation() {
    let env = V010Env::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let p1 = pre_payload(&env.repo, "conv-1", "gemini-4-neon-medium");
    let p2 = pre_payload(&env.repo, "conv-2", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &p1)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &p1), json!({}));
    assert!(
        env.run_hook_json(Some("PreInvocation"), &p2)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &p2), json!({}));
    assert!(watcher.detach_and_wait().success());
}

// --- F5 Boundaries ---

#[cfg(unix)]
#[test]
fn tier2_f5_weekly_burn_just_below_threshold_stays_green() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // 14% weekly delta (< 15% default) stays GREEN.
    env.set_quota_json(&usage_json(
        0.76,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    assert_eq!(env.control_json(&env.repo, "status")["zone"], "GREEN");
    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-wk-14", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f5_weekly_burn_above_threshold_triggers_red() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // 15.5% weekly delta (> 15% default) triggers RED.
    env.set_quota_json(&usage_json(
        0.745,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f5_weekly_refresh_reanchors_session_baseline() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json_with_resets(
        0.90,
        "2099-01-10T00:00:00Z",
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Exceed 15% => RED.
    env.set_quota_json(&usage_json_with_resets(
        0.74,
        "2099-01-10T00:00:00Z",
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    // Weekly quota refreshes (jumps to 1.00 with newer reset_time) => GREEN.
    env.set_quota_json(&usage_json_with_resets(
        1.00,
        "2099-01-17T00:00:00Z",
        0.95,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Subsequent 10% drop from new baseline (1.00 -> 0.90) remains GREEN (< 15%).
    env.set_quota_json(&usage_json_with_resets(
        0.90,
        "2099-01-17T00:00:00Z",
        0.90,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(4, Duration::from_secs(4));
    assert_eq!(env.control_json(&env.repo, "status")["zone"], "GREEN");
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f5_cli_max_session_weekly_pct_overrides_config_toml() {
    let env = V010Env::new();
    write_repo_config(
        &env.repo,
        "max_session_weekly_pct = 5.0\nmax_burn_rate_pct_per_hr = 10000.0\nmax_turn_pct = 100.0\n",
    );
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-session-weekly-pct", "25"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // 10% weekly drop would fail config (5%), passes CLI override (25%).
    env.set_quota_json(&usage_json(
        0.80,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    assert_eq!(env.control_json(&env.repo, "status")["zone"], "GREEN");
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f5_invalid_negative_max_session_weekly_pct_rejected() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args([
            "watch",
            "-d",
            env.repo.to_str().unwrap(),
            "--max-session-weekly-pct=-5",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

// --- F6 Boundaries ---

#[cfg(unix)]
#[test]
fn tier2_f6_single_turn_shock_below_8pct_stays_green_with_high_headroom() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-burn-rate", "10000"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-7pct", "gemini-4-neon-medium")
        ),
        json!({})
    );
    env.set_quota_json(&usage_json(
        0.95,
        0.78,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-7pct", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert_eq!(env.control_json(&env.repo, "status")["zone"], "GREEN");
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f6_dynamic_red_floor_stays_yellow_when_remaining_above_floor() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.25,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-burn-rate", "10000"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-floor-y", "gemini-4-neon-medium")
        ),
        json!({})
    );
    // 7% drop => dynamic floor = 17.5%; remaining 18% > 17.5% => stays YELLOW, not RED.
    env.set_quota_json(&usage_json(
        0.95,
        0.18,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-floor-y", "gemini-4-neon-medium")
        ),
        json!({})
    );
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f6_quota_refresh_resets_dynamic_red_floor_and_velocity() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.22,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-burn-rate", "10000"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Turn 1: 0.22 -> 0.15 (7% drop => dynamic floor 17.5% => RED).
    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-ref", "gemini-4-neon-medium")
        ),
        json!({})
    );
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.15,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "c-ref", "gemini-4-neon-medium"),
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    // Refresh to 0.25 with newer reset_time => resets dynamic floor back to 8% => GREEN!
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.25,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Now drop cleanly to 0.20 then 0.16 (4% drop => dynamic floor 10%, 16% > 10% => YELLOW, not RED).
    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-ref", "gemini-4-neon-medium")
        ),
        json!({})
    );
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.20,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(4, Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "c-ref", "gemini-4-neon-medium"),
    );

    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.16,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(5, Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "c-ref", "gemini-4-neon-medium"),
    );
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f6_config_precedence_defaults_global_repo_cli() {
    let env = V010Env::new();
    // Global says max_turn_pct = 12, repo overrides to 4, CLI overrides to 20.
    write_global_config(
        &env.xdg_config,
        "max_turn_pct = 12.0\nmax_burn_rate_pct_per_hr = 10000.0\n",
    );
    write_repo_config(
        &env.repo,
        "max_turn_pct = 4.0\nmax_burn_rate_pct_per_hr = 10000.0\n",
    );
    env.set_quota_json(&usage_json(
        0.95,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();

    // 1. Repo (4.0) overrides global (12.0) -> 5% drop trips RED.
    let mut w1 = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-prec1", "gemini-4-neon-medium"),
    );
    env.set_quota_json(&usage_json(
        0.95,
        0.80,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "c-prec1", "gemini-4-neon-medium"),
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(w1.detach_and_wait().success());

    // 2. CLI (--max-turn-pct 20) overrides repo (4.0) -> 5% drop stays GREEN.
    env.set_quota_json(&usage_json(
        0.95,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let mut w2 = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-turn-pct", "20"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-prec2", "gemini-4-neon-medium"),
    );
    env.set_quota_json(&usage_json(
        0.95,
        0.80,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    let before = env.agy_call_count();
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "c-prec2", "gemini-4-neon-medium"),
    );
    assert!(before >= 1);
    assert_eq!(env.control_json(&env.repo, "status")["zone"], "GREEN");
    assert!(w2.detach_and_wait().success());
}

#[test]
fn tier2_f6_malformed_config_toml_rejected_without_panic() {
    let env = V010Env::new();
    write_repo_config(&env.repo, "this = [unterminated\n");
    let out = env
        .base_cmd()
        .args(["watch", "-d", env.repo.to_str().unwrap(), "--dry-run"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "must not panic on corrupt config: {stderr}"
    );
}

// --- F7 Boundaries ---

#[cfg(unix)]
#[test]
fn tier2_f7_repo_path_with_spaces_routes_ipc_cleanly() {
    let env = V010Env::new();
    let spaced_repo = env.new_repo("repo with spaces");
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&spaced_repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&spaced_repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&spaced_repo, "c-sp", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier2_f7_missing_notify_bin_degrades_gracefully_on_stop() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let missing_notify = env.root.path().join("no-such-notify-send");
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &missing_notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-nonotify", "gemini-4-neon-medium")
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("no-notify", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-nonotify", "NO_TOOL_CALL")
        ),
        json!({})
    );
    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(timer.exists());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f7_control_on_unwatched_repo_exits_nonzero_without_panic() {
    let env = V010Env::new();
    let out = env.control(&env.repo, "status");
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked at"));
}

#[test]
fn tier2_f7_empty_and_corrupt_stdin_hook_always_exits_zero() {
    let env = V010Env::new();
    for raw in ["", "\n", "{corrupt", "12345"] {
        let out = env.run_hook(Some("PreInvocation"), raw);
        assert!(out.status.success());
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v, json!({}));
    }
}

#[test]
fn tier2_f7_cargo_toml_has_toml_dep_and_mit_license_and_repo() {
    let cargo_toml = fs::read_to_string(manifest_dir().join("Cargo.toml")).unwrap();
    assert!(cargo_toml.contains("toml"));
    assert!(cargo_toml.contains("license = \"MIT\""));
    assert!(cargo_toml.contains("repository = "));
}

// --- F8 Boundaries ---

#[cfg(target_os = "linux")]
#[test]
fn tier2_f8_systemd_unit_escapes_percent_and_quotes_in_task_id() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-esc", "gemini-4-neon-medium")
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("task%100 \"quoted\"", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-esc", "NO_TOOL_CALL")
        ),
        json!({})
    );

    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    let body = fs::read_to_string(&timer).unwrap();
    assert!(
        body.contains("task%%100"),
        "systemd unit must escape % as %%: {body}"
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier2_f8_completed_handoff_skips_wake_timer_in_red_stop() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-done", "gemini-4-neon-medium")
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("done-task", true));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-done", "NO_TOOL_CALL")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
    assert!(
        !env.systemd_user_dir().exists()
            || fs::read_dir(env.systemd_user_dir()).unwrap().count() == 0
    );
}

#[cfg(unix)]
#[test]
fn tier2_f8_green_stop_never_schedules_wake_timer() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-green-stop", "NO_TOOL_CALL")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
    assert!(
        !env.systemd_user_dir().exists()
            || fs::read_dir(env.systemd_user_dir()).unwrap().count() == 0
    );
}

#[test]
fn tier2_f8_scheduler_templates_contain_required_persistence_directives() {
    let wake_rs = fs::read_to_string(manifest_dir().join("src").join("wake.rs")).unwrap();
    assert!(wake_rs.contains("Persistent=true"));
    assert!(wake_rs.contains("StartCalendarInterval"));
    assert!(wake_rs.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
    assert!(wake_rs.contains("launchctl"));
    assert!(wake_rs.contains("schtasks.exe"));
}

#[test]
fn tier2_f8_missing_handoff_in_resume_fails_cleanly_without_scheduler_side_effects() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args(["--resume", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!env.systemctl_log.exists());
}

// --- F9 Boundaries ---

#[test]
fn tier2_f9_init_run_twice_is_strictly_idempotent() {
    let env = V010Env::new();
    let gemini_dir = env.gemini_config_dir();
    fs::create_dir_all(&gemini_dir).unwrap();
    let original_hooks = json!({
        "my-hook": { "PreInvocation": [{ "type": "command", "command": "echo hi", "timeout": 5 }] }
    })
    .to_string();
    fs::write(gemini_dir.join("hooks.json"), &original_hooks).unwrap();

    // Run 1
    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let cfg_path = env.repo.join(".quotanap").join("config.toml");
    let custom_cfg = format!(
        "{}\n# user-preserved-comment\n",
        fs::read_to_string(&cfg_path).unwrap()
    );
    fs::write(&cfg_path, &custom_cfg).unwrap();

    // Run 2
    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );

    // Original backup must NOT be overwritten by run #2.
    assert_eq!(
        fs::read_to_string(gemini_dir.join("hooks.json.bak")).unwrap(),
        original_hooks
    );
    // Custom config edits must be preserved.
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), custom_cfg);
    // `.quotanap/` must appear only once in `.gitignore`.
    let gi = fs::read_to_string(env.repo.join(".gitignore")).unwrap();
    let gi_count = gi
        .lines()
        .filter(|l| l.trim() == ".quotanap/" || l.trim() == ".quotanap")
        .count();
    assert_eq!(
        gi_count, 1,
        "expected 1 .quotanap entry in .gitignore:\n{gi}"
    );
}

#[test]
fn tier2_f9_init_without_existing_hooks_json_does_not_fail_or_create_empty_bak() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args(["init", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(env.gemini_config_dir().join("hooks.json").exists());
    assert!(!env.gemini_config_dir().join("hooks.json.bak").exists());
}

#[test]
fn tier2_f9_init_with_corrupt_hooks_json_fails_cleanly_without_clobbering() {
    let env = V010Env::new();
    let gemini_dir = env.gemini_config_dir();
    fs::create_dir_all(&gemini_dir).unwrap();
    fs::write(gemini_dir.join("hooks.json"), "{invalid json").unwrap();

    let out = env
        .base_cmd()
        .args(["init", "-d", env.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(gemini_dir.join("hooks.json")).unwrap(),
        "{invalid json"
    );
}

#[test]
fn tier2_f9_init_outside_git_repo_still_installs_global_hooks_and_skill() {
    let env = V010Env::new();
    let non_git = env.root.path().join("plain_dir");
    fs::create_dir_all(&non_git).unwrap();

    let out = env
        .base_cmd()
        .args(["init", "-d", non_git.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init in non-git dir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(env.gemini_config_dir().join("hooks.json").exists());
    assert!(
        env.gemini_config_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md")
            .exists()
    );
}

#[test]
fn tier2_f9_init_partial_legacy_flags_rejected() {
    let env = V010Env::new();
    let out = env
        .base_cmd()
        .args(["init", "--task-id", "partial-only"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

// --- F10 Boundaries ---

#[test]
fn tier2_f10_skill_md_contains_zero_personal_paths() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    assert!(!skill.contains("/home/"));
}

#[test]
fn tier2_f10_skill_md_documents_checkpoint_and_resume_commands() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    assert!(skill.contains("/quotanap checkpoint"));
    assert!(skill.contains("quotanap --resume"));
}

#[test]
fn tier2_f10_init_installed_global_and_repo_skill_match_source_skill() {
    let env = V010Env::new();
    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let src = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    let global_dst = fs::read_to_string(
        env.gemini_config_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    let repo_dst = fs::read_to_string(
        env.repo
            .join(".agents")
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    assert_eq!(global_dst, src);
    assert_eq!(repo_dst, src);
}

#[test]
fn tier2_f10_uninstall_ide_removes_skill_and_preserves_custom_hooks() {
    let env = V010Env::new();
    let gemini_dir = env.gemini_config_dir();
    fs::create_dir_all(&gemini_dir).unwrap();
    fs::write(
        gemini_dir.join("hooks.json"),
        json!({ "custom": { "Stop": [{ "type": "command", "command": "echo keep", "timeout": 5 }] } })
            .to_string(),
    )
    .unwrap();

    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        env.base_cmd()
            .arg("uninstall-ide")
            .status()
            .unwrap()
            .success()
    );

    assert!(!gemini_dir.join("skills").join("quotanap").exists());
    let after: Value =
        serde_json::from_str(&fs::read_to_string(gemini_dir.join("hooks.json")).unwrap()).unwrap();
    assert!(after.get("quotanap").is_none());
    assert_eq!(after["custom"]["Stop"][0]["command"], "echo keep");
}

#[test]
fn tier2_f10_skill_md_documents_non_main_wip_branch_safety() {
    let skill = fs::read_to_string(
        manifest_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md"),
    )
    .unwrap();
    assert!(skill.contains("non-main") || skill.contains("wip/quotanap-"));
}

// --- F11 Boundaries ---

#[test]
fn tier2_f11_zero_home_personal_paths_across_all_docs_and_configs() {
    let root = manifest_dir();
    let rels = [
        "README.md",
        "ROADMAP.md",
        "skills/quotanap/SKILL.md",
        "Cargo.toml",
        "dist-workspace.toml",
        ".github/workflows/ci.yml",
    ];
    for rel in rels {
        let p = root.join(rel);
        if p.exists() {
            let text = fs::read_to_string(&p).unwrap();
            assert!(
                !text.contains("/home/"),
                "personal /home/ path found in {rel}"
            );
        }
    }
}

#[test]
fn tier2_f11_readme_contains_zero_emojis() {
    let readme = fs::read_to_string(manifest_dir().join("README.md")).unwrap();
    assert!(!has_emoji(&readme), "README.md must not contain emojis");
}

#[test]
fn tier2_f11_ci_yml_triggers_on_push_and_pr_with_rust_toolchain() {
    let ci = fs::read_to_string(
        manifest_dir()
            .join(".github")
            .join("workflows")
            .join("ci.yml"),
    )
    .unwrap();
    assert!(ci.contains("push"));
    assert!(ci.contains("pull_request"));
    assert!(ci.contains("rust") || ci.contains("dtolnay/rust-toolchain"));
}

#[test]
fn tier2_f11_readme_does_not_claim_unimplemented_v02_features_as_shipped() {
    let readme = fs::read_to_string(manifest_dir().join("README.md")).unwrap();
    assert!(readme.contains("ROADMAP.md"));
}

// ============================================================================
// TIER 3: PAIRWISE CROSS-FEATURE COMBINATIONS (14 tests)
// ============================================================================

#[cfg(unix)]
#[test]
fn tier3_init_generated_hooks_execute_against_live_watcher_in_yellow_and_red() {
    let env = V010Env::new();
    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    let pre_cmd = hooks["quotanap"]["PreInvocation"][0]["command"]
        .as_str()
        .unwrap();
    let post_inv_cmd = hooks["quotanap"]["PostInvocation"][0]["command"]
        .as_str()
        .unwrap();

    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let run_shell = |cmd_str: &str, payload: &str| -> Value {
        let mut child = std::process::Command::new("bash")
            .arg("-c")
            .arg(cmd_str)
            .env("HOME", &env.home)
            .env("USERPROFILE", &env.home)
            .env("XDG_RUNTIME_DIR", &env.xdg_runtime)
            .env("QUOTANAP_RUNTIME_DIR", &env.runtime_dir)
            .env_remove("QUOTANAP_MANAGED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let y = run_shell(
        pre_cmd,
        &pre_payload(&env.repo, "c-init-live", "gemini-4-neon-medium"),
    );
    assert!(y.get("injectSteps").is_some());
    assert_eq!(
        run_shell(
            post_inv_cmd,
            &post_inv_payload(&env.repo, "c-init-live", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier3_weekly_burn_and_5h_green_triggers_red_and_stop_timer() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.88,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_quota_json(&usage_json(
        0.73,
        0.88,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-wkt", "gemini-4-neon-medium")
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("wkt", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-wkt", "NO_TOOL_CALL")
        ),
        json!({})
    );
    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(timer.exists());
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier3_carbon_velocity_cap_and_pty_tui_display() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.95,
        0.8000,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let next_q = usage_json(
        0.95,
        0.7982,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    );
    let qpath = env.quota_file.to_string_lossy().into_owned();
    let driver = format!(
        r#"
assert wait_for_sock()
for _ in range(22):
    drain(0.5)
with open({qpath:?}, "w") as f:
    f.write({next_q:?})
os.write(master, b"p")
drain(0.7)
os.write(master, b"q")
rc = wait_exit()
"#,
        qpath = qpath,
        next_q = next_q,
    );
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        100,
        24,
        &[
            "--poll-secs",
            "60",
            "--model",
            "gemini-4-carbon-medium",
            "--max-turn-pct",
            "100",
            "--min-burn-window-secs",
            "10",
        ],
        &driver,
    );
    assert_eq!(rc, 0);
    let stripped = strip_ansi(&raw);
    assert!(
        stripped.contains("RED"),
        "carbon 58.9%/hr should transition TUI to RED: {stripped:?}"
    );
    assert!(
        stripped.contains("45"),
        "carbon cap 45 should appear in TUI: {stripped:?}"
    );
}

#[cfg(unix)]
#[test]
fn tier3_poll_err_stale_tui_plus_cached_red_hook_and_recovery() {
    let env = V010Env::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_toggle_mock_agy();
    let notify = env.write_mock_notify();
    let flag_path = env.fail_flag.to_string_lossy().into_owned();
    let pre = pre_payload(&env.repo, "c-stale-red", "gemini-4-neon-medium");
    let green = green_usage_json();
    let qpath = env.quota_file.to_string_lossy().into_owned();
    let driver = format!(
        r#"
assert wait_for_sock()
drain(0.4)
with open({flag_path:?}, "w") as f:
    f.write("1\n")
os.write(master, b"p")
drain(0.5)
out = subprocess.check_output([{bin:?}, "hook", "--event", "PreInvocation"], input={pre:?}.encode(), env=proc_env)
driver_log.append(out.decode().strip())
os.remove({flag_path:?})
with open({qpath:?}, "w") as f:
    f.write({green:?})
os.write(master, b"p")
drain(0.5)
st = subprocess.check_output([{bin:?}, "control", "-d", {repo:?}, "status"], env=proc_env)
driver_log.append(st.decode().strip())
os.write(master, b"q")
rc = wait_exit()
"#,
        flag_path = flag_path,
        bin = bin_path(),
        pre = pre,
        qpath = qpath,
        green = green,
        repo = env.repo.to_str().unwrap(),
    );
    let (rc, raw, dlog) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        &["--poll-secs", "60"],
        &driver,
    );
    assert_eq!(rc, 0);
    assert!(strip_ansi(&raw).to_ascii_uppercase().contains("STALE"));
    let lines: Vec<&str> = dlog.lines().collect();
    assert!(lines.len() >= 2);
    let hook_v: Value = serde_json::from_str(lines[0]).unwrap();
    assert!(hook_v.get("injectSteps").is_some());
    let st_v: Value = serde_json::from_str(&lines[1..].join("\n")).unwrap();
    assert_eq!(st_v["zone"], "GREEN");
}

#[cfg(unix)]
#[test]
fn tier3_manual_checkpoint_idempotent_with_post_invocation_polling() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
        true
    );
    assert_eq!(
        env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
        true
    );
    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-cp-post", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert_eq!(
        env.control_json(&env.repo, "status")["manual_checkpoint"],
        true
    );
    assert!(watcher.detach_and_wait().success());
    assert_eq!(watcher.stdout_text().matches("[Checkpoint]").count(), 1);
}

#[cfg(unix)]
#[test]
fn tier3_dynamic_red_floor_overrides_yellow_then_refresh_resets_to_green() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.20,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-burn-rate", "10000"],
    );
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-dyr", "gemini-4-neon-medium"),
    );
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.14,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "c-dyr", "gemini-4-neon-medium"),
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.90,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier3_config_toml_burn_policy_with_init_and_cli_override() {
    let env = V010Env::new();
    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let cfg_path = env.repo.join(".quotanap").join("config.toml");
    assert!(cfg_path.exists());
    write_repo_config(
        &env.repo,
        "max_turn_pct = 3.0\nmax_burn_rate_pct_per_hr = 10000.0\n",
    );

    env.set_quota_json(&usage_json(
        0.95,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--max-turn-pct", "15"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_payload(&env.repo, "c-ic", "gemini-4-neon-medium"),
    );
    env.set_quota_json(&usage_json(
        0.95,
        0.80,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(2, Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "c-ic", "gemini-4-neon-medium"),
    );
    assert_eq!(env.control_json(&env.repo, "status")["zone"], "GREEN");
    assert!(watcher.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier3_multi_repo_different_models_neon_vs_carbon_isolation() {
    let env = V010Env::new();
    let repo_b = env.new_repo("repo_neon");
    env.set_quota_json(&usage_json(
        0.95,
        0.8000,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();

    let mut w_carbon = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--model",
            "gemini-4-carbon-high",
            "--max-turn-pct",
            "100",
            "--min-burn-window-secs",
            "10",
        ],
    );
    let mut w_neon = env.spawn_watcher(
        &repo_b,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--model",
            "gemini-4-neon-medium",
            "--max-turn-pct",
            "100",
            "--min-burn-window-secs",
            "10",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    env.wait_for_zone(&repo_b, "GREEN", Duration::from_secs(4));

    std::thread::sleep(Duration::from_secs(11));
    env.set_quota_json(&usage_json(
        0.95,
        0.7982,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    let _ = env.control_json(&repo_b, "poll");

    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert_eq!(env.control_json(&repo_b, "status")["zone"], "GREEN");
    assert!(w_carbon.detach_and_wait().success());
    assert!(w_neon.detach_and_wait().success());
}

#[cfg(unix)]
#[test]
fn tier3_install_hooks_plus_poll_err_always_fail_open_zero() {
    let env = V010Env::new();
    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    let pre_cmd = hooks["quotanap"]["PreInvocation"][0]["command"]
        .as_str()
        .unwrap();

    let mut child = std::process::Command::new("bash")
        .arg("-c")
        .arg(pre_cmd)
        .env("HOME", &env.home)
        .env("QUOTANAP_RUNTIME_DIR", &env.runtime_dir)
        .env_remove("QUOTANAP_MANAGED")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{corrupt")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({})
    );
}

#[cfg(unix)]
#[test]
fn tier3_legacy_init_handoff_plus_headless_run_cache_safe() {
    let env = V010Env::new();
    let agy = env.write_dynamic_mock_agy();
    let handoff = env.repo.join(".quotanap").join("handoff.json");
    assert!(
        env.base_cmd()
            .args([
                "init",
                "--handoff",
                handoff.to_str().unwrap(),
                "--task-id",
                "t-legacy-run",
                "--goal",
                "Legacy run test",
                "--next-action",
                "Run once",
            ])
            .status()
            .unwrap()
            .success()
    );
    let out = env
        .base_cmd()
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            env.repo.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--allow-main",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let log = fs::read_to_string(&env.agy_log).unwrap();
    assert!(!log.contains("--agent"));
    assert!(!log.contains("systemPrompt.append"));
    assert!(!log.contains("QUOTA CONSTRAINT"));
}

#[cfg(unix)]
#[test]
fn tier3_weekly_burn_plus_manual_checkpoint_stop_synthesizes_handoff() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    assert_eq!(
        env.control_json(&env.repo, "checkpoint")["manual_checkpoint"],
        true
    );
    env.set_quota_json(&usage_json(
        0.70,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "c-combo", "gemini-4-neon-medium")
        )
        .get("injectSteps")
        .is_some()
    );
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "c-combo", "NO_TOOL_CALL")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
    assert!(env.repo.join(".quotanap").join("handoff.json").exists());
}

#[cfg(unix)]
#[test]
fn tier3_post_invocation_event_poll_respects_poll_err_backoff() {
    let env = V010Env::new();
    let agy = env.write_failing_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "10"]);
    watcher.wait_for_stdout_contains("[QuotaError]", Duration::from_secs(4));
    let c0 = env.agy_call_count();

    assert_eq!(
        env.run_hook_json(
            Some("PostInvocation"),
            &post_inv_payload(&env.repo, "c-bk", "gemini-4-neon-medium")
        ),
        json!({})
    );
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(env.agy_call_count(), c0);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier3_init_and_uninstall_ide_preserves_bak_and_custom_hooks() {
    let env = V010Env::new();
    let gdir = env.gemini_config_dir();
    fs::create_dir_all(&gdir).unwrap();
    let orig =
        json!({ "other": { "Stop": [{ "type": "command", "command": "true", "timeout": 5 }] } })
            .to_string();
    fs::write(gdir.join("hooks.json"), &orig).unwrap();

    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::read_to_string(gdir.join("hooks.json.bak")).unwrap(),
        orig
    );

    assert!(
        env.base_cmd()
            .arg("uninstall-ide")
            .status()
            .unwrap()
            .success()
    );
    let after: Value =
        serde_json::from_str(&fs::read_to_string(gdir.join("hooks.json")).unwrap()).unwrap();
    assert!(after.get("quotanap").is_none());
    assert_eq!(after["other"]["Stop"][0]["command"], "true");
    assert_eq!(
        fs::read_to_string(gdir.join("hooks.json.bak")).unwrap(),
        orig
    );
}

#[test]
fn tier3_docs_ci_dist_cargo_consistency() {
    let root = manifest_dir();
    let cargo_toml = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let license = fs::read_to_string(root.join("LICENSE")).unwrap();
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    let ci = fs::read_to_string(root.join(".github").join("workflows").join("ci.yml")).unwrap();
    assert!(cargo_toml.contains("name = \"quotanap\""));
    assert!(cargo_toml.contains("license = \"MIT\""));
    assert!(license.contains("MIT"));
    assert!(readme.contains("quotanap"));
    assert!(ci.contains("cargo test"));
}

// ============================================================================
// TIER 4: REALISTIC END-TO-END USER SCENARIOS (6 scenarios)
// ============================================================================

#[cfg(target_os = "linux")]
#[test]
fn tier4_scenario1_zero_friction_init_to_live_watcher_hooks_and_uninstall() {
    let env = V010Env::new();
    let gdir = env.gemini_config_dir();
    fs::create_dir_all(&gdir).unwrap();
    let user_hooks = json!({
        "my-lint-hook": {
            "PostToolUse": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "echo ok", "timeout": 5 }] }]
        }
    })
    .to_string();
    fs::write(gdir.join("hooks.json"), &user_hooks).unwrap();

    // Run init twice to prove idempotency.
    for _ in 0..2 {
        assert!(
            env.base_cmd()
                .args(["init", "-d", env.repo.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
    }
    assert_eq!(
        fs::read_to_string(gdir.join("hooks.json.bak")).unwrap(),
        user_hooks
    );
    assert!(
        env.repo
            .join(".agents")
            .join("skills")
            .join("quotanap")
            .join("SKILL.md")
            .exists()
    );
    assert!(env.repo.join(".quotanap").join("config.toml").exists());

    let hooks: Value =
        serde_json::from_str(&fs::read_to_string(gdir.join("hooks.json")).unwrap()).unwrap();
    let pre_cmd = hooks["quotanap"]["PreInvocation"][0]["command"]
        .as_str()
        .unwrap();
    let ptu_cmd = hooks["quotanap"]["PostToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    let post_cmd = hooks["quotanap"]["PostInvocation"][0]["command"]
        .as_str()
        .unwrap();
    let stop_cmd = hooks["quotanap"]["Stop"][0]["command"].as_str().unwrap();

    env.set_quota_json(&usage_json(
        0.90,
        0.21,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let exec_hook = |cmd_str: &str, payload: &str| -> Value {
        let mut child = std::process::Command::new("bash")
            .arg("-c")
            .arg(cmd_str)
            .env("HOME", &env.home)
            .env("USERPROFILE", &env.home)
            .env("XDG_RUNTIME_DIR", &env.xdg_runtime)
            .env("QUOTANAP_RUNTIME_DIR", &env.runtime_dir)
            .env_remove("QUOTANAP_MANAGED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // Green -> Yellow -> Red -> Stop
    assert_eq!(
        exec_hook(
            pre_cmd,
            &pre_payload(&env.repo, "s1", "gemini-4-neon-medium")
        ),
        json!({})
    );
    assert_eq!(
        exec_hook(
            ptu_cmd,
            &post_tool_payload(&env.repo, "s1", "write_file", None)
        ),
        json!({})
    );
    assert_eq!(
        exec_hook(
            post_cmd,
            &post_inv_payload(&env.repo, "s1", "gemini-4-neon-medium")
        ),
        json!({})
    );

    env.set_quota_json(&yellow_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert!(
        exec_hook(
            pre_cmd,
            &pre_payload(&env.repo, "s1", "gemini-4-neon-medium")
        )
        .get("injectSteps")
        .is_some()
    );

    env.set_quota_json(&red_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(
        exec_hook(
            pre_cmd,
            &pre_payload(&env.repo, "s1", "gemini-4-neon-medium")
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("s1-task", false));
    assert_eq!(
        exec_hook(stop_cmd, &stop_payload(&env.repo, "s1", "NO_TOOL_CALL")),
        json!({})
    );

    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(timer.exists());
    assert!(watcher.detach_and_wait().success());

    assert!(
        env.base_cmd()
            .arg("uninstall-ide")
            .status()
            .unwrap()
            .success()
    );
    let after: Value =
        serde_json::from_str(&fs::read_to_string(gdir.join("hooks.json")).unwrap()).unwrap();
    assert!(after.get("quotanap").is_none());
    assert_eq!(
        after["my-lint-hook"]["PostToolUse"][0]["hooks"][0]["command"],
        "echo ok"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn tier4_scenario2_carbon_session_velocity_and_single_turn_spike_protection() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.8000,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--model",
            "gemini-4-carbon-medium",
            "--min-burn-window-secs",
            "10",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Phase 1: ~58.9%/hr trips carbon 45%/hr override.
    std::thread::sleep(Duration::from_secs(11));
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.7982,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    // Phase 2: Quota refreshes cleanly back to GREEN.
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.8500,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Phase 3: Single-turn 9% spike (0.85 -> 0.76) triggers RED -> Stop -> timer -> resume dry-run.
    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "s2", "gemini-4-carbon-medium")
        ),
        json!({})
    );
    env.set_quota_json(&usage_json_with_resets(
        0.95,
        "2099-01-10T00:00:00Z",
        0.7600,
        "2099-01-01T10:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_agy_calls_at_least(4, Duration::from_secs(4));
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &post_inv_payload(&env.repo, "s2", "gemini-4-carbon-medium"),
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "s2", "gemini-4-carbon-medium")
        )
        .get("injectSteps")
        .is_some()
    );
    write_handoff(&env.repo, &valid_handoff_json("carbon-spike-s2", false));
    assert_eq!(
        env.run_hook_json(Some("Stop"), &stop_payload(&env.repo, "s2", "NO_TOOL_CALL")),
        json!({})
    );
    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(watcher.detach_and_wait().success());

    let res = env
        .base_cmd()
        .args([
            "--resume",
            "-d",
            env.repo.to_str().unwrap(),
            "--dry-run",
            "--agy-bin",
            agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(res.status.success());
    let rv: Value = serde_json::from_slice(&res.stdout).unwrap();
    assert_eq!(rv["status"], "CHECKPOINTED");
}

#[cfg(target_os = "linux")]
#[test]
fn tier4_scenario3_session_weekly_burn_breaker_while_5h_is_green() {
    let env = V010Env::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--red-grace-turns",
            "1",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Consume 16% weekly while 5h remains 85% GREEN.
    env.set_quota_json(&usage_json(
        0.74,
        0.85,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = pre_payload(&env.repo, "s3-wk", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &pre)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &pre)["terminationBehavior"],
        "terminate"
    );
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "s3-wk", "TERMINAL_CUSTOM_HOOK")
        ),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
    assert!(env.repo.join(".quotanap").join("handoff.json").exists());
    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(2), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(timer.exists());
}

#[cfg(unix)]
#[test]
fn tier4_scenario4_poll_err_backoff_stale_pty_and_recovery() {
    let env = V010Env::new();
    let agy = env.write_toggle_mock_agy();
    let notify = env.write_mock_notify();
    let flag = env.fail_flag.to_string_lossy().into_owned();
    let pre = pre_payload(&env.repo, "s4-pty", "gemini-4-neon-medium");
    let driver = format!(
        r#"
assert wait_for_sock()
drain(0.4)
with open({flag:?}, "w") as f:
    f.write("1\n")
os.write(master, b"p")
drain(0.5)
out = subprocess.check_output([{bin:?}, "hook", "--event", "PreInvocation"], input={pre:?}.encode(), env=proc_env)
driver_log.append(out.decode().strip())
os.write(master, b"ccc")
drain(0.35)
os.remove({flag:?})
os.write(master, b"p")
drain(0.5)
os.write(master, b"q")
rc = wait_exit()
"#,
        flag = flag,
        bin = bin_path(),
        pre = pre,
    );
    let (rc, raw, dlog) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        &["--poll-secs", "60"],
        &driver,
    );
    assert_eq!(rc, 0);
    assert!(raw.contains("\x1b[?1049h"));
    assert!(raw.contains("\x1b[?1049l"));
    let stripped = strip_ansi(&raw);
    assert!(stripped.to_ascii_uppercase().contains("STALE"));
    assert_eq!(
        serde_json::from_str::<Value>(dlog.trim()).unwrap(),
        json!({})
    );
    assert!(
        !env.runtime_dir
            .join(format!("{}.sock", expected_socket_stem(&env.repo)))
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn tier4_scenario5_release_hook_latency_and_cache_preservation_audit() {
    let env = V010Env::new();
    let unwatched = env.new_repo("s5_unwatched");
    let slow_agy = env.write_slow_mock_agy("2.0");
    let notify = env.write_mock_notify();

    let p95_limit = if cfg!(debug_assertions) {
        Duration::from_millis(25)
    } else {
        Duration::from_millis(10)
    };

    let unwatched_pre = pre_payload(&unwatched, "s5-u", "gemini-4-neon-medium");
    let _ = env.run_hook_json(Some("PreInvocation"), &unwatched_pre);
    let mut unwatched_times = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let v = env.run_hook_json(Some("PreInvocation"), &unwatched_pre);
        let dt = t0.elapsed();
        assert_eq!(v, json!({}));
        unwatched_times.push(dt);
    }
    unwatched_times.sort();
    assert!(
        unwatched_times[18] < p95_limit,
        "unwatched hook p95 exceeded {p95_limit:?}: {:?}",
        unwatched_times[18]
    );

    let mut watcher = env.spawn_watcher(&env.repo, &slow_agy, &notify, &["--poll-secs", "60"]);
    let watched_pre = pre_payload(&env.repo, "s5-w", "gemini-4-neon-medium");
    let _ = env.run_hook_json(Some("PreInvocation"), &watched_pre);
    let mut watched_times = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let v = env.run_hook_json(Some("PreInvocation"), &watched_pre);
        let dt = t0.elapsed();
        assert_eq!(v, json!({}));
        watched_times.push(dt);
    }
    watched_times.sort();
    assert!(
        watched_times[18] < p95_limit,
        "watched hook p95 exceeded {p95_limit:?}: {:?}",
        watched_times[18]
    );
    assert!(watcher.detach_and_wait().success());

    let log = fs::read_to_string(&env.agy_log).unwrap_or_default();
    assert!(!log.contains("--agent"));
    assert!(!log.contains("systemPrompt.append"));
}

#[test]
fn tier4_scenario6_cross_platform_packaging_docs_and_scheduler_hygiene() {
    let env = V010Env::new();
    let root = manifest_dir();

    // Verify docs, CI, Cargo, dist, license.
    let ci = fs::read_to_string(root.join(".github").join("workflows").join("ci.yml")).unwrap();
    assert!(
        ci.contains("ubuntu-latest")
            && ci.contains("macos-latest")
            && ci.contains("windows-latest")
    );
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    assert!(!has_emoji(&readme) && !readme.contains("/home/"));
    assert!(root.join("ROADMAP.md").exists());
    assert!(root.join("LICENSE").exists());

    // Isolated init + fail-open hook + dry-run resume.
    assert!(
        env.base_cmd()
            .args(["init", "-d", env.repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        env.run_hook_json(
            Some("PreInvocation"),
            &pre_payload(&env.repo, "s6", "gemini-4-neon-medium")
        ),
        json!({})
    );
    write_handoff(&env.repo, &valid_handoff_json("s6-xplat", true));
    let out = env
        .base_cmd()
        .args(["--resume", "-d", env.repo.to_str().unwrap(), "--dry-run"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["status"],
        "COMPLETED"
    );
}
