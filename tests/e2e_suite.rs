#![cfg(unix)]

mod e2e_support;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use e2e_support::{
    TestEnv, bin_path, expected_socket_path, green_usage_json, red_usage_json, run_pty_session,
    run_pty_session_with_args, strip_ansi, usage_json, write_exec_script, yellow_usage_json,
};
use serde_json::{Value, json};

fn pre_invocation_payload(repo: &std::path::Path, conv_id: &str, model: &str) -> String {
    json!({
        "conversationId": conv_id,
        "cwd": repo.to_string_lossy(),
        "modelName": model,
        "invocationNum": 1,
        "hookEventName": "PreInvocation"
    })
    .to_string()
}

fn post_tool_payload(
    repo: &std::path::Path,
    conv_id: &str,
    tool_name: &str,
    error: Option<&str>,
) -> String {
    let mut obj = json!({
        "conversationId": conv_id,
        "cwd": repo.to_string_lossy(),
        "stepIdx": 3,
        "toolCall": { "name": tool_name, "args": { "path": "src/lib.rs" } },
        "hookEventName": "PostToolUse"
    });
    if let Some(err) = error {
        obj["error"] = json!({ "message": err });
    }
    obj.to_string()
}

fn stop_payload(repo: &std::path::Path, conv_id: &str, reason: &str) -> String {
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

fn valid_handoff_json(task_id: &str, completed: bool) -> String {
    json!({
        "version": 1,
        "task_id": task_id,
        "goal": "Implement E2E verified feature",
        "current_phase": "phase-2",
        "completed_steps": ["step-1"],
        "working_set": ["src/lib.rs"],
        "next_action": if completed { "" } else { "Continue phase-2" },
        "blockers": [],
        "conversation_id": "conv-handoff",
        "last_commit_sha": null,
        "completed": completed,
        "updated_at": "2026-12-05T14:00:00Z"
    })
    .to_string()
}

fn write_handoff(repo: &std::path::Path, body: &str) {
    let dir = repo.join(".quotanap");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("handoff.json"), body).unwrap();
}

// ============================================================================
// TIER 1: FEATURE COVERAGE (F1 - F12, 5 cases each = 60 tests)
// ============================================================================

// --- F1: Sync `quotanap hook` entrypoint & fail-open ---

#[test]
fn tier1_f1_managed_env_returns_empty_json_exit_zero() {
    let env = TestEnv::new();
    let payload = pre_invocation_payload(&env.repo, "c1", "gemini-4-neon-medium");
    let mut cmd = env.base_cmd();
    cmd.args(["hook", "--event", "PreInvocation"])
        .env("QUOTANAP_MANAGED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(payload.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v, json!({}));
}

#[test]
fn tier1_f1_unwatched_repo_returns_empty_json_exit_zero() {
    let env = TestEnv::new();
    let payload = pre_invocation_payload(&env.repo, "c1", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(v, json!({}));
}

#[test]
fn tier1_f1_watched_green_returns_empty_json_exit_zero() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-green", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(v, json!({}));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f1_hook_never_spawns_agy_synchronously() {
    let env = TestEnv::new();
    let fail_agy = env.write_failing_mock_agy();
    let payload = pre_invocation_payload(&env.repo, "c-no-agy", "gemini-4-neon-medium");

    let mut cmd = env.base_cmd();
    cmd.args([
        "hook",
        "--event",
        "PreInvocation",
        "--agy-bin",
        fail_agy.to_str().unwrap(),
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(payload.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v, json!({}));
    assert_eq!(env.agy_call_count(), 0, "hook must never spawn agy");
}

#[test]
fn tier1_f1_hook_reads_payload_without_stderr_noise() {
    let env = TestEnv::new();
    let payload = pre_invocation_payload(&env.repo, "c-clean", "gemini-4-neon-medium");
    let out = env.run_hook(Some("PreInvocation"), &payload);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).trim().is_empty(),
        "unexpected hook stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v, json!({}));
}

// --- F2: Per-repo discovery & Unix socket IPC ---

#[test]
fn tier1_f2_runtime_dir_cli_flag_precedence() {
    let env = TestEnv::new();
    let custom_dir = env.root.path().join("cli_runtime_dir");
    fs::create_dir_all(&custom_dir).unwrap();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();

    // Start watcher using custom_dir directly via --runtime-dir
    let err_log = env.root.path().join("cli_rt_err.log");
    let out_log = env.root.path().join("cli_rt_out.log");
    let mut child = env
        .base_cmd()
        .args([
            "-d",
            env.repo.to_str().unwrap(),
            "--plain",
            "--runtime-dir",
            custom_dir.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--notify-bin",
            notify.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--max-turn-pct",
            "100",
            "--spike-runway-multiplier",
            "0.01",
            "--max-burn-rate",
            "1000000",
        ])
        .stdout(Stdio::from(fs::File::create(&out_log).unwrap()))
        .stderr(Stdio::from(fs::File::create(&err_log).unwrap()))
        .spawn()
        .unwrap();

    let sock = expected_socket_path(&custom_dir, &env.repo);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(sock.exists(), "watcher must bind in --runtime-dir");

    // Hook with --runtime-dir overriding QUOTANAP_RUNTIME_DIR reaches the watcher
    env.set_quota_json(&yellow_usage_json());
    let poll_out = env
        .base_cmd()
        .args([
            "control",
            "-d",
            env.repo.to_str().unwrap(),
            "--runtime-dir",
            custom_dir.to_str().unwrap(),
            "poll",
        ])
        .output()
        .unwrap();
    assert!(poll_out.status.success());

    // Wait for yellow via control status
    let dl = Instant::now() + Duration::from_secs(4);
    loop {
        let st = env
            .base_cmd()
            .args([
                "control",
                "-d",
                env.repo.to_str().unwrap(),
                "--runtime-dir",
                custom_dir.to_str().unwrap(),
                "status",
            ])
            .output()
            .unwrap();
        if st.status.success() {
            let v: Value = serde_json::from_slice(&st.stdout).unwrap();
            if v["zone"] == "YELLOW" {
                break;
            }
        }
        assert!(Instant::now() < dl, "timed out waiting for YELLOW");
        thread::sleep(Duration::from_millis(20));
    }

    let payload = pre_invocation_payload(&env.repo, "c-cli-rt", "gemini-4-neon-medium");
    let mut hook_cmd = env.base_cmd();
    hook_cmd
        .args([
            "hook",
            "--event",
            "PreInvocation",
            "--runtime-dir",
            custom_dir.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut hchild = hook_cmd.spawn().unwrap();
    if let Err(e) = hchild.stdin.as_mut().unwrap().write_all(payload.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let hout = hchild.wait_with_output().unwrap();
    let hv: Value = serde_json::from_slice(&hout.stdout).unwrap();
    assert!(hv.get("injectSteps").is_some());

    let _ = env
        .base_cmd()
        .args([
            "control",
            "-d",
            env.repo.to_str().unwrap(),
            "--runtime-dir",
            custom_dir.to_str().unwrap(),
            "detach",
        ])
        .output();
    let _ = child.wait();
}

#[test]
fn tier1_f2_runtime_dir_env_var_precedence() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    // Hook WITHOUT --runtime-dir picks up QUOTANAP_RUNTIME_DIR over XDG_RUNTIME_DIR
    let payload = pre_invocation_payload(&env.repo, "c-env-rt", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(v.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f2_xdg_runtime_dir_quotanap_subdir_fallback() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();

    // Run watcher without QUOTANAP_RUNTIME_DIR and without --runtime-dir -> uses $XDG_RUNTIME_DIR/quotanap
    let out_log = env.root.path().join("xdg_out.log");
    let err_log = env.root.path().join("xdg_err.log");
    let mut child = Command::new(bin_path())
        .env("HOME", &env.home)
        .env("XDG_CONFIG_HOME", &env.xdg_config)
        .env("XDG_CACHE_HOME", &env.xdg_cache)
        .env("XDG_RUNTIME_DIR", &env.xdg_runtime)
        .env_remove("QUOTANAP_RUNTIME_DIR")
        .env_remove("QUOTANAP_MANAGED")
        .args([
            "-d",
            env.repo.to_str().unwrap(),
            "--plain",
            "--agy-bin",
            agy.to_str().unwrap(),
            "--notify-bin",
            notify.to_str().unwrap(),
            "--poll-secs",
            "60",
        ])
        .stdout(Stdio::from(fs::File::create(&out_log).unwrap()))
        .stderr(Stdio::from(fs::File::create(&err_log).unwrap()))
        .spawn()
        .unwrap();

    let expected_sock = expected_socket_path(&env.xdg_runtime.join("quotanap"), &env.repo);
    let dl = Instant::now() + Duration::from_secs(5);
    while !expected_sock.exists() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        expected_sock.exists(),
        "expected socket at {}",
        expected_sock.display()
    );

    let _ = Command::new(bin_path())
        .env("XDG_RUNTIME_DIR", &env.xdg_runtime)
        .env_remove("QUOTANAP_RUNTIME_DIR")
        .args(["control", "-d", env.repo.to_str().unwrap(), "detach"])
        .output();
    let _ = child.wait();
}

#[test]
fn tier1_f2_subdirectory_discovers_watched_git_root() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let nested = env.repo.join("crates").join("core").join("src");
    fs::create_dir_all(&nested).unwrap();
    let payload = pre_invocation_payload(&nested, "c-subdir", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(v.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f2_socket_and_metadata_file_schema() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);

    assert!(watcher.sock_path.exists());
    assert!(watcher.meta_path.exists());
    let meta: Value =
        serde_json::from_str(&fs::read_to_string(&watcher.meta_path).unwrap()).unwrap();
    assert_eq!(meta["pid"].as_u64(), Some(u64::from(watcher.pid())));
    let canonical = fs::canonicalize(&env.repo).unwrap();
    assert_eq!(meta["repo_root"].as_str(), canonical.to_str());
    assert!(
        meta["started_at"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    );

    assert!(watcher.detach_and_wait().success());
}

// --- F3: Multi-event hook payload handling ---

#[test]
fn tier1_f3_event_flag_pre_invocation() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "conv-pre-1", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(v, json!({}));
    watcher.wait_for_stdout_contains("conv-pre-1", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f3_event_flag_post_tool_use() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = post_tool_payload(&env.repo, "conv-tool-1", "read_file", None);
    let v = env.run_hook_json(Some("PostToolUse"), &payload);
    assert_eq!(v, json!({}));
    watcher.wait_for_stdout_contains("read_file", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f3_event_flag_post_invocation() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = json!({
        "conversationId": "conv-post-inv",
        "cwd": env.repo.to_string_lossy(),
        "modelName": "gemini-4-neon-medium",
        "invocationNum": 2,
        "hookEventName": "PostInvocation"
    })
    .to_string();
    let v = env.run_hook_json(Some("PostInvocation"), &payload);
    assert!(v.is_object());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f3_event_flag_stop() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = stop_payload(&env.repo, "conv-stop-1", "NO_TOOL_CALL");
    let v = env.run_hook_json(Some("Stop"), &payload);
    assert_eq!(v, json!({}));
    watcher.wait_for_stdout_contains("Stop", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f3_hook_event_name_fallback_when_flag_omitted() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = post_tool_payload(&env.repo, "conv-fallback-ev", "grep_search", None);
    let v = env.run_hook_json(None, &payload);
    assert_eq!(v, json!({}));
    watcher.wait_for_stdout_contains("grep_search", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

// --- F4: Non-destructive 3+ event install-ide / uninstall-ide ---

#[test]
fn tier1_f4_install_ide_registers_pre_invocation_flat() {
    let env = TestEnv::new();
    let out = env.base_cmd().arg("install-ide").output().unwrap();
    assert!(out.status.success());

    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    let pre = hooks["quotanap"]["PreInvocation"].as_array().unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["type"], "command");
    assert_eq!(pre[0]["timeout"], 15);
    let cmd = pre[0]["command"].as_str().unwrap();
    assert!(cmd.contains("hook"));
    assert!(cmd.contains("--event PreInvocation"));
}

#[test]
fn tier1_f4_install_ide_registers_post_tool_use_grouped() {
    let env = TestEnv::new();
    let out = env.base_cmd().arg("install-ide").output().unwrap();
    assert!(out.status.success());

    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    let ptu = hooks["quotanap"]["PostToolUse"].as_array().unwrap();
    assert_eq!(ptu.len(), 1);
    assert_eq!(ptu[0]["matcher"], "*");
    let inner = ptu[0]["hooks"].as_array().unwrap();
    assert_eq!(inner.len(), 1);
    assert_eq!(inner[0]["type"], "command");
    assert_eq!(inner[0]["timeout"], 15);
    assert!(
        inner[0]["command"]
            .as_str()
            .unwrap()
            .contains("--event PostToolUse")
    );
}

#[test]
fn tier1_f4_install_ide_registers_post_invocation_and_stop_flat() {
    let env = TestEnv::new();
    let out = env.base_cmd().arg("install-ide").output().unwrap();
    assert!(out.status.success());

    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    let post_inv = hooks["quotanap"]["PostInvocation"].as_array().unwrap();
    assert_eq!(post_inv.len(), 1);
    assert!(
        post_inv[0]["command"]
            .as_str()
            .unwrap()
            .contains("--event PostInvocation")
    );
    let stop = hooks["quotanap"]["Stop"].as_array().unwrap();
    assert_eq!(stop.len(), 1);
    assert_eq!(stop[0]["type"], "command");
    assert_eq!(stop[0]["timeout"], 15);
    assert!(
        stop[0]["command"]
            .as_str()
            .unwrap()
            .contains("--event Stop")
    );
}

#[test]
fn tier1_f4_install_ide_installs_skill() {
    let env = TestEnv::new();
    let out = env.base_cmd().arg("install-ide").output().unwrap();
    assert!(out.status.success());
    let skill_md = env
        .gemini_config_dir()
        .join("skills")
        .join("quotanap")
        .join("SKILL.md");
    assert!(skill_md.exists(), "expected {}", skill_md.display());
}

#[test]
fn tier1_f4_uninstall_ide_removes_quotanap_and_skill() {
    let env = TestEnv::new();
    assert!(
        env.base_cmd()
            .arg("install-ide")
            .status()
            .unwrap()
            .success()
    );
    let out = env.base_cmd().arg("uninstall-ide").output().unwrap();
    assert!(out.status.success());

    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    assert!(hooks.get("quotanap").is_none());
    assert!(
        !env.gemini_config_dir()
            .join("skills")
            .join("quotanap")
            .exists()
    );
}

// --- F5: Async repo watcher daemon & lifecycle ---

#[test]
fn tier1_f5_default_attach_d_binds_watcher_socket() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    assert!(watcher.sock_path.exists());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f5_watch_subcommand_binds_watcher_socket() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher =
        env.spawn_watcher_watch_subcmd(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    let st = env.control_json(&env.repo, "status");
    assert_eq!(st["ok"], true);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f5_control_status_reports_repo_and_zone() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let st = env.control_json(&env.repo, "status");
    assert_eq!(st["ok"], true);
    assert_eq!(st["action"], "status");
    assert_eq!(st["zone"], "GREEN");
    assert_eq!(st["manual_checkpoint"], false);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f5_control_detach_exits_zero_and_removes_socket() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    let sock = watcher.sock_path.clone();
    let meta = watcher.meta_path.clone();
    assert!(sock.exists());

    let status = watcher.detach_and_wait();
    assert!(status.success());
    assert!(!sock.exists());
    assert!(!meta.exists());
}

#[test]
fn tier1_f5_sigterm_cleanly_removes_socket_via_raii() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    let sock = watcher.sock_path.clone();
    let meta = watcher.meta_path.clone();

    let status = watcher.send_sigterm_and_wait();
    assert!(status.success());
    assert!(!sock.exists());
    assert!(!meta.exists());
}

// --- F6: Background quota polling, burn-rate & ETA ---

#[test]
fn tier1_f6_background_poll_populates_quota_in_watcher() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert!(env.agy_call_count() >= 1);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f6_control_poll_triggers_immediate_refresh() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    let before = env.agy_call_count();

    env.set_quota_json(&red_usage_json());
    let resp = env.control_json(&env.repo, "poll");
    assert_eq!(resp["ok"], true);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(env.agy_call_count() > before);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f6_model_group_routing_gemini_vs_third_party() {
    let env = TestEnv::new();
    // Gemini is RED (0.04), Claude/GPT is GREEN (0.90)
    env.set_quota_json(&usage_json(
        0.80,
        0.04,
        "2099-01-01T05:00:00Z",
        0.90,
        "2099-01-01T05:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--model", "claude-sonnet-5.5"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    let payload = pre_invocation_payload(&env.repo, "c-3p", "claude-sonnet-5.5");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f6_watcher_tracks_5h_and_weekly_constraining_bucket() {
    let env = TestEnv::new();
    // Weekly is RED (0.05) even though 5h is high (0.90) -> must classify RED
    env.set_quota_json(&usage_json(
        0.05,
        0.90,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f6_plain_stream_logs_poll_and_events() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-plain-poll", "gemini-4-neon-medium");
    let _ = env.run_hook_json(Some("PreInvocation"), &payload);
    watcher.wait_for_stdout_contains("GREEN", Duration::from_secs(3));
    watcher.wait_for_stdout_contains("c-plain-poll", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

// --- F7: 3-stage graceful shutdown & manual checkpoint ---

#[test]
fn tier1_f7_yellow_injects_once_per_conversation() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "conv-y1", "gemini-4-neon-medium");
    let first = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(first["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(first.get("terminationBehavior").is_none());

    let second = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(second, json!({}));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f7_red_hit_zero_injects_checkpoint_instructions() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "conv-r0", "gemini-4-neon-medium");
    let hit0 = env.run_hook_json(Some("PreInvocation"), &payload);
    let msg = hit0["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("hit 0 must inject systemMessage");
    assert!(msg.contains("handoff.json"));
    assert!(hit0.get("terminationBehavior").is_none());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f7_red_honors_default_grace_turns_before_terminate() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "conv-grace2", "gemini-4-neon-medium");
    let hit0 = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(hit0.get("injectSteps").is_some());
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    let hit3 = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(hit3["terminationBehavior"], "terminate");
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f7_red_hard_stop_emits_error_message_and_terminate() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--red-grace-turns", "1"],
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "conv-term", "gemini-4-neon-medium");
    let _ = env.run_hook_json(Some("PreInvocation"), &payload); // hit 0
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    ); // hit 1
    let hard = env.run_hook_json(Some("PreInvocation"), &payload); // hit 2
    assert_eq!(hard["terminationBehavior"], "terminate");
    assert!(
        hard["injectSteps"][0]["errorMessage"]["userMessage"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected errorMessage.userMessage in hard stop response: {hard}"
    );
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f7_control_checkpoint_triggers_red_shutdown_in_green() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let cp = env.control_json(&env.repo, "checkpoint");
    assert_eq!(cp["ok"], true);
    assert_eq!(cp["manual_checkpoint"], true);

    let payload = pre_invocation_payload(&env.repo, "conv-manual", "gemini-4-neon-medium");
    let hit0 = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(hit0["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(watcher.detach_and_wait().success());
}

// --- F8: Post-Stop handoff verification, notify-send & auto-resume ---

#[cfg(target_os = "linux")]
#[test]
fn tier1_f8_stop_in_red_preserves_valid_handoff() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, &valid_handoff_json("keep-task-1", false));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "conv-s1", "gemini-4-neon-medium"),
    );
    let stop = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "conv-s1", "NO_TOOL_CALL"),
    );
    assert_eq!(stop, json!({}));

    let timer_path =
        env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
            p.extension().is_some_and(|e| e == "timer")
        });
    assert!(
        timer_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("keep-task-1")
    );
    let handoff_after: Value =
        serde_json::from_str(&fs::read_to_string(env.repo.join(".quotanap/handoff.json")).unwrap())
            .unwrap();
    assert_eq!(handoff_after["task_id"], "keep-task-1");
    assert_eq!(handoff_after["goal"], "Implement E2E verified feature");
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f8_stop_in_red_fires_notify_send() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let wake_dir = env.root.path().join("wake");
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--wake-dir",
            wake_dir.to_str().unwrap(),
        ],
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, &valid_handoff_json("notify-task", false));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "conv-n1", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "conv-n1", "NO_TOOL_CALL"),
    );

    let nlog = env.wait_for_file_nonempty(&env.notify_log, Duration::from_secs(4));
    assert!(!nlog.trim().is_empty(), "expected notify-send invocation");
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier1_f8_stop_in_red_schedules_persistent_systemd_timer() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, &valid_handoff_json("timer-task", false));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "conv-t1", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "conv-t1", "NO_TOOL_CALL"),
    );

    let timer_path =
        env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
            p.extension().is_some_and(|e| e == "timer")
        });
    let timer = fs::read_to_string(&timer_path).unwrap();
    assert!(timer.contains("Persistent=true"));
    assert!(timer.contains("OnCalendar="));
    assert!(timer.contains("UTC"));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier1_f8_stop_service_contains_execstartpre_notify_and_resume_cmd() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, &valid_handoff_json("svc-task", false));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "conv-svc", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "conv-svc", "NO_TOOL_CALL"),
    );

    let svc_path =
        env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
            p.extension().is_some_and(|e| e == "service")
        });
    let svc = fs::read_to_string(&svc_path).unwrap();
    assert!(svc.contains("ExecStartPre=-"));
    assert!(svc.contains("notify"));
    assert!(svc.contains("ExecStart="));
    assert!(svc.contains("run"));
    assert!(svc.contains("--handoff"));
    assert!(svc.contains("--repo"));
    assert!(svc.contains("--loop"));
    assert!(svc.contains("--schedule-systemd"));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier1_f8_stop_invokes_systemctl_daemon_reload_and_enable() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, &valid_handoff_json("sys-task", false));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "conv-sys", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "conv-sys", "NO_TOOL_CALL"),
    );

    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    let slog = env.wait_for_file_contains(
        &env.systemctl_log,
        "--user enable --now quotanap-resume-sys-task.timer",
        Duration::from_secs(4),
    );
    assert!(slog.contains("--user daemon-reload"));
    assert!(slog.contains("--user enable --now quotanap-resume-sys-task.timer"));
    assert!(watcher.detach_and_wait().success());
}

// --- F9: Interactive ratatui TUI & 60x18 layout ---

#[test]
fn tier1_f9_pty_launches_tui_and_enters_alt_screen() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready(), "TUI never became ready"
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(
        raw.contains("\x1b[?1049h"),
        "expected alternate screen entry"
    );
}

#[test]
fn tier1_f9_pty_displays_repo_zone_and_buckets() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
wait_for_zone("GREEN")
assert wait_for_pty_text(b"GREEN")
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    let text = strip_ansi(&raw);
    assert!(text.contains("repo_a"));
    assert!(text.contains("GREEN"));
    assert!(text.contains("5h") || text.contains("5H"));
}

#[test]
fn tier1_f9_pty_displays_hotkey_legend() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
assert wait_for_pty_text(b"Checkpoint")
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    let text = strip_ansi(&raw);
    assert!(text.contains("[c]") || text.contains("Checkpoint"));
    assert!(text.contains("[p]") || text.contains("Poll"));
    assert!(text.contains("[q") || text.contains("Detach"));
}

#[test]
fn tier1_f9_pty_reflects_zone_transition_yellow_and_red() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let quota_file = env.quota_file.clone();
    let driver = format!(
        r#"
assert wait_for_tui_ready()
wait_for_zone("GREEN")
with open({qf:?}, "w") as f:
    f.write({yellow:?})
os.write(master, b"p")
wait_for_zone("YELLOW")
assert wait_for_pty_text(b"YELLOW")
with open({qf:?}, "w") as f:
    f.write({red:?})
os.write(master, b"p")
wait_for_zone("RED")
assert wait_for_pty_text(b"RED")
os.write(master, b"q")
rc = wait_exit()
"#,
        qf = quota_file.to_str().unwrap(),
        yellow = yellow_usage_json(),
        red = red_usage_json(),
    );
    let (rc, raw, _) = run_pty_session_with_args(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        &[
            "--max-turn-pct",
            "100",
            "--spike-runway-multiplier",
            "0.01",
            "--max-burn-rate",
            "1000000",
        ],
        &driver,
    );
    assert_eq!(rc, 0);
    let text = strip_ansi(&raw);
    assert!(text.contains("YELLOW"));
    assert!(text.contains("RED"));
}

#[test]
fn tier1_f9_pty_reflects_live_hook_events() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let payload = post_tool_payload(&env.repo, "conv-pty-feed", "cargo_test", None);
    let driver = format!(
        r#"
assert wait_for_tui_ready()
subprocess.run([{bin:?}, "hook", "--event", "PostToolUse"], input={payload:?}.encode(), env=proc_env, stdout=subprocess.DEVNULL, check=True)
assert wait_for_pty_text(b"cargo_test")
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        payload = payload,
    );
    let (rc, raw, _) = run_pty_session(&env, &env.repo, &agy, &notify, 80, 24, &driver);
    assert_eq!(rc, 0);
    let text = strip_ansi(&raw);
    assert!(text.contains("cargo_test"));
}

// --- F10: TUI hotkeys & safe terminal cleanup ---

#[test]
fn tier1_f10_hotkey_q_detaches_and_restores_terminal() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(raw.contains("\x1b[?1049l"), "expected alt screen leave");
    assert!(!expected_socket_path(&env.runtime_dir, &env.repo).exists());
}

#[test]
fn tier1_f10_hotkey_ctrl_c_detaches_and_restores_terminal() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
os.write(master, b"\x03")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(raw.contains("\x1b[?1049l"));
    assert!(!expected_socket_path(&env.runtime_dir, &env.repo).exists());
}

#[test]
fn tier1_f10_hotkey_c_arms_manual_checkpoint() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let driver = r#"
assert wait_for_tui_ready()
os.write(master, b"c")
st = wait_for_checkpoint_armed()
driver_log.append(json.dumps(st))
os.write(master, b"q")
rc = wait_exit()
"#;
    let (rc, _, dlog) = run_pty_session(&env, &env.repo, &agy, &notify, 80, 24, driver);
    assert_eq!(rc, 0);
    let st: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert_eq!(st["manual_checkpoint"], true);
}

#[test]
fn tier1_f10_hotkey_p_triggers_immediate_quota_poll() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, _, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
assert wait_for_agy_calls(1)
os.write(master, b"p")
assert wait_for_agy_calls(2)
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(env.agy_call_count() >= 2);
}

#[test]
fn tier1_f10_sigterm_during_pty_restores_terminal_and_socket() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
proc.send_signal(signal.SIGTERM)
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(raw.contains("\x1b[?1049l"));
    assert!(!expected_socket_path(&env.runtime_dir, &env.repo).exists());
}

// --- F11: Non-TTY / --plain fallback stream ---

#[test]
fn tier1_f11_plain_flag_emits_logs_without_alt_screen() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());

    let out = watcher.stdout_text();
    assert!(!out.is_empty());
    assert!(!out.contains("\x1b[?1049h"));
}

#[test]
fn tier1_f11_piped_stdout_auto_falls_back_to_plain_without_flag() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher =
        env.spawn_watcher_piped_no_plain_flag(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());

    let out = watcher.stdout_text();
    assert!(!out.contains("\x1b[?1049h"));
    assert!(!out.is_empty());
}

#[test]
fn tier1_f11_plain_logs_zone_changes() {
    let env = TestEnv::new();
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
            "--spike-runway-multiplier",
            "0.01",
            "--max-burn-rate",
            "1000000",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_quota_json(&yellow_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    env.set_quota_json(&red_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    watcher.wait_for_stdout_contains("YELLOW", Duration::from_secs(3));
    watcher.wait_for_stdout_contains("RED", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f11_plain_logs_hook_events_and_errors() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-log-ev", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("PostToolUse"),
        &post_tool_payload(&env.repo, "c-log-ev", "run_tests", Some("exit 1")),
    );
    let _ = env.run_hook_json(Some("Stop"), &stop_payload(&env.repo, "c-log-ev", "ERROR"));

    watcher.wait_for_stdout_contains("run_tests", Duration::from_secs(3));
    watcher.wait_for_stdout_contains("Stop", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f11_plain_logs_checkpoint_and_wake_timer() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let systemd_dir = env.root.path().join("systemd");
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--systemd-dir",
            systemd_dir.to_str().unwrap(),
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let _ = env.control_json(&env.repo, "checkpoint");
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-plain-cp", "gemini-4-neon-medium"),
    );
    write_handoff(&env.repo, &valid_handoff_json("plain-wake-task", false));
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-plain-cp", "NO_TOOL_CALL"),
    );

    watcher.wait_for_stdout_contains(
        "quotanap-resume-plain-wake-task.timer",
        Duration::from_secs(4),
    );
    assert!(watcher.detach_and_wait().success());
}

// --- F12: Zero-prompt `-d <repo>` attach UX & CLI preservation ---

#[test]
fn tier1_f12_bare_d_attaches_watcher_even_with_existing_handoff() {
    let env = TestEnv::new();
    write_handoff(&env.repo, &valid_handoff_json("existing-task", false));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    let st = env.control_json(&env.repo, "status");
    assert_eq!(st["ok"], true);
    // Ensure agy was only called for /usage, never as a headless task run
    let calls = fs::read_to_string(&env.agy_log).unwrap_or_default();
    for line in calls.lines() {
        assert!(line.contains("/usage"), "unexpected agy invocation: {line}");
    }
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier1_f12_resume_flag_runs_existing_handoff_dry_run() {
    let env = TestEnv::new();
    write_handoff(&env.repo, &valid_handoff_json("resume-flag-task", false));
    let agy = env.write_dynamic_mock_agy();

    let out = env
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
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "CHECKPOINTED");
    assert_eq!(v["handoff"]["task_id"], "resume-flag-task");
}

#[test]
fn tier1_f12_prompt_arg_initializes_handoff_and_runs_dry_run() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();

    let out = env
        .base_cmd()
        .args([
            "Refactor scheduler",
            "-d",
            env.repo.to_str().unwrap(),
            "--dry-run",
            "--agy-bin",
            agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(env.repo.join(".quotanap/handoff.json").exists());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "QUOTA_EXHAUSTED");
}

#[test]
fn tier1_f12_quota_json_subcommand_preserved() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let out = env
        .base_cmd()
        .args(["quota", "--json", "--agy-bin", agy.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["action"], "PROCEED");
    assert_eq!(v["evaluation"]["zone"], "GREEN");
}

#[test]
fn tier1_f12_init_and_run_subcommands_preserved() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let handoff = env.repo.join(".quotanap/handoff.json");

    let init = env
        .base_cmd()
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "preserved-init",
            "--goal",
            "Verify init/run",
            "--next-action",
            "Run slice",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let run = env
        .base_cmd()
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            env.repo.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(run.status.success());
    let v: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(v["status"], "CHECKPOINTED");
}

// ============================================================================
// TIER 2: BOUNDARY & CORNER CASES (F1 - F12, 5 cases each = 60 tests)
// ============================================================================

// --- F1 Boundaries ---

#[test]
fn tier2_f1_empty_stdin_fails_open() {
    let env = TestEnv::new();
    let v = env.run_hook_json(Some("PreInvocation"), "");
    assert_eq!(v, json!({}));
}

#[test]
fn tier2_f1_malformed_json_stdin_fails_open() {
    let env = TestEnv::new();
    let v = env.run_hook_json(Some("PreInvocation"), "{not-valid-json");
    assert_eq!(v, json!({}));
}

#[test]
fn tier2_f1_hanging_socket_times_out_and_fails_open() {
    let env = TestEnv::new();
    let sock_path = expected_socket_path(&env.runtime_dir, &env.repo);
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        }
    });

    let start = Instant::now();
    let payload = pre_invocation_payload(&env.repo, "c-hang", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    let elapsed = start.elapsed();
    let _ = done_tx.send(());

    assert_eq!(v, json!({}));
    assert!(
        elapsed < Duration::from_millis(1000),
        "hook blocked too long on hanging socket: {elapsed:?}"
    );
    let _ = handle.join();
}

#[test]
fn tier2_f1_malformed_ipc_response_fails_open() {
    let env = TestEnv::new();
    let sock_path = expected_socket_path(&env.runtime_dir, &env.repo);
    let listener = UnixListener::bind(&sock_path).unwrap();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"not-valid-json-response\n");
        }
    });

    let payload = pre_invocation_payload(&env.repo, "c-bad-ipc", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(v, json!({}));
    let _ = handle.join();
}

#[test]
fn tier2_f1_stale_econnrefused_socket_fails_open() {
    let env = TestEnv::new();
    let sock_path = expected_socket_path(&env.runtime_dir, &env.repo);
    {
        let _listener = UnixListener::bind(&sock_path).unwrap();
    } // dropped -> socket file remains on disk, ECONNREFUSED
    assert!(sock_path.exists());

    let payload = pre_invocation_payload(&env.repo, "c-stale", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(v, json!({}));
}

// --- F2 Boundaries ---

#[test]
fn tier2_f2_sibling_repo_isolated_from_watched_repo() {
    let env = TestEnv::new();
    let sibling = env.new_repo("repo_b");
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let sib_payload = pre_invocation_payload(&sibling, "c-sib", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &sib_payload),
        json!({})
    );

    let watched_payload = pre_invocation_payload(&env.repo, "c-main", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &watched_payload)
            .get("injectSteps")
            .is_some()
    );
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f2_nested_git_repo_stops_ancestor_walk() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let nested_git = env.repo.join("vendor").join("nested_repo");
    e2e_support::init_git_repo(&nested_git);
    let nested_sub = nested_git.join("src");
    fs::create_dir_all(&nested_sub).unwrap();

    // Ancestor walk from nested_sub must stop at nested_git/.git and NOT match env.repo
    let payload = pre_invocation_payload(&nested_sub, "c-nested", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f2_workspace_paths_fallback_when_cwd_absent() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    // IDE language_server 2.19.1 omits cwd and hookEventName, providing workspacePaths
    let payload = json!({
        "conversationId": "conv-ide-ws",
        "workspacePaths": [env.repo.to_string_lossy()],
        "modelName": "gemini-4-neon-medium",
        "invocationNum": 1
    })
    .to_string();
    let out = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(out.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f2_symlinked_repo_path_canonicalizes_to_watcher() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let link_path = env.root.path().join("repo_symlink");
    symlink(&env.repo, &link_path).unwrap();

    let payload = pre_invocation_payload(&link_path, "c-symlink", "gemini-4-neon-medium");
    let out = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(out.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f2_nonexistent_cwd_fails_open() {
    let env = TestEnv::new();
    let payload = json!({
        "conversationId": "c-missing",
        "cwd": "/nonexistent/quotanap/path/12345",
        "workspacePaths": ["/nonexistent/quotanap/ws/67890"],
        "modelName": "gemini-4-neon-medium",
        "invocationNum": 1
    })
    .to_string();
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
}

// --- F3 Boundaries ---

#[test]
fn tier2_f3_shape_fallback_without_flag_or_hook_event_name() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // PostToolUse shape without --event and without hookEventName
    let tool_payload = json!({
        "conversationId": "c-shape",
        "workspacePaths": [env.repo.to_string_lossy()],
        "stepIdx": 2,
        "toolCall": { "name": "shape_tool_detect", "args": {} }
    })
    .to_string();
    assert_eq!(env.run_hook_json(None, &tool_payload), json!({}));
    watcher.wait_for_stdout_contains("shape_tool_detect", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f3_snake_case_payload_aliases_accepted() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let payload = json!({
        "conversation_id": "conv-snake-1",
        "workspace_paths": [env.repo.to_string_lossy()],
        "model_name": "gemini-4-neon-medium",
        "invocation_num": 1,
        "hook_event_name": "PreInvocation"
    })
    .to_string();
    let out = env.run_hook_json(None, &payload);
    assert!(out.get("injectSteps").is_some());
    watcher.wait_for_stdout_contains("conv-snake-1", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f3_post_tool_use_with_error_object_returns_empty_and_logs() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = post_tool_payload(
        &env.repo,
        "c-tool-err",
        "run_command",
        Some("permission denied"),
    );
    assert_eq!(env.run_hook_json(Some("PostToolUse"), &payload), json!({}));
    watcher.wait_for_stdout_contains("run_command", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f3_unknown_event_flag_fails_open() {
    let env = TestEnv::new();
    let payload = pre_invocation_payload(&env.repo, "c-unk", "gemini-4-neon-medium");
    let out = env.run_hook(Some("NonExistentEvent"), &payload);
    // Either rejects unknown ValueEnum at CLI or fails open — must not panic
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked at"));
}

#[test]
fn tier2_f3_empty_conversation_id_handled_safely() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let payload = json!({
        "cwd": env.repo.to_string_lossy(),
        "modelName": "gemini-4-neon-medium",
        "invocationNum": 1
    })
    .to_string();
    let out = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(out.is_object());
    assert!(watcher.detach_and_wait().success());
}

// --- F4 Boundaries ---

#[test]
fn tier2_f4_install_ide_preserves_unrelated_user_hooks() {
    let env = TestEnv::new();
    let cfg = env.gemini_config_dir();
    fs::create_dir_all(&cfg).unwrap();
    fs::write(
        cfg.join("hooks.json"),
        json!({
            "my-custom-hook": {
                "PreInvocation": [{"type": "command", "command": "/bin/true", "timeout": 5}]
            }
        })
        .to_string(),
    )
    .unwrap();

    assert!(
        env.base_cmd()
            .arg("install-ide")
            .status()
            .unwrap()
            .success()
    );
    let hooks: Value =
        serde_json::from_str(&fs::read_to_string(cfg.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(
        hooks["my-custom-hook"]["PreInvocation"][0]["command"],
        "/bin/true"
    );
    assert!(hooks["quotanap"]["PreInvocation"].is_array());
}

#[test]
fn tier2_f4_install_ide_no_hook_flag_skips_hooks_json() {
    let env = TestEnv::new();
    let out = env
        .base_cmd()
        .args(["install-ide", "--no-hook"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!env.gemini_config_dir().join("hooks.json").exists());
    assert!(
        env.gemini_config_dir()
            .join("skills")
            .join("quotanap")
            .join("SKILL.md")
            .exists()
    );
}

#[test]
fn tier2_f4_install_ide_propagates_custom_red_grace_turns() {
    let env = TestEnv::new();
    let out = env
        .base_cmd()
        .args(["install-ide", "--red-grace-turns", "5"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    for ev in ["PreInvocation", "PostInvocation", "Stop"] {
        let cmd = hooks["quotanap"][ev][0]["command"].as_str().unwrap();
        assert!(cmd.contains("--red-grace-turns 5"), "{ev}: {cmd}");
    }
    let ptu_cmd = hooks["quotanap"]["PostToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(ptu_cmd.contains("--red-grace-turns 5"));
}

#[test]
fn tier2_f4_install_ide_is_idempotent_on_repeat() {
    let env = TestEnv::new();
    assert!(
        env.base_cmd()
            .arg("install-ide")
            .status()
            .unwrap()
            .success()
    );
    assert!(
        env.base_cmd()
            .arg("install-ide")
            .status()
            .unwrap()
            .success()
    );

    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(env.gemini_config_dir().join("hooks.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        hooks["quotanap"]["PreInvocation"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        hooks["quotanap"]["PostToolUse"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        hooks["quotanap"]["PostInvocation"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(hooks["quotanap"]["Stop"].as_array().unwrap().len(), 1);
}

#[test]
fn tier2_f4_uninstall_ide_noop_when_clean_and_preserves_others() {
    let env = TestEnv::new();
    // 1. Clean dir (no hooks.json)
    assert!(
        env.base_cmd()
            .arg("uninstall-ide")
            .status()
            .unwrap()
            .success()
    );

    // 2. With unrelated hooks only
    let cfg = env.gemini_config_dir();
    fs::create_dir_all(&cfg).unwrap();
    fs::write(
        cfg.join("hooks.json"),
        json!({"other-plugin": {"Stop": []}}).to_string(),
    )
    .unwrap();
    assert!(
        env.base_cmd()
            .arg("uninstall-ide")
            .status()
            .unwrap()
            .success()
    );
    let hooks: Value =
        serde_json::from_str(&fs::read_to_string(cfg.join("hooks.json")).unwrap()).unwrap();
    assert!(hooks.get("other-plugin").is_some());
    assert!(hooks.get("quotanap").is_none());
}

// --- F5 Boundaries ---

#[test]
fn tier2_f5_watcher_cleans_up_stale_econnrefused_socket() {
    let env = TestEnv::new();
    let sock_path = expected_socket_path(&env.runtime_dir, &env.repo);
    {
        let _dead = UnixListener::bind(&sock_path).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while std::os::unix::net::UnixStream::connect(&sock_path).is_ok() {
        assert!(
            Instant::now() < deadline,
            "stale test socket remained connectable"
        );
        thread::sleep(Duration::from_millis(2));
    }
    assert!(sock_path.exists());

    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    let st = env.control_json(&env.repo, "status");
    assert_eq!(st["ok"], true);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f5_duplicate_watcher_rejected_and_preserves_live_socket() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);

    let dup = env
        .base_cmd()
        .args([
            "-d",
            env.repo.to_str().unwrap(),
            "--plain",
            "--runtime-dir",
            env.runtime_dir.to_str().unwrap(),
            "--agy-bin",
            agy.to_str().unwrap(),
            "--notify-bin",
            notify.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!dup.status.success(), "duplicate watcher must fail");
    assert!(watcher.sock_path.exists(), "live socket must remain intact");
    assert_eq!(env.control_json(&env.repo, "status")["ok"], true);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f5_invalid_directory_rejected_cleanly() {
    let env = TestEnv::new();
    let out = env
        .base_cmd()
        .args([
            "-d",
            "/nonexistent/quotanap/repo/xyz",
            "--plain",
            "--runtime-dir",
            env.runtime_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked at"));
}

#[test]
fn tier2_f5_invalid_thresholds_rejected_cleanly() {
    let env = TestEnv::new();
    let out = env
        .base_cmd()
        .args([
            "-d",
            env.repo.to_str().unwrap(),
            "--plain",
            "--yellow",
            "0.10",
            "--red",
            "0.50",
            "--runtime-dir",
            env.runtime_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked at"));
}

#[test]
fn tier2_f5_post_detach_hooks_immediately_return_empty() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());

    let payload = pre_invocation_payload(&env.repo, "c-after-detach", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
}

// --- F6 Boundaries ---

#[test]
fn tier2_f6_slow_agy_does_not_block_pre_invocation() {
    let env = TestEnv::new();
    let slow_agy = env.write_slow_mock_agy("2.0");
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &slow_agy, &notify, &["--poll-secs", "60"]);

    // Fire PreInvocation immediately while 2.0s agy poll is still running
    let start = Instant::now();
    let payload = pre_invocation_payload(&env.repo, "c-fast-hook", "gemini-4-neon-medium");
    let v = env.run_hook_json(Some("PreInvocation"), &payload);
    let elapsed = start.elapsed();

    assert_eq!(v, json!({}));
    assert!(
        elapsed < Duration::from_millis(500),
        "PreInvocation blocked on slow agy: {elapsed:?}"
    );
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f6_failing_agy_keeps_watcher_alive_and_fail_open() {
    let env = TestEnv::new();
    let fail_agy = env.write_failing_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &fail_agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_agy_calls_at_least(1, Duration::from_secs(4));

    let st = env.control_json(&env.repo, "status");
    assert_eq!(st["ok"], true);
    let payload = pre_invocation_payload(&env.repo, "c-fail-agy", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f6_sentinel_1970_reset_time_ignored_cleanly() {
    let env = TestEnv::new();
    env.set_quota_json(&usage_json(
        1.0,
        1.0,
        "1970-01-01T00:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f6_quota_reset_jump_gt_2pct_resets_zone_and_burn() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    // Quota resets upward (+0.70 > +0.02)
    env.set_quota_json(&green_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f6_burn_rate_ols_computes_positive_rate_over_11s() {
    let env = TestEnv::new();
    let seq = vec![
        usage_json(
            0.90,
            0.50,
            "2099-01-01T05:00:00Z",
            1.0,
            "1970-01-01T00:00:00Z",
        ),
        usage_json(
            0.90,
            0.46,
            "2099-01-01T05:00:00Z",
            1.0,
            "1970-01-01T00:00:00Z",
        ),
        usage_json(
            0.90,
            0.42,
            "2099-01-01T05:00:00Z",
            1.0,
            "1970-01-01T00:00:00Z",
        ),
    ];
    let agy = env.write_sequence_mock_agy(&seq);
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    thread::sleep(Duration::from_secs(5));
    let _ = env.control_json(&env.repo, "poll");
    let _ = env.wait_for_remaining_fraction_at_most(&env.repo, 0.47, Duration::from_secs(4));

    thread::sleep(Duration::from_secs(6));
    let _ = env.control_json(&env.repo, "poll");
    let st = env.wait_for_remaining_fraction_at_most(&env.repo, 0.43, Duration::from_secs(4));
    let plain = watcher.stdout_text();
    let status_positive = st
        .get("burn_pct_per_min")
        .and_then(|v| v.as_f64())
        .is_some_and(|r| r > 0.0);
    let plain_positive = plain
        .split("%/min")
        .take(plain.matches("%/min").count())
        .any(|prefix| {
            let token = prefix.split_whitespace().last().unwrap_or("");
            let num_str = token.rsplit('=').next().unwrap_or(token);
            num_str.parse::<f64>().is_ok_and(|r| r > 0.0)
        });
    assert!(
        status_positive || plain_positive,
        "expected positive burn rate (> 0 %/min) after 11s declining polls; status={st} plain={plain}"
    );
    assert!(watcher.detach_and_wait().success());
}

// --- F7 Boundaries ---

#[test]
fn tier2_f7_exact_020_is_yellow_and_0201_is_green() {
    let env = TestEnv::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.201,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-b020", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );

    env.set_quota_json(&usage_json(
        0.90,
        0.20,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    let y = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(y.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f7_exact_008_is_yellow_and_0079_is_red() {
    let env = TestEnv::new();
    env.set_quota_json(&usage_json(
        0.90,
        0.08,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let p1 = pre_invocation_payload(&env.repo, "c-b008", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &p1)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &p1), json!({}));

    env.set_quota_json(&usage_json(
        0.90,
        0.079,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let r0 = env.run_hook_json(Some("PreInvocation"), &p1);
    assert!(r0.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f7_red_grace_turns_zero_terminates_after_hit_zero() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--red-grace-turns", "0"],
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-grace0", "gemini-4-neon-medium");
    let hit0 = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(hit0.get("injectSteps").is_some());
    assert!(hit0.get("terminationBehavior").is_none());

    let hit1 = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(hit1["terminationBehavior"], "terminate");
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f7_red_grace_turns_three_allows_three_turns() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--red-grace-turns", "3"],
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-grace3", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &payload)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    let hit4 = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(hit4["terminationBehavior"], "terminate");
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f7_zero_remaining_fraction_triggers_red() {
    let env = TestEnv::new();
    env.set_quota_json(&usage_json(
        0.0,
        0.0,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-zero", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &payload)
            .get("injectSteps")
            .is_some()
    );
    assert!(watcher.detach_and_wait().success());
}

// --- F8 Boundaries ---

#[cfg(target_os = "linux")]
#[test]
fn tier2_f8_stop_synthesizes_valid_v1_handoff_when_missing() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let handoff_path = env.repo.join(".quotanap/handoff.json");
    assert!(!handoff_path.exists());

    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-synth", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-synth", "TERMINAL_CUSTOM_HOOK"),
    );

    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    let synthesized: Value =
        serde_json::from_str(&fs::read_to_string(&handoff_path).unwrap()).unwrap();
    assert_eq!(synthesized["version"], 1);
    assert_eq!(synthesized["completed"], false);
    assert!(
        synthesized["task_id"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    );
    assert!(
        synthesized["next_action"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier2_f8_stop_replaces_corrupt_handoff_with_valid_v1_fallback() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, "{corrupt json!!!");
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-corrupt", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-corrupt", "NO_TOOL_CALL"),
    );

    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    let fixed: Value =
        serde_json::from_str(&fs::read_to_string(env.repo.join(".quotanap/handoff.json")).unwrap())
            .unwrap();
    assert_eq!(fixed["version"], 1);
    assert_eq!(fixed["completed"], false);
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier2_f8_stop_skips_timer_when_handoff_completed_true() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, &valid_handoff_json("done-task", true));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-done", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-done", "NO_TOOL_CALL"),
    );
    assert!(watcher.detach_and_wait().success());

    let timers: Vec<_> = fs::read_dir(env.systemd_user_dir())
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert!(timers.is_empty(), "completed handoff must skip wake timer");
}

#[cfg(target_os = "linux")]
#[test]
fn tier2_f8_stop_in_green_does_not_schedule_timer() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-green-stop", "NO_TOOL_CALL"),
    );
    assert!(watcher.detach_and_wait().success());

    let timers: Vec<_> = fs::read_dir(env.systemd_user_dir())
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert!(timers.is_empty(), "GREEN Stop must not schedule wake timer");
    assert!(!env.repo.join(".quotanap/handoff.json").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn tier2_f8_missing_notify_bin_degrades_gracefully_and_schedules_timer() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let missing_notify = env.root.path().join("does-not-exist-notify-send");
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &missing_notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    write_handoff(&env.repo, &valid_handoff_json("100%percent-task", false));
    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-miss-notify", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-miss-notify", "NO_TOOL_CALL"),
    );

    let svc_path =
        env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
            p.extension().is_some_and(|e| e == "service")
        });
    let svc = fs::read_to_string(&svc_path).unwrap();
    // Ensure systemd percent-escaping invariant holds on rendered unit
    let stripped = svc.replace("%%", "");
    assert!(!stripped.contains('%'), "unescaped % in service:\n{svc}");
    assert!(watcher.detach_and_wait().success());
}

// --- F9 Boundaries ---

#[test]
fn tier2_f9_pty_60x18_renders_without_panic() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        60,
        18,
        r#"
assert wait_for_tui_ready()
wait_for_zone("GREEN")
assert wait_for_pty_text(b"GREEN")
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    let text = strip_ansi(&raw);
    assert!(!text.contains("panicked at"));
    assert!(text.contains("GREEN"));
}

#[test]
fn tier2_f9_pty_40x12_tiny_terminal_renders_without_panic() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        40,
        12,
        r#"
assert wait_for_tui_ready()
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(!strip_ansi(&raw).contains("panicked at"));
}

#[test]
fn tier2_f9_pty_long_repo_path_and_conv_id_no_panic() {
    let env = TestEnv::new();
    let long_repo = env.new_repo(&"long-segment-".repeat(6));
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let long_conv = "conv-very-long-identifier-".repeat(4);
    let payload = pre_invocation_payload(&long_repo, &long_conv, "gemini-4-neon-medium");
    let driver = format!(
        r#"
assert wait_for_tui_ready()
subprocess.run([{bin:?}, "hook", "--event", "PreInvocation"], input={payload:?}.encode(), env=proc_env, stdout=subprocess.DEVNULL, check=True)
assert wait_for_pty_text(b"PRE")
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        payload = payload,
    );
    let (rc, raw, _) = run_pty_session(&env, &long_repo, &agy, &notify, 60, 18, &driver);
    assert_eq!(rc, 0);
    assert!(!strip_ansi(&raw).contains("panicked at"));
}

#[test]
fn tier2_f9_pty_resize_from_80x24_to_60x18_stable() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 18, 60, 0, 0))
os.killpg(proc.pid, signal.SIGWINCH)
drain(0.25)
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(!strip_ansi(&raw).contains("panicked at"));
}

#[test]
fn tier2_f9_pty_unknown_keys_ignored_cleanly() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let driver = format!(
        r#"
assert wait_for_tui_ready()
os.write(master, b"xz\x1b[A")
drain(0.15)
st = subprocess.check_output([{bin:?}, "control", "-d", {repo:?}, "status"], env=proc_env)
driver_log.append(st.decode())
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        repo = env.repo.to_str().unwrap(),
    );
    let (rc, _, dlog) = run_pty_session(&env, &env.repo, &agy, &notify, 60, 18, &driver);
    assert_eq!(rc, 0);
    let st: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert_eq!(st["manual_checkpoint"], false);
}

// --- F10 Boundaries ---

#[test]
fn tier2_f10_hotkey_c_idempotent_when_pressed_twice() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let driver = r#"
assert wait_for_tui_ready()
os.write(master, b"cc")
st = wait_for_checkpoint_armed()
driver_log.append(json.dumps(st))
os.write(master, b"q")
rc = wait_exit()
"#;
    let (rc, _, dlog) = run_pty_session(&env, &env.repo, &agy, &notify, 80, 24, driver);
    assert_eq!(rc, 0);
    let st: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert_eq!(st["manual_checkpoint"], true);
}

#[test]
fn tier2_f10_hotkey_q_cleans_socket_for_immediate_hook_noop() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, _, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        80,
        24,
        r#"
assert wait_for_tui_ready()
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    let payload = pre_invocation_payload(&env.repo, "c-post-q", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
}

#[test]
fn tier2_f10_hotkey_ctrl_c_cleans_socket_and_restores_screen() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        60,
        18,
        r#"
assert wait_for_tui_ready()
os.write(master, b"\x03")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(raw.contains("\x1b[?1049l"));
    assert!(!expected_socket_path(&env.runtime_dir, &env.repo).exists());
}

#[test]
fn tier2_f10_hotkey_p_coalesces_without_crash() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let (rc, raw, _) = run_pty_session(
        &env,
        &env.repo,
        &agy,
        &notify,
        60,
        18,
        r#"
assert wait_for_tui_ready()
assert wait_for_agy_calls(1)
os.write(master, b"ppp")
assert wait_for_agy_calls(2)
os.write(master, b"q")
rc = wait_exit()
"#,
    );
    assert_eq!(rc, 0);
    assert!(!strip_ansi(&raw).contains("panicked at"));
}

#[test]
fn tier2_f10_control_invalid_action_rejected() {
    let env = TestEnv::new();
    let out = env.control(&env.repo, "nonexistent-action");
    assert!(!out.status.success());
}

// --- F11 Boundaries ---

#[test]
fn tier2_f11_plain_handles_rapid_hook_burst() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    for i in 0..20 {
        let payload = post_tool_payload(&env.repo, "c-burst", &format!("tool_{i}"), None);
        assert_eq!(env.run_hook_json(Some("PostToolUse"), &payload), json!({}));
    }
    watcher.wait_for_stdout_contains("tool_19", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f11_plain_logs_manual_checkpoint_and_termination() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--red-grace-turns", "0"],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let _ = env.control_json(&env.repo, "checkpoint");
    let payload = pre_invocation_payload(&env.repo, "c-p-term", "gemini-4-neon-medium");
    let _ = env.run_hook_json(Some("PreInvocation"), &payload);
    let term = env.run_hook_json(Some("PreInvocation"), &payload);
    assert_eq!(term["terminationBehavior"], "terminate");

    watcher.wait_for_stdout_contains("terminate", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f11_plain_logs_stop_handoff_and_timer() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let systemd_dir = env.root.path().join("systemd");
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &[
            "--poll-secs",
            "60",
            "--systemd-dir",
            systemd_dir.to_str().unwrap(),
        ],
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-pl-stop", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-pl-stop", "NO_TOOL_CALL"),
    );

    watcher.wait_for_stdout_contains(".timer", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f11_non_tty_exit_cleans_socket_and_metadata() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher =
        env.spawn_watcher_piped_no_plain_flag(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    let sock = watcher.sock_path.clone();
    let meta = watcher.meta_path.clone();

    assert!(watcher.send_sigterm_and_wait().success());
    assert!(!sock.exists());
    assert!(!meta.exists());
}

#[test]
fn tier2_f11_plain_with_missing_agy_bin_starts_and_fails_open() {
    let env = TestEnv::new();
    let missing_agy = env.root.path().join("missing-agy-bin");
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &missing_agy, &notify, &["--poll-secs", "60"]);
    let payload = pre_invocation_payload(&env.repo, "c-no-agy-bin", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );
    assert!(watcher.detach_and_wait().success());
    assert!(!watcher.stderr_text().contains("panicked at"));
}

// --- F12 Boundaries ---

#[test]
fn tier2_f12_help_lists_required_subcommands_and_flags() {
    let env = TestEnv::new();
    let out = env.base_cmd().arg("--help").output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    for token in [
        "quota",
        "init",
        "run",
        "hook",
        "watch",
        "control",
        "install-ide",
        "uninstall-ide",
        "--resume",
        "--plain",
    ] {
        assert!(help.contains(token), "missing {token} in --help:\n{help}");
    }
}

#[test]
fn tier2_f12_bare_d_with_corrupt_handoff_still_attaches_watcher() {
    let env = TestEnv::new();
    write_handoff(&env.repo, "{corrupt json");
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    assert_eq!(env.control_json(&env.repo, "status")["ok"], true);
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier2_f12_resume_without_handoff_fails_cleanly() {
    let env = TestEnv::new();
    let out = env
        .base_cmd()
        .args(["--resume", "-d", env.repo.to_str().unwrap(), "--dry-run"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked at"));
}

#[test]
fn tier2_f12_quota_json_handles_1970_sentinel_and_failover() {
    let env = TestEnv::new();
    env.set_quota_json(&usage_json(
        0.70,
        0.03,
        "2099-01-01T05:00:00Z",
        1.0,
        "1970-01-01T00:00:00Z",
    ));
    let agy = env.write_dynamic_mock_agy();
    let out = env
        .base_cmd()
        .args([
            "quota",
            "--json",
            "--fallback-model",
            "claude-sonnet-5.5",
            "--agy-bin",
            agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["action"], "FAILOVER");
    assert_eq!(v["to_model"], "claude-sonnet-5.5");
}

#[test]
fn tier2_f12_run_dry_run_red_schedules_systemd_dry_run() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let handoff = env.repo.join(".quotanap/handoff.json");
    write_handoff(&env.repo, &valid_handoff_json("dry-run-sched", false));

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
            "--schedule-systemd",
            "--wake-backend",
            "systemd",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "QUOTA_EXHAUSTED");
    assert_eq!(v["scheduled_unit"], "quotanap-resume-dry-run-sched.timer");
}

// ============================================================================
// TIER 3: CROSS-FEATURE COMBINATIONS (12 pairwise integration tests)
// ============================================================================

#[test]
fn tier3_watched_repo_red_vs_unwatched_repo_empty_json() {
    let env = TestEnv::new();
    let other_repo = env.new_repo("unwatched_repo");
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let watched_out = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-w", "gemini-4-neon-medium"),
    );
    assert!(watched_out.get("injectSteps").is_some());

    let unwatched_out = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&other_repo, "c-u", "gemini-4-neon-medium"),
    );
    assert_eq!(unwatched_out, json!({}));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier3_yellow_to_green_to_yellow_warns_at_most_once_per_session() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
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
            "--spike-runway-multiplier",
            "0.01",
            "--max-burn-rate",
            "1000000",
        ],
    );
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "conv-rearm", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &payload)
            .get("injectSteps")
            .is_some()
    );
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );

    // Return to GREEN
    env.set_quota_json(&green_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );

    // Drop back to YELLOW -> must NOT re-inject for the same session
    env.set_quota_json(&yellow_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );

    // A fresh session still receives its 1x Yellow warning
    let fresh_payload = pre_invocation_payload(&env.repo, "conv-new", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &fresh_payload)
            .get("injectSteps")
            .is_some()
    );
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier3_multi_conversation_yellow_and_red_isolation() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--red-grace-turns", "1"],
    );
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let p1 = pre_invocation_payload(&env.repo, "conv-alpha", "gemini-4-neon-medium");
    let p2 = pre_invocation_payload(&env.repo, "conv-beta", "gemini-4-neon-medium");

    // Both conversations receive their own 1x Yellow warning independently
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

    // Transition to RED: conv-alpha progresses through grace independently of conv-beta
    env.set_quota_json(&red_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    assert!(
        env.run_hook_json(Some("PreInvocation"), &p1)
            .get("injectSteps")
            .is_some()
    ); // alpha hit 0
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &p1), json!({})); // alpha hit 1
    assert!(
        env.run_hook_json(Some("PreInvocation"), &p2)
            .get("injectSteps")
            .is_some()
    ); // beta hit 0 (not terminated!)
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &p1)["terminationBehavior"],
        "terminate"
    ); // alpha hit 2
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier3_control_checkpoint_in_green_triggers_red_stop_notify_timer() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let _ = env.control_json(&env.repo, "checkpoint");
    let pre = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-cp-flow", "gemini-4-neon-medium"),
    );
    assert!(pre.get("injectSteps").is_some());

    write_handoff(&env.repo, &valid_handoff_json("cp-green-task", false));
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-cp-flow", "NO_TOOL_CALL"),
    );

    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(timer.exists());
    let nlog = env.wait_for_file_nonempty(&env.notify_log, Duration::from_secs(3));
    assert!(!nlog.trim().is_empty());
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier3_workspace_paths_no_cwd_post_tool_error_then_red_stop() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let pre = json!({
        "conversationId": "ide-conv-ws",
        "workspacePaths": [env.repo.to_string_lossy()],
        "modelName": "gemini-4-neon-medium",
        "invocationNum": 1
    })
    .to_string();
    assert!(
        env.run_hook_json(Some("PreInvocation"), &pre)
            .get("injectSteps")
            .is_some()
    );

    let tool = json!({
        "conversationId": "ide-conv-ws",
        "workspacePaths": [env.repo.to_string_lossy()],
        "stepIdx": 2,
        "toolCall": { "name": "write_file", "args": {} },
        "error": { "message": "disk full" }
    })
    .to_string();
    assert_eq!(env.run_hook_json(Some("PostToolUse"), &tool), json!({}));

    let stop = json!({
        "conversationId": "ide-conv-ws",
        "workspacePaths": [env.repo.to_string_lossy()],
        "executionNum": 1,
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    })
    .to_string();
    assert_eq!(env.run_hook_json(Some("Stop"), &stop), json!({}));

    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(env.repo.join(".quotanap/handoff.json").exists());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier3_install_ide_commands_execute_against_live_watcher() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    assert!(
        env.base_cmd()
            .arg("install-ide")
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
        .unwrap()
        .to_string();

    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-ide-cmd", "gemini-4-neon-medium");
    let mut child = std::process::Command::new("bash")
        .arg("-c")
        .arg(&pre_cmd)
        .env("HOME", &env.home)
        .env("XDG_RUNTIME_DIR", &env.xdg_runtime)
        .env("QUOTANAP_RUNTIME_DIR", &env.runtime_dir)
        .env_remove("QUOTANAP_MANAGED")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(payload.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier3_plain_stream_records_full_multi_event_sequence() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-seq", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("PostToolUse"),
        &post_tool_payload(&env.repo, "c-seq", "grep_search", None),
    );
    let _ = env.run_hook_json(
        Some("PostInvocation"),
        &json!({
            "conversationId": "c-seq",
            "cwd": env.repo.to_string_lossy(),
            "invocationNum": 1
        })
        .to_string(),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-seq", "NO_TOOL_CALL"),
    );

    watcher.wait_for_stdout_contains("PreInvocation", Duration::from_secs(3));
    watcher.wait_for_stdout_contains("grep_search", Duration::from_secs(3));
    watcher.wait_for_stdout_contains("Stop", Duration::from_secs(3));
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier3_pty_hotkey_c_triggers_pre_invocation_and_stop_timer() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    write_handoff(&env.repo, &valid_handoff_json("pty-cp-task", false));

    let pre = pre_invocation_payload(&env.repo, "c-pty-cp", "gemini-4-neon-medium");
    let stop = stop_payload(&env.repo, "c-pty-cp", "NO_TOOL_CALL");

    let driver = format!(
        r#"
assert wait_for_tui_ready()
os.write(master, b"c")
wait_for_checkpoint_armed()
out = subprocess.check_output([{bin:?}, "hook", "--event", "PreInvocation"], input={pre:?}.encode(), env=proc_env)
driver_log.append(out.decode().strip())
subprocess.run([{bin:?}, "hook", "--event", "Stop"], input={stop:?}.encode(), env=proc_env, stdout=subprocess.DEVNULL, check=True)
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        pre = pre,
        stop = stop,
    );
    let (rc, _, dlog) = run_pty_session(&env, &env.repo, &agy, &notify, 60, 18, &driver);
    assert_eq!(rc, 0);
    let pre_json: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert!(pre_json.get("injectSteps").is_some());
    let timer = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(timer.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn tier3_stop_synthesizes_handoff_then_resume_dry_run_reads_it() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let _ = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-resume-chain", "gemini-4-neon-medium"),
    );
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-resume-chain", "NO_TOOL_CALL"),
    );
    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(watcher.detach_and_wait().success());

    // Now switch quota back to GREEN and resume via `quotanap --resume -d <repo> --dry-run`
    env.set_quota_json(&green_usage_json());
    let resume = env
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
    assert!(resume.status.success());
    let v: Value = serde_json::from_slice(&resume.stdout).unwrap();
    assert_eq!(v["status"], "CHECKPOINTED");
}

#[test]
fn tier3_control_poll_updates_zone_before_pre_invocation() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    env.set_quota_json(&red_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let out = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-poll-red", "gemini-4-neon-medium"),
    );
    assert!(out.get("injectSteps").is_some());
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier3_managed_env_overrides_active_red_watcher() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let payload = pre_invocation_payload(&env.repo, "c-managed-red", "gemini-4-neon-medium");
    let mut cmd = env.base_cmd();
    cmd.args(["hook", "--event", "PreInvocation"])
        .env("QUOTANAP_MANAGED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(payload.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v, json!({}));
    assert!(watcher.detach_and_wait().success());
}

#[test]
fn tier3_watcher_crash_fallback_leaves_hooks_fail_open_then_reattach_recovers() {
    let env = TestEnv::new();
    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    // Simulate abrupt SIGKILL crash leaving stale socket
    watcher.kill_abruptly();
    let payload = pre_invocation_payload(&env.repo, "c-crash", "gemini-4-neon-medium");
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );

    // Re-attaching cleans stale socket and restores Red protection
    let mut watcher2 = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    let out = env.run_hook_json(Some("PreInvocation"), &payload);
    assert!(out.get("injectSteps").is_some());
    assert!(watcher2.detach_and_wait().success());
}

// ============================================================================
// TIER 4: REAL-WORLD APPLICATION SCENARIOS (7 full E2E scenarios)
// ============================================================================

#[cfg(target_os = "linux")]
#[test]
fn tier4_scenario1_full_green_yellow_tool_red_grace_terminate_stop_wake() {
    let env = TestEnv::new();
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
            "--spike-runway-multiplier",
            "0.01",
            "--max-burn-rate",
            "1000000",
        ],
    );
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let conv = "conv-e2e-full";
    let pre = pre_invocation_payload(&env.repo, conv, "gemini-4-neon-medium");

    // 1. Green turn + PostToolUse
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    assert_eq!(
        env.run_hook_json(
            Some("PostToolUse"),
            &post_tool_payload(&env.repo, conv, "edit_file", None),
        ),
        json!({})
    );

    // 2. Yellow zone -> 1x warning + dedup
    env.set_quota_json(&yellow_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    let y1 = env.run_hook_json(Some("PreInvocation"), &pre);
    assert!(y1["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));

    // 3. Tool error recorded in Yellow
    assert_eq!(
        env.run_hook_json(
            Some("PostToolUse"),
            &post_tool_payload(&env.repo, conv, "cargo_test", Some("1 test failed")),
        ),
        json!({})
    );

    // 4. Red zone -> hit 0 checkpoint prompt, 2 grace turns, hit 3 terminate
    env.set_quota_json(&red_usage_json());
    let _ = env.control_json(&env.repo, "poll");
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let r0 = env.run_hook_json(Some("PreInvocation"), &pre);
    assert!(r0["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(r0.get("terminationBehavior").is_none());
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    assert_eq!(env.run_hook_json(Some("PreInvocation"), &pre), json!({}));
    let r3 = env.run_hook_json(Some("PreInvocation"), &pre);
    assert_eq!(r3["terminationBehavior"], "terminate");
    assert!(r3["injectSteps"][0]["errorMessage"]["userMessage"].is_string());

    // 5. Stop -> verifies/synthesizes handoff, fires notify-send, schedules Persistent=true timer
    write_handoff(&env.repo, &valid_handoff_json("full-scenario-1", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, conv, "TERMINAL_CUSTOM_HOOK"),
        ),
        json!({})
    );

    let timer_path =
        env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
            p.extension().is_some_and(|e| e == "timer")
        });
    let svc_path = timer_path.with_extension("service");
    let timer = fs::read_to_string(&timer_path).unwrap();
    let svc = fs::read_to_string(&svc_path).unwrap();
    assert!(timer.contains("Persistent=true"));
    assert!(svc.contains("ExecStartPre=-"));
    assert!(svc.contains("notify"));
    assert!(svc.contains("run"));
    assert!(svc.contains("--handoff"));
    assert!(svc.contains("--repo"));
    assert!(svc.contains("--loop"));
    assert!(svc.contains("--schedule-systemd"));

    let nlog = env.wait_for_file_nonempty(&env.notify_log, Duration::from_secs(3));
    assert!(!nlog.trim().is_empty());
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier4_scenario2_manual_checkpoint_handoff_notify_timer_and_resume() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    let cp = env.control_json(&env.repo, "checkpoint");
    assert_eq!(cp["manual_checkpoint"], true);

    let pre = pre_invocation_payload(&env.repo, "conv-manual-e2e", "gemini-4-neon-medium");
    let hit0 = env.run_hook_json(Some("PreInvocation"), &pre);
    assert!(hit0["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());

    write_handoff(&env.repo, &valid_handoff_json("manual-e2e", false));
    assert_eq!(
        env.run_hook_json(
            Some("Stop"),
            &stop_payload(&env.repo, "conv-manual-e2e", "NO_TOOL_CALL"),
        ),
        json!({})
    );

    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(watcher.detach_and_wait().success());

    let resume = env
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
    assert!(resume.status.success());
    let rv: Value = serde_json::from_slice(&resume.stdout).unwrap();
    assert_eq!(rv["status"], "CHECKPOINTED");
    assert_eq!(rv["handoff"]["task_id"], "manual-e2e");
}

#[test]
fn tier4_scenario3_concurrent_multi_repo_red_green_unwatched_isolation() {
    let env = TestEnv::new();
    let repo_b = env.new_repo("repo_b");
    let repo_c = env.new_repo("repo_c_unwatched");

    let agy_red = write_exec_script(
        &env.bin_dir.join("agy-red.sh"),
        &format!("cat <<'JSON'\n{}\nJSON", red_usage_json()),
    );
    let agy_green = write_exec_script(
        &env.bin_dir.join("agy-green.sh"),
        &format!("cat <<'JSON'\n{}\nJSON", green_usage_json()),
    );
    let notify = env.write_mock_notify();

    let mut w_a = env.spawn_watcher(&env.repo, &agy_red, &notify, &["--poll-secs", "60"]);
    let mut w_b = env.spawn_watcher(&repo_b, &agy_green, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));
    env.wait_for_zone(&repo_b, "GREEN", Duration::from_secs(4));

    let out_a = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&env.repo, "c-a", "gemini-4-neon-medium"),
    );
    let out_b = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&repo_b, "c-b", "gemini-4-neon-medium"),
    );
    let out_c = env.run_hook_json(
        Some("PreInvocation"),
        &pre_invocation_payload(&repo_c, "c-c", "gemini-4-neon-medium"),
    );

    assert!(out_a.get("injectSteps").is_some());
    assert_eq!(out_b, json!({}));
    assert_eq!(out_c, json!({}));

    assert!(w_a.detach_and_wait().success());
    assert!(w_b.detach_and_wait().success());
}

#[test]
fn tier4_scenario4_attach_detach_reattach_lifecycle() {
    let env = TestEnv::new();
    env.set_quota_json(&yellow_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();

    let mut w1 = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    let payload = pre_invocation_payload(&env.repo, "c-life", "gemini-4-neon-medium");
    assert!(
        env.run_hook_json(Some("PreInvocation"), &payload)
            .get("injectSteps")
            .is_some()
    );

    assert!(w1.detach_and_wait().success());
    assert!(!w1.sock_path.exists());
    assert_eq!(
        env.run_hook_json(Some("PreInvocation"), &payload),
        json!({})
    );

    // Re-attach
    let mut w2 = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "YELLOW", Duration::from_secs(4));
    assert!(
        env.run_hook_json(Some("PreInvocation"), &payload)
            .get("injectSteps")
            .is_some()
    );
    assert!(w2.detach_and_wait().success());
}

#[test]
fn tier4_scenario5_latency_benchmarks_20_runs_unwatched_and_watched() {
    let env = TestEnv::new();
    let unwatched_repo = env.new_repo("bench_unwatched");
    let slow_agy = env.write_slow_mock_agy("2.0");
    let notify = env.write_mock_notify();

    // 1. Measure 40 consecutive unwatched-repo hook invocations (<10ms p95)
    let unwatched_payload =
        pre_invocation_payload(&unwatched_repo, "bench-u", "gemini-4-neon-medium");
    for _ in 0..2 {
        assert_eq!(
            env.run_hook_json(Some("PreInvocation"), &unwatched_payload),
            json!({})
        );
    }
    let mut unwatched_times = Vec::with_capacity(40);
    for _ in 0..40 {
        let start = Instant::now();
        let v = env.run_hook_json(Some("PreInvocation"), &unwatched_payload);
        let elapsed = start.elapsed();
        assert_eq!(v, json!({}));
        unwatched_times.push(elapsed);
    }
    unwatched_times.sort();
    let unwatched_p95 = unwatched_times[37];
    let unwatched_limit = if cfg!(debug_assertions) {
        Duration::from_millis(25)
    } else {
        Duration::from_millis(10)
    };
    assert!(
        unwatched_p95 < unwatched_limit,
        "unwatched hook p95 exceeded {unwatched_limit:?}: {unwatched_p95:?} (all={unwatched_times:?})"
    );

    // 2. Measure 40 consecutive watched-repo PreInvocation invocations (<15ms p95)
    let mut watcher = env.spawn_watcher(&env.repo, &slow_agy, &notify, &["--poll-secs", "60"]);
    let watched_warmup =
        pre_invocation_payload(&env.repo, "bench-w-warmup", "gemini-4-neon-medium");
    for _ in 0..2 {
        assert!(
            env.run_hook_json(Some("PreInvocation"), &watched_warmup)
                .is_object()
        );
    }
    let watched_payload = pre_invocation_payload(&env.repo, "bench-w", "gemini-4-neon-medium");
    let mut watched_times = Vec::with_capacity(40);
    for _ in 0..40 {
        let start = Instant::now();
        let v = env.run_hook_json(Some("PreInvocation"), &watched_payload);
        let elapsed = start.elapsed();
        assert!(v.is_object());
        watched_times.push(elapsed);
    }
    watched_times.sort();
    let watched_p95 = watched_times[37];
    let watched_limit = if cfg!(debug_assertions) {
        Duration::from_millis(35)
    } else {
        Duration::from_millis(15)
    };
    assert!(
        watched_p95 < watched_limit,
        "watched hook p95 exceeded {watched_limit:?}: {watched_p95:?} (all={watched_times:?})"
    );
    assert!(watcher.detach_and_wait().success());
}

#[cfg(target_os = "linux")]
#[test]
fn tier4_scenario6_install_ide_live_hook_uninstall_ide_roundtrip() {
    let env = TestEnv::new();
    let cfg = env.gemini_config_dir();
    fs::create_dir_all(&cfg).unwrap();
    fs::write(
        cfg.join("hooks.json"),
        json!({
            "user-custom": {
                "Stop": [{"type": "command", "command": "echo keep-me", "timeout": 10}]
            }
        })
        .to_string(),
    )
    .unwrap();

    assert!(
        env.base_cmd()
            .args(["install-ide", "--red-grace-turns", "1"])
            .status()
            .unwrap()
            .success()
    );
    let hooks: Value =
        serde_json::from_str(&fs::read_to_string(cfg.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(hooks["user-custom"]["Stop"][0]["command"], "echo keep-me");

    let pre_cmd = hooks["quotanap"]["PreInvocation"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    let ptu_cmd = hooks["quotanap"]["PostToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    let stop_cmd = hooks["quotanap"]["Stop"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();

    env.set_quota_json(&red_usage_json());
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(
        &env.repo,
        &agy,
        &notify,
        &["--poll-secs", "60", "--red-grace-turns", "1"],
    );
    env.wait_for_zone(&env.repo, "RED", Duration::from_secs(4));

    let run_shell_hook = |cmd_str: &str, payload: &str| -> Value {
        let mut child = std::process::Command::new("bash")
            .arg("-c")
            .arg(cmd_str)
            .env("HOME", &env.home)
            .env("XDG_RUNTIME_DIR", &env.xdg_runtime)
            .env("QUOTANAP_RUNTIME_DIR", &env.runtime_dir)
            .env_remove("QUOTANAP_MANAGED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(e) = child.stdin.as_mut().unwrap().write_all(payload.as_bytes()) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let pre_out = run_shell_hook(
        &pre_cmd,
        &pre_invocation_payload(&env.repo, "c-roundtrip", "gemini-4-neon-medium"),
    );
    assert!(pre_out.get("injectSteps").is_some());
    let ptu_out = run_shell_hook(
        &ptu_cmd,
        &post_tool_payload(&env.repo, "c-roundtrip", "edit_file", None),
    );
    assert_eq!(ptu_out, json!({}));
    let stop_out = run_shell_hook(
        &stop_cmd,
        &stop_payload(&env.repo, "c-roundtrip", "NO_TOOL_CALL"),
    );
    assert_eq!(stop_out, json!({}));

    let _ = env.wait_for_file_matching(&env.systemd_user_dir(), Duration::from_secs(4), |p| {
        p.extension().is_some_and(|e| e == "timer")
    });
    assert!(watcher.detach_and_wait().success());

    assert!(
        env.base_cmd()
            .arg("uninstall-ide")
            .status()
            .unwrap()
            .success()
    );
    let after: Value =
        serde_json::from_str(&fs::read_to_string(cfg.join("hooks.json")).unwrap()).unwrap();
    assert!(after.get("quotanap").is_none());
    assert_eq!(after["user-custom"]["Stop"][0]["command"], "echo keep-me");
}

#[test]
fn tier4_scenario7_pty_60x18_interactive_session_hotkeys_p_c_q() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let pre = pre_invocation_payload(&env.repo, "c-pty-full", "gemini-4-neon-medium");

    let driver = format!(
        r#"
assert wait_for_tui_ready()
assert wait_for_agy_calls(1)
os.write(master, b"p")
assert wait_for_agy_calls(2)
os.write(master, b"c")
wait_for_checkpoint_armed()
out = subprocess.check_output([{bin:?}, "hook", "--event", "PreInvocation"], input={pre:?}.encode(), env=proc_env)
driver_log.append(out.decode().strip())
os.write(master, b"q")
rc = wait_exit()
"#,
        bin = bin_path(),
        pre = pre,
    );
    let (rc, raw, dlog) = run_pty_session(&env, &env.repo, &agy, &notify, 60, 18, &driver);
    assert_eq!(rc, 0);
    assert!(raw.contains("\x1b[?1049h"));
    assert!(raw.contains("\x1b[?1049l"));
    let pre_json: Value = serde_json::from_str(dlog.trim()).unwrap();
    assert!(pre_json.get("injectSteps").is_some());
    assert!(env.agy_call_count() >= 2);
    assert!(!expected_socket_path(&env.runtime_dir, &env.repo).exists());
}

#[test]
fn tier2_f10_control_checkpoint_idempotent_emits_single_plain_event() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();
    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));

    // Repeated `checkpoint` control calls while armed emit only one [Checkpoint] event
    for _ in 0..3 {
        let resp = env.control_json(&env.repo, "checkpoint");
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["manual_checkpoint"], true);
    }

    // Trigger Stop to disarm, then re-arm once more
    write_handoff(&env.repo, &valid_handoff_json("ckpt-idem", true));
    let _ = env.run_hook_json(
        Some("Stop"),
        &stop_payload(&env.repo, "c-ckpt-idem", "NO_TOOL_CALL"),
    );
    let resp_after = env.control_json(&env.repo, "checkpoint");
    assert_eq!(resp_after["manual_checkpoint"], true);

    assert!(watcher.detach_and_wait().success());
    let stdout = watcher.stdout_text();
    assert_eq!(
        stdout.matches("[Checkpoint]").count(),
        2,
        "expected 1 [Checkpoint] before Stop + 1 after Stop:\n{stdout}"
    );
}

#[test]
fn tier2_f4_mock_agy_argv_never_passes_agent_or_system_prompt_append() {
    let env = TestEnv::new();
    let agy = env.write_dynamic_mock_agy();
    let notify = env.write_mock_notify();

    let mut watcher = env.spawn_watcher(&env.repo, &agy, &notify, &["--poll-secs", "60"]);
    env.wait_for_zone(&env.repo, "GREEN", Duration::from_secs(4));
    assert!(watcher.detach_and_wait().success());

    let handoff_path = env.repo.join(".quotanap/handoff.json");
    write_handoff(&env.repo, &valid_handoff_json("argv-check", false));
    let run_out = env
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
    assert!(
        run_out.status.success(),
        "quotanap run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    let logged_argv = fs::read_to_string(&env.agy_log).unwrap();
    assert!(
        logged_argv.contains("/usage"),
        "expected /usage poll argv in log:\n{logged_argv}"
    );
    assert!(
        logged_argv.contains("--output-format stream-json"),
        "expected stream-json run argv in log:\n{logged_argv}"
    );
    assert!(
        !logged_argv.contains("--agent"),
        "unexpected --agent flag in agy argv:\n{logged_argv}"
    );
    assert!(
        !logged_argv.contains("systemPrompt"),
        "unexpected systemPrompt in agy argv:\n{logged_argv}"
    );
}
