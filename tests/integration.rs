use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_quotanap")
}

fn init_temp_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .expect("git command failed");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    fs::write(dir.join("README.md"), "init\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "initial commit"]);
}

#[cfg(unix)]
fn write_exec_script(path: &Path, body: &str) -> std::path::PathBuf {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).unwrap();
    }
    let tmp_script = path.with_file_name(format!(
        ".{}.{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("sh"),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut f = fs::File::create(&tmp_script).unwrap();
        write!(f, "#!/usr/bin/env bash\nset -euo pipefail\n{body}\n").unwrap();
        f.sync_all().unwrap();
    }
    let mut perms = fs::metadata(&tmp_script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tmp_script, perms).unwrap();
    fs::rename(&tmp_script, path).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    path.to_path_buf()
}

#[cfg(unix)]
fn write_fake_agy(dir: &Path, body: &str) -> std::path::PathBuf {
    write_exec_script(&dir.join("fake-agy.sh"), body)
}

#[cfg(unix)]
#[test]
fn red_quota_preempts_cleanly_with_systemd_dry_run() {
    let tmp = TempDir::new().unwrap();
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.70,"reset_time":"2026-12-10T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.04,"reset_time":"2099-01-01T05:00:00Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},{"id":"3p-5h","name":"5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}
JSON
  exit 0
fi
exit 99
"#,
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "demo-1",
            "--goal",
            "Build parser",
            "--next-action",
            "Write lexer",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--schedule-systemd",
            "--wake-backend",
            "systemd",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "QUOTA_EXHAUSTED");
    assert_eq!(v["constraining_bucket"], "gemini-5h");
    assert_eq!(v["resume_at"], "2099-01-01T05:02:00Z");
    assert_eq!(v["scheduled_unit"], "quotanap-resume-demo-1.timer");
}

#[cfg(unix)]
#[test]
fn loop_mode_runs_multiple_slices_until_completed() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");
    let counter = tmp.path().join("counter.txt");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.60,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
  exit 0
fi

n=0
if [[ -f "{counter}" ]]; then
  n=$(cat "{counter}")
fi
n=$((n + 1))
echo "$n" > "{counter}"
echo "step $n" >> progress.txt

if [[ "$n" -lt 2 ]]; then
  cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"loop-demo","goal":"Finish 2 steps","current_phase":"step-1","completed_steps":["step 1"],"working_set":["progress.txt"],"next_action":"Run step 2","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
else
  cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"loop-demo","goal":"Finish 2 steps","current_phase":"done","completed_steps":["step 1","step 2"],"working_set":["progress.txt"],"next_action":"","blockers":[],"completed":true,"updated_at":"2026-12-05T02:01:00Z"}}
JSON
fi
echo '{{"event":"result","result":{{"conversation_id":"conv-loop","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
            counter = counter.display(),
            handoff = handoff.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "loop-demo",
            "--goal",
            "Finish 2 steps",
            "--next-action",
            "Run step 1",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--loop",
            "--cooldown-secs",
            "0",
            "--max-slices",
            "5",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "COMPLETED");
    assert_eq!(v["handoff"]["completed_steps"].as_array().unwrap().len(), 2);
}

#[cfg(unix)]
#[test]
fn happy_path_creates_wip_branch_and_commits_checkpoint() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.60,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
  exit 0
fi

echo "hello world" > feature.txt
cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"feat-42","goal":"Ship feature","current_phase":"phase-2","completed_steps":["created feature.txt"],"working_set":["feature.txt"],"next_action":"Add tests","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
echo '{{"event":"result","result":{{"conversation_id":"conv-abc","status":"SUCCESS","num_turns":2,"usage":{{"input_tokens":100,"output_tokens":50,"thinking_tokens":0,"cache_read_tokens":20,"total_tokens":170}}}}}}'
"#,
            handoff = handoff.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "feat-42",
            "--goal",
            "Ship feature",
            "--next-action",
            "Create feature.txt",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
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
    assert_eq!(v["handoff"]["conversation_id"], "conv-abc");
    assert_eq!(v["usage"]["total_tokens"], 170);
    assert!(v["handoff"]["last_commit_sha"].as_str().is_some());

    // Verify branch switched away from main to wip/quotanap-feat-42
    let branch_out = Command::new("git")
        .current_dir(tmp.path())
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&branch_out.stdout).trim(),
        "wip/quotanap-feat-42"
    );
}

#[cfg(unix)]
#[test]
fn circuit_breaker_trips_on_three_consecutive_errors_and_stashes() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.60,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
  exit 0
fi

echo "partial broken edit" > broken.txt
echo '{"event":"tool_result","is_error":true}'
echo '{"event":"tool_result","is_error":true}'
echo '{"event":"tool_result","is_error":true}'
sleep 30
"#,
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "loop-9",
            "--goal",
            "Fix bug",
            "--next-action",
            "Run tests",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--max-consecutive-errors",
            "3",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "CIRCUIT_TRIPPED");
    assert!(v["stash_ref"].as_str().is_some());
    assert!(
        !tmp.path().join("broken.txt").exists(),
        "broken.txt should be stashed"
    );
}

#[cfg(unix)]
const GREEN_USAGE_JSON: &str = r#"{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.60,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}"#;

#[cfg(unix)]
fn git_status_porcelain(repo: &Path) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["status", "--porcelain"])
        .output()
        .expect("git status failed");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(unix)]
#[test]
fn relative_handoff_resolved_when_repo_is_different_directory() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    init_temp_git_repo(dir_b.path());
    let expected_handoff = fs::canonicalize(dir_a.path()).unwrap().join("handoff.json");

    let fake_agy = write_fake_agy(
        dir_a.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

extracted=$(printf '%s' "$*" | grep -oE '/[^[:space:]"'\''`]+handoff\.json' | head -n1)
if [[ -z "$extracted" ]]; then
  echo "could not find absolute handoff path in prompt" >&2
  exit 88
fi
echo "work" > work.txt
cat <<'JSON' > "$extracted"
{{"version":1,"task_id":"rel-1","goal":"Relative path","current_phase":"phase-2","completed_steps":["wrote work.txt"],"working_set":["work.txt"],"next_action":"Finish","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
echo '{{"event":"result","result":{{"conversation_id":"conv-rel","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#
        ),
    );

    let init = Command::new(bin_path())
        .current_dir(dir_a.path())
        .args([
            "init",
            "--handoff",
            "handoff.json",
            "--task-id",
            "rel-1",
            "--goal",
            "Relative path",
            "--next-action",
            "Start",
        ])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let out = Command::new(bin_path())
        .current_dir(dir_a.path())
        .args([
            "run",
            "--handoff",
            "handoff.json",
            "--repo",
            dir_b.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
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
    assert_eq!(v["handoff"]["current_phase"], "phase-2");

    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(&expected_handoff).unwrap()).unwrap();
    assert_eq!(on_disk["current_phase"], "phase-2");
}

#[test]
fn max_slices_zero_is_rejected_with_failed_json() {
    let tmp = TempDir::new().unwrap();
    let handoff = tmp.path().join("handoff.json");

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "zero-slices",
            "--goal",
            "Validate args",
            "--next-action",
            "None",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            "/nonexistent/agy",
            "--max-slices",
            "0",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "FAILED");
}

#[test]
fn invalid_red_greater_than_yellow_is_rejected_with_failed_json() {
    let tmp = TempDir::new().unwrap();
    let handoff = tmp.path().join("handoff.json");

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "bad-thresholds",
            "--goal",
            "Validate thresholds",
            "--next-action",
            "None",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            "/nonexistent/agy",
            "--red",
            "0.30",
            "--yellow",
            "0.20",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "FAILED");
}

#[cfg(unix)]
#[test]
fn max_turn_tokens_circuit_breaker_trips() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

echo '{{"event":"result","result":{{"conversation_id":"conv-tok","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":150,"output_tokens":100,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":250}}}}}}'
exec sleep 30
"#
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "tok-limit",
            "--goal",
            "Test token limit",
            "--next-action",
            "Run",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let start = std::time::Instant::now();
    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--max-turn-tokens",
            "100",
        ])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "token circuit breaker took too long: {elapsed:?}"
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "CIRCUIT_TRIPPED");
}

#[cfg(unix)]
#[test]
fn turn_timeout_circuit_breaker_trips() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

exec sleep 30
"#
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "timeout-1",
            "--goal",
            "Test timeout",
            "--next-action",
            "Run",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let start = std::time::Instant::now();
    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--turn-timeout-secs",
            "1",
        ])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "turn timeout took too long: {elapsed:?}"
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "CIRCUIT_TRIPPED");
}

#[cfg(unix)]
#[test]
fn sigint_to_sigkill_escalation_on_stubborn_worker() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

trap '' INT
echo '{{"event":"tool_result","is_error":true}}'
echo '{{"event":"tool_result","is_error":true}}'
echo '{{"event":"tool_result","is_error":true}}'
exec sleep 30
"#
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "sigkill-1",
            "--goal",
            "Test SIGKILL escalation",
            "--next-action",
            "Run",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let start = std::time::Instant::now();
    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--max-consecutive-errors",
            "3",
        ])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "SIGKILL escalation took too long: {elapsed:?}"
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "CIRCUIT_TRIPPED");
}

#[cfg(unix)]
#[test]
fn consecutive_error_streak_resets_on_tool_success() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

echo '{{"event":"tool_result","is_error":true}}'
echo '{{"event":"tool_result","is_error":true}}'
echo '{{"event":"tool_result","is_error":false}}'
echo '{{"event":"tool_result","is_error":true}}'
echo '{{"event":"tool_result","is_error":true}}'
echo "ok" > ok.txt
cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"streak-reset","goal":"Reset streak","current_phase":"phase-2","completed_steps":["recovered"],"working_set":["ok.txt"],"next_action":"Done soon","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
echo '{{"event":"result","result":{{"conversation_id":"conv-streak","status":"SUCCESS","num_turns":2,"usage":{{"input_tokens":20,"output_tokens":10,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":30}}}}}}'
"#,
            handoff = handoff.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "streak-reset",
            "--goal",
            "Reset streak",
            "--next-action",
            "Run",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--max-consecutive-errors",
            "3",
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
}

#[cfg(unix)]
#[test]
fn yellow_zone_prompt_constraint_end_to_end() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.15,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
  exit 0
fi

if [[ "$*" != *"YELLOW ZONE"* ]]; then
  echo "expected YELLOW ZONE in prompt" >&2
  exit 77
fi
echo "yellow" > yellow.txt
cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"yellow-1","goal":"Yellow zone","current_phase":"phase-2","completed_steps":["small step"],"working_set":["yellow.txt"],"next_action":"Finish","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
echo '{{"event":"result","result":{{"conversation_id":"conv-yellow","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
            handoff = handoff.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "yellow-1",
            "--goal",
            "Yellow zone",
            "--next-action",
            "Do small step",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--yellow",
            "0.20",
            "--red",
            "0.10",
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
}

#[cfg(unix)]
#[test]
fn corrupt_worker_handoff_is_recovered_with_blocker() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

printf '{{corrupt json' > "{handoff}"
echo '{{"event":"result","result":{{"conversation_id":"conv-corrupt","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
            handoff = handoff.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "corrupt-1",
            "--goal",
            "Preserve previous state",
            "--next-action",
            "Keep going",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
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
    assert_eq!(v["handoff"]["goal"], "Preserve previous state");
    assert_eq!(v["handoff"]["next_action"], "Keep going");
    assert!(
        !v["handoff"]["blockers"].as_array().unwrap().is_empty(),
        "expected blocker appended on corrupt handoff recovery"
    );

    let on_disk: Value = serde_json::from_str(&fs::read_to_string(&handoff).unwrap()).unwrap();
    assert_eq!(on_disk["goal"], "Preserve previous state");
}

#[cfg(unix)]
#[test]
fn nonzero_worker_exit_emits_failed_with_exit_code() {
    let tmp = TempDir::new().unwrap();
    init_temp_git_repo(tmp.path());
    let handoff = tmp.path().join("handoff.json");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

exit 42
"#
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "exit-42",
            "--goal",
            "Handle worker crash",
            "--next-action",
            "Run",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "FAILED");
    assert_eq!(v["exit_code"], 42);
}

#[cfg(unix)]
#[test]
fn double_check_conservative_merge_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let handoff = tmp.path().join("handoff.json");
    let poll_counter = tmp.path().join("poll_count.txt");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  n=0
  if [[ -f "{poll_counter}" ]]; then
    n=$(cat "{poll_counter}")
  fi
  n=$((n + 1))
  echo "$n" > "{poll_counter}"
  if [[ "$n" -eq 1 ]]; then
    cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.50,"reset_time":"2099-01-01T01:00:00Z"}}]}}]}}}}}}
JSON
  else
    cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.04,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
  fi
  exit 0
fi
exit 99
"#,
            poll_counter = poll_counter.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "dbl-1",
            "--goal",
            "Double check quota",
            "--next-action",
            "Run",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--double-check",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "QUOTA_EXHAUSTED");
    assert_eq!(v["resume_at"], "2099-01-01T05:02:00Z");
}

#[cfg(unix)]
#[test]
fn unborn_head_git_repo_switches_branch_and_commits_cleanly() {
    let tmp = TempDir::new().unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        let status = Command::new("git")
            .current_dir(tmp.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let handoff = tmp.path().join("handoff.json");
    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

echo "first file" > first.txt
cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"unborn-1","goal":"First commit","current_phase":"phase-1","completed_steps":["created first.txt"],"working_set":["first.txt"],"next_action":"Second commit","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
echo '{{"event":"result","result":{{"conversation_id":"conv-unborn","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
            handoff = handoff.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "unborn-1",
            "--goal",
            "First commit",
            "--next-action",
            "Create first.txt",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            tmp.path().to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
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
    assert!(v["handoff"]["last_commit_sha"].as_str().is_some());

    let branch = Command::new("git")
        .current_dir(tmp.path())
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&branch.stdout).trim(),
        "wip/quotanap-unborn-1"
    );

    let count = Command::new("git")
        .current_dir(tmp.path())
        .args(["rev-list", "--count", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "1");
}

#[cfg(unix)]
#[test]
fn last_commit_sha_and_clean_tree_invariant_inside_and_outside_repo() {
    // Case A: handoff.json inside --repo
    {
        let repo_dir = TempDir::new().unwrap();
        init_temp_git_repo(repo_dir.path());
        let handoff = repo_dir.path().join("handoff.json");

        let fake_agy = write_fake_agy(
            repo_dir.path(),
            &format!(
                r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

echo "inside" > inside.txt
cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"clean-in","goal":"Clean inside","current_phase":"phase-2","completed_steps":["wrote inside.txt"],"working_set":["inside.txt"],"next_action":"Done","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
echo '{{"event":"result","result":{{"conversation_id":"conv-in","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
                handoff = handoff.display()
            ),
        );

        let init = Command::new(bin_path())
            .args([
                "init",
                "--handoff",
                handoff.to_str().unwrap(),
                "--task-id",
                "clean-in",
                "--goal",
                "Clean inside",
                "--next-action",
                "Write inside.txt",
            ])
            .output()
            .unwrap();
        assert!(init.status.success());

        let out = Command::new(bin_path())
            .args([
                "run",
                "--handoff",
                handoff.to_str().unwrap(),
                "--repo",
                repo_dir.path().to_str().unwrap(),
                "--agy-bin",
                fake_agy.to_str().unwrap(),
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
        assert!(v["handoff"]["last_commit_sha"].as_str().is_some());
        assert!(
            git_status_porcelain(repo_dir.path()).trim().is_empty(),
            "repo working tree must be clean when handoff is inside repo"
        );
    }

    // Case B: handoff.json outside --repo
    {
        let repo_dir = TempDir::new().unwrap();
        let state_dir = TempDir::new().unwrap();
        init_temp_git_repo(repo_dir.path());
        let handoff = state_dir.path().join("handoff.json");

        let fake_agy = write_fake_agy(
            state_dir.path(),
            &format!(
                r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi

echo "outside" > outside.txt
cat <<'JSON' > "{handoff}"
{{"version":1,"task_id":"clean-out","goal":"Clean outside","current_phase":"phase-2","completed_steps":["wrote outside.txt"],"working_set":["outside.txt"],"next_action":"Done","blockers":[],"completed":false,"updated_at":"2026-12-05T02:00:00Z"}}
JSON
echo '{{"event":"result","result":{{"conversation_id":"conv-out","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
                handoff = handoff.display()
            ),
        );

        let init = Command::new(bin_path())
            .args([
                "init",
                "--handoff",
                handoff.to_str().unwrap(),
                "--task-id",
                "clean-out",
                "--goal",
                "Clean outside",
                "--next-action",
                "Write outside.txt",
            ])
            .output()
            .unwrap();
        assert!(init.status.success());

        let out = Command::new(bin_path())
            .args([
                "run",
                "--handoff",
                handoff.to_str().unwrap(),
                "--repo",
                repo_dir.path().to_str().unwrap(),
                "--agy-bin",
                fake_agy.to_str().unwrap(),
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
        let stdout_sha = v["handoff"]["last_commit_sha"].as_str();
        assert!(stdout_sha.is_some());

        let disk_v: Value = serde_json::from_str(&fs::read_to_string(&handoff).unwrap()).unwrap();
        assert_eq!(disk_v["last_commit_sha"].as_str(), stdout_sha);
        assert!(
            git_status_porcelain(repo_dir.path()).trim().is_empty(),
            "repo working tree must be clean when handoff is outside repo"
        );
    }
}

#[cfg(unix)]
#[test]
fn zero_flag_prompt_creates_handoff_and_schedules_on_red() {
    let tmp = TempDir::new().unwrap();
    let fake_agy = write_fake_agy(
        tmp.path(),
        r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.70,"reset_time":"2026-12-10T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.04,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
  exit 0
fi
exit 99
"#,
    );

    let out = Command::new(bin_path())
        .current_dir(tmp.path())
        .args([
            "Refactor parser cleanly",
            "--dry-run",
            "--agy-bin",
            fake_agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(tmp.path().join(".quotanap/handoff.json").exists());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "QUOTA_EXHAUSTED");
    let expected_unit = if cfg!(target_os = "macos") {
        "com.quotanap.resume.refactor-parser-cleanly.plist"
    } else if cfg!(target_os = "windows") {
        r"quotanap\quotanap-resume-refactor-parser-cleanly"
    } else {
        "quotanap-resume-refactor-parser-cleanly.timer"
    };
    assert_eq!(v["scheduled_unit"], expected_unit);
}

#[cfg(unix)]
#[test]
fn bare_quotanap_resumes_existing_handoff() {
    let tmp = TempDir::new().unwrap();
    let handoff = tmp.path().join(".quotanap/handoff.json");
    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi
exit 99
"#
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "resume-me",
            "--goal",
            "Finish task",
            "--next-action",
            "Step 2",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .current_dir(tmp.path())
        .args([
            "--resume",
            "--dry-run",
            "--agy-bin",
            fake_agy.to_str().unwrap(),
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
    assert_eq!(v["handoff"]["task_id"], "resume-me");
}

#[cfg(unix)]
#[test]
fn dir_flag_targets_external_repo_for_start_and_resume() {
    let caller_dir = TempDir::new().unwrap();
    let target_dir = TempDir::new().unwrap();
    let fake_agy = write_fake_agy(
        caller_dir.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{GREEN_USAGE_JSON}
JSON
  exit 0
fi
exit 99
"#
        ),
    );

    let start = Command::new(bin_path())
        .current_dir(caller_dir.path())
        .args([
            "Ship IDE feature",
            "-d",
            target_dir.path().to_str().unwrap(),
            "--dry-run",
            "--agy-bin",
            fake_agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        start.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(target_dir.path().join(".quotanap/handoff.json").exists());
    assert!(!caller_dir.path().join(".quotanap/handoff.json").exists());

    let resume = Command::new(bin_path())
        .current_dir(caller_dir.path())
        .args([
            "--resume",
            "-d",
            target_dir.path().to_str().unwrap(),
            "--dry-run",
            "--agy-bin",
            fake_agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        resume.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&resume.stderr)
    );
    let v: Value = serde_json::from_slice(&resume.stdout).unwrap();
    assert_eq!(v["status"], "CHECKPOINTED");
    assert_eq!(v["handoff"]["task_id"], "ship-ide-feature");
}

fn invoke_hook_cli(
    runtime_dir: &Path,
    extra_args: &[&str],
    stdin_payload: &str,
    managed_env: Option<&str>,
) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;

    let mut cmd = Command::new(bin_path());
    cmd.arg("hook")
        .args(extra_args)
        .env("QUOTANAP_RUNTIME_DIR", runtime_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match managed_env {
        Some(v) => {
            cmd.env("QUOTANAP_MANAGED", v);
        }
        None => {
            cmd.env_remove("QUOTANAP_MANAGED");
        }
    }
    let mut child = cmd.spawn().unwrap();
    if let Err(e) = child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdin_payload.as_bytes())
    {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}

#[test]
fn hook_subcommand_respects_managed_env_and_hard_stops_after_grace() {
    use quotanap::hook::{inject_system_message, terminate_hook_response};
    use quotanap::ipc::{HookEventKind, IpcRequest, LocalIpcListener, watch_socket_path};
    use std::io::{BufRead, BufReader, Write};
    use std::thread;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    fs::create_dir_all(&rt_dir).unwrap();
    let repo = tmp.path().join("demo-repo");
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);

    let sock_path = watch_socket_path(&rt_dir, &repo);
    let listener = LocalIpcListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let responses = [
            inject_system_message("RED zone: checkpoint to .quotanap/handoff.json"),
            serde_json::json!({}),
            terminate_hook_response("Hard-stopped session after grace window"),
        ];
        for resp in responses {
            let mut stream = listener.accept().unwrap();
            let mut line = String::new();
            let mut reader = BufReader::new(&stream);
            reader.read_line(&mut line).unwrap();
            let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
            assert!(matches!(
                req,
                IpcRequest::Hook {
                    event: HookEventKind::PreInvocation,
                    ..
                }
            ));
            let body = format!("{}\n", serde_json::to_string(&resp).unwrap());
            stream.write_all(body.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    let payload = serde_json::json!({
        "conversationId": "ide-conv-1",
        "cwd": repo.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium",
        "invocationNum": 1,
        "hookEventName": "PreInvocation"
    })
    .to_string();

    // Managed subprocess must be a strict no-op without touching the socket
    let managed_out = invoke_hook_cli(&rt_dir, &["--red-grace-turns", "1"], &payload, Some("1"));
    assert!(managed_out.status.success());
    let managed_json: Value = serde_json::from_slice(&managed_out.stdout).unwrap();
    assert_eq!(managed_json, serde_json::json!({}));

    // Hit 0: soft checkpoint instruction from watcher IPC
    let out1 = invoke_hook_cli(&rt_dir, &["--red-grace-turns", "1"], &payload, None);
    assert!(out1.status.success());
    let first: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert!(first.get("injectSteps").is_some());
    assert!(first.get("terminationBehavior").is_none());

    // Hit 1: grace turn
    let out2 = invoke_hook_cli(&rt_dir, &["--red-grace-turns", "1"], &payload, None);
    assert!(out2.status.success());
    let second: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(second, serde_json::json!({}));

    // Hit 2: hard terminate backstop
    let out3 = invoke_hook_cli(&rt_dir, &["--red-grace-turns", "1"], &payload, None);
    assert!(out3.status.success());
    let third: Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(third["terminationBehavior"], "terminate");
    assert_eq!(
        third["injectSteps"][0]["errorMessage"]["userMessage"],
        "Hard-stopped session after grace window"
    );

    server.join().unwrap();
}

#[test]
fn hook_unwatched_repo_returns_empty_json_exit_zero() {
    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("empty-rt");
    fs::create_dir_all(&rt_dir).unwrap();
    let unwatched_repo = tmp.path().join("unwatched");
    fs::create_dir_all(&unwatched_repo).unwrap();
    init_temp_git_repo(&unwatched_repo);

    let payload = serde_json::json!({
        "conversationId": "conv-unwatched",
        "cwd": unwatched_repo.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium"
    })
    .to_string();

    let out = invoke_hook_cli(&rt_dir, &[], &payload, None);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v, serde_json::json!({}));
}

#[test]
fn hook_matches_workspace_paths_when_cwd_is_absent() {
    use quotanap::hook::inject_system_message;
    use quotanap::ipc::{HookEventKind, IpcRequest, LocalIpcListener, watch_socket_path};
    use std::io::{BufRead, BufReader, Write};
    use std::thread;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    fs::create_dir_all(&rt_dir).unwrap();
    let repo = tmp.path().join("ide-repo");
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);
    let subdir = repo.join("packages").join("app");
    fs::create_dir_all(&subdir).unwrap();

    let sock_path = watch_socket_path(&rt_dir, &repo);
    let listener = LocalIpcListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let mut stream = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
        match req {
            IpcRequest::Hook { event, payload } => {
                assert_eq!(event, HookEventKind::PreInvocation);
                assert_eq!(payload["conversationId"], "ide-ls-conv");
            }
            other => panic!("unexpected request: {other:?}"),
        }
        let resp = inject_system_message("yellow from workspacePaths");
        stream
            .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
            .unwrap();
        stream.flush().unwrap();
    });

    // Simulate Antigravity IDE language_server 2.19.1: no cwd, no hookEventName, only workspacePaths
    let payload = serde_json::json!({
        "conversationId": "ide-ls-conv",
        "workspacePaths": [subdir.to_str().unwrap()],
        "modelName": "gemini-4-neon-medium",
        "invocationNum": 2
    })
    .to_string();

    let out = invoke_hook_cli(&rt_dir, &[], &payload, None);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v["injectSteps"][0]["systemMessage"]["systemMessage"],
        "yellow from workspacePaths"
    );

    server.join().unwrap();
}

#[test]
fn hook_git_bounded_isolation_matches_subdir_and_skips_sibling_and_nested_git() {
    use quotanap::hook::inject_system_message;
    use quotanap::ipc::{LocalIpcListener, watch_socket_path};
    use std::io::{BufRead, BufReader, Write};
    use std::thread;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    fs::create_dir_all(&rt_dir).unwrap();

    let watched = tmp.path().join("watched");
    fs::create_dir_all(&watched).unwrap();
    init_temp_git_repo(&watched);
    let watched_sub = watched.join("src").join("mod");
    fs::create_dir_all(&watched_sub).unwrap();

    let sibling = tmp.path().join("sibling");
    fs::create_dir_all(&sibling).unwrap();
    init_temp_git_repo(&sibling);

    let nested_git = watched.join("vendor").join("nested");
    fs::create_dir_all(&nested_git).unwrap();
    init_temp_git_repo(&nested_git);
    let nested_sub = nested_git.join("inner");
    fs::create_dir_all(&nested_sub).unwrap();

    let sock_path = watch_socket_path(&rt_dir, &watched);
    let listener = LocalIpcListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        // Expect exactly ONE connection (only watched_sub should connect)
        let mut stream = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let resp = inject_system_message("matched watched subdir");
        stream
            .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
            .unwrap();
        stream.flush().unwrap();
    });

    // Sibling repo must receive {}
    let sibling_payload = serde_json::json!({"cwd": sibling.to_str().unwrap()}).to_string();
    let sib_out = invoke_hook_cli(&rt_dir, &[], &sibling_payload, None);
    assert!(sib_out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&sib_out.stdout).unwrap(),
        serde_json::json!({})
    );

    // Nested git repo inside watched repo must stop at its own .git and receive {}
    let nested_payload = serde_json::json!({"cwd": nested_sub.to_str().unwrap()}).to_string();
    let nested_out = invoke_hook_cli(&rt_dir, &[], &nested_payload, None);
    assert!(nested_out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&nested_out.stdout).unwrap(),
        serde_json::json!({})
    );

    // Subdirectory inside watched repo must walk up and match watched repo socket
    let sub_payload = serde_json::json!({"cwd": watched_sub.to_str().unwrap()}).to_string();
    let sub_out = invoke_hook_cli(&rt_dir, &[], &sub_payload, None);
    assert!(sub_out.status.success());
    let sub_val: Value = serde_json::from_slice(&sub_out.stdout).unwrap();
    assert_eq!(
        sub_val["injectSteps"][0]["systemMessage"]["systemMessage"],
        "matched watched subdir"
    );

    server.join().unwrap();
}

#[test]
fn hook_forwards_post_tool_use_post_invocation_and_stop_over_ipc() {
    use quotanap::ipc::{HookEventKind, IpcRequest, LocalIpcListener, watch_socket_path};
    use std::io::{BufRead, BufReader, Write};
    use std::thread;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    fs::create_dir_all(&rt_dir).unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);

    let sock_path = watch_socket_path(&rt_dir, &repo);
    let listener = LocalIpcListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let mut received = Vec::new();
        for _ in 0..3 {
            let mut stream = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
            received.push(req);
            stream.write_all(b"{}\n").unwrap();
            stream.flush().unwrap();
        }
        received
    });

    // 1. Explicit --event PostToolUse
    let post_tool_payload = serde_json::json!({
        "conversationId": "c-events",
        "cwd": repo.to_str().unwrap(),
        "stepIdx": 5,
        "toolCall": {"name": "read_file", "args": {"path": "src/main.rs"}},
        "result": {"ok": true}
    })
    .to_string();
    let out1 = invoke_hook_cli(
        &rt_dir,
        &["--event", "PostToolUse"],
        &post_tool_payload,
        None,
    );
    assert!(out1.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out1.stdout).unwrap(),
        serde_json::json!({})
    );

    // 2. Explicit --event PostInvocation
    let post_inv_payload = serde_json::json!({
        "conversationId": "c-events",
        "cwd": repo.to_str().unwrap(),
        "invocationNum": 3
    })
    .to_string();
    let out2 = invoke_hook_cli(
        &rt_dir,
        &["--event", "PostInvocation"],
        &post_inv_payload,
        None,
    );
    assert!(out2.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out2.stdout).unwrap(),
        serde_json::json!({})
    );

    // 3. Inferred Stop from payload shape (no --event, no hookEventName)
    let stop_payload = serde_json::json!({
        "conversationId": "c-events",
        "cwd": repo.to_str().unwrap(),
        "executionNum": 1,
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    })
    .to_string();
    let out3 = invoke_hook_cli(&rt_dir, &[], &stop_payload, None);
    assert!(out3.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out3.stdout).unwrap(),
        serde_json::json!({})
    );

    let events = server.join().unwrap();
    assert_eq!(events.len(), 3);
    assert!(matches!(
        &events[0],
        IpcRequest::Hook { event: HookEventKind::PostToolUse, payload }
        if payload["toolCall"]["name"] == "read_file" && payload["stepIdx"] == 5
    ));
    assert!(matches!(
        &events[1],
        IpcRequest::Hook { event: HookEventKind::PostInvocation, payload }
        if payload["invocationNum"] == 3
    ));
    assert!(matches!(
        &events[2],
        IpcRequest::Hook { event: HookEventKind::Stop, payload }
        if payload["terminationReason"] == "NO_TOOL_CALL" && payload["fullyIdle"] == true
    ));
}

#[test]
fn hook_fails_open_on_econnrefused_timeout_and_malformed_stdin() {
    use quotanap::ipc::{LocalIpcListener, watch_socket_path};
    use std::thread;
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    fs::create_dir_all(&rt_dir).unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);
    let sock_path = watch_socket_path(&rt_dir, &repo);

    // 1. Malformed stdin JSON -> {} exit 0
    let bad_out = invoke_hook_cli(&rt_dir, &[], "{not valid json", None);
    assert!(bad_out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&bad_out.stdout).unwrap(),
        serde_json::json!({})
    );

    let valid_payload = serde_json::json!({
        "conversationId": "c-fail-open",
        "cwd": repo.to_str().unwrap()
    })
    .to_string();

    // 2. Stale socket (ECONNREFUSED) -> {} exit 0
    {
        let mut dead = LocalIpcListener::bind(&sock_path).unwrap();
        dead.do_not_reclaim_on_drop();
    }
    assert!(sock_path.exists());
    let refused_out = invoke_hook_cli(&rt_dir, &[], &valid_payload, None);
    assert!(refused_out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&refused_out.stdout).unwrap(),
        serde_json::json!({})
    );
    let _ = fs::remove_file(&sock_path);

    // 3. Stalled server (read timeout > 200ms) -> {} exit 0
    let listener = LocalIpcListener::bind(&sock_path).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let _stream = listener.accept().unwrap();
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });
    let timeout_out = invoke_hook_cli(&rt_dir, &[], &valid_payload, None);
    assert!(timeout_out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&timeout_out.stdout).unwrap(),
        serde_json::json!({})
    );
    let _ = done_tx.send(());
    server.join().unwrap();
}

#[test]
fn install_ide_and_uninstall_ide_cli_preserve_unrelated_hooks() {
    let tmp = TempDir::new().unwrap();
    let fake_home = tmp.path().join("home");
    let cfg_dir = fake_home.join(".gemini").join("config");
    fs::create_dir_all(&cfg_dir).unwrap();
    let hooks_path = cfg_dir.join("hooks.json");
    fs::write(
        &hooks_path,
        r#"{"custom-plugin":{"Stop":[{"type":"command","command":"echo custom","timeout":5}]}}"#,
    )
    .unwrap();

    let install = Command::new(bin_path())
        .env("HOME", &fake_home)
        .args(["install-ide", "--red-grace-turns", "3"])
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    let hooks_val: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert_eq!(
        hooks_val["custom-plugin"]["Stop"][0]["command"],
        "echo custom"
    );
    let q = &hooks_val["quotanap"];
    assert!(
        q["PreInvocation"][0]["command"]
            .as_str()
            .unwrap()
            .contains("hook --event PreInvocation --red-grace-turns 3")
    );
    assert_eq!(q["PostToolUse"][0]["matcher"], "*");
    assert!(
        q["PostToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("hook --event PostToolUse --red-grace-turns 3")
    );
    assert!(
        q["PostInvocation"][0]["command"]
            .as_str()
            .unwrap()
            .contains("hook --event PostInvocation --red-grace-turns 3")
    );
    assert!(
        q["Stop"][0]["command"]
            .as_str()
            .unwrap()
            .contains("hook --event Stop --red-grace-turns 3")
    );
    assert!(
        cfg_dir
            .join("skills")
            .join("quotanap")
            .join("SKILL.md")
            .exists()
    );

    let uninstall = Command::new(bin_path())
        .env("HOME", &fake_home)
        .args(["uninstall-ide"])
        .output()
        .unwrap();
    assert!(
        uninstall.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&uninstall.stderr)
    );

    let after: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert_eq!(after["custom-plugin"]["Stop"][0]["command"], "echo custom");
    assert!(after.get("quotanap").is_none());
    assert!(
        cfg_dir
            .join("skills")
            .join("quotanap")
            .symlink_metadata()
            .is_err()
    );
}

#[cfg(unix)]
struct ChildGuard(std::process::Child);

#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
fn wait_for_watcher_zone(
    rt_dir: &Path,
    repo: &Path,
    expected_zone: Option<&str>,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let out = Command::new(bin_path())
            .args([
                "control",
                "-d",
                repo.to_str().unwrap(),
                "--runtime-dir",
                rt_dir.to_str().unwrap(),
                "status",
            ])
            .output()
            .unwrap();
        if out.status.success()
            && let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
            && v["ok"] == true
        {
            match expected_zone {
                None => return v,
                Some(z) if v["zone"].as_str() == Some(z) => return v,
                Some(_) => {}
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for watcher at {} (expected_zone={expected_zone:?})",
            repo.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(unix)]
#[test]
fn watch_serves_20_pre_invocation_hooks_under_15ms_p95_and_isolates_unwatched_repo() {
    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    fs::create_dir_all(&rt_dir).unwrap();

    let repo_a = tmp.path().join("repo-watched-red");
    let repo_b = tmp.path().join("repo-unwatched");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    init_temp_git_repo(&repo_a);
    init_temp_git_repo(&repo_b);

    let agy_calls = tmp.path().join("agy-calls.log");
    let mock_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
echo "poll" >> "{log}"
sleep 0.3
cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.70,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.04,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
"#,
            log = agy_calls.display()
        ),
    );

    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();

    let child = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "watch",
            "-d",
            repo_a.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--plain",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut watcher = ChildGuard(child);

    let status = wait_for_watcher_zone(&rt_dir, &repo_a, Some("RED"));
    assert_eq!(status["zone"], "RED");

    let warmup_payload = serde_json::json!({
        "conversationId": "conv-perf-warmup",
        "cwd": repo_a.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium",
        "hookEventName": "PreInvocation"
    })
    .to_string();
    for _ in 0..2 {
        let out = invoke_hook_cli(
            &rt_dir,
            &["--event", "PreInvocation"],
            &warmup_payload,
            None,
        );
        assert!(out.status.success());
    }

    let watched_payload = serde_json::json!({
        "conversationId": "conv-perf",
        "cwd": repo_a.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium",
        "hookEventName": "PreInvocation"
    })
    .to_string();

    let mut latencies_ms = Vec::with_capacity(40);
    for i in 0..40 {
        let start = std::time::Instant::now();
        let out = invoke_hook_cli(
            &rt_dir,
            &["--event", "PreInvocation"],
            &watched_payload,
            None,
        );
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert!(out.status.success());
        let resp: Value = serde_json::from_slice(&out.stdout).unwrap();
        if i == 0 {
            assert!(resp.get("injectSteps").is_some());
        } else if i <= 2 {
            assert_eq!(resp, serde_json::json!({}));
        } else {
            assert_eq!(resp["terminationBehavior"], "terminate");
        }
        latencies_ms.push(elapsed_ms);
    }

    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_ms = latencies_ms[37];
    let limit_ms = if cfg!(debug_assertions) { 35.0 } else { 15.0 };
    assert!(
        p95_ms < limit_ms,
        "watched PreInvocation p95={p95_ms:.2}ms exceeded {limit_ms:.1}ms (all={latencies_ms:?})"
    );

    // Unwatched repo_b must receive {} even while repo_a is watched in RED
    let unwatched_payload = serde_json::json!({
        "conversationId": "conv-unwatched",
        "cwd": repo_b.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium"
    })
    .to_string();
    let out_b = invoke_hook_cli(
        &rt_dir,
        &["--event", "PreInvocation"],
        &unwatched_payload,
        None,
    );
    assert!(out_b.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out_b.stdout).unwrap(),
        serde_json::json!({})
    );

    // Confirm agy was only polled in background (never 20 times for 20 hooks)
    let call_count = fs::read_to_string(&agy_calls).unwrap().lines().count();
    assert!(
        call_count <= 2,
        "expected background polling only, got {call_count} agy invocations"
    );

    let detach = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo_a.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "detach",
        ])
        .output()
        .unwrap();
    assert!(detach.status.success());
    let exit_status = watcher.0.wait().unwrap();
    assert!(exit_status.success());

    assert!(
        !quotanap::ipc::watch_socket_path(&rt_dir, &repo_a).exists(),
        "watcher socket should be unlinked after detach"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn watch_full_lifecycle_yellow_post_tool_red_grace_control_stop_notify_and_systemd() {
    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    let repo = tmp.path().join("lifecycle-repo");
    let xdg_cfg = tmp.path().join("xdg-cfg");
    let mock_bin = tmp.path().join("mock-bin");
    fs::create_dir_all(&rt_dir).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&mock_bin).unwrap();
    init_temp_git_repo(&repo);

    let quota_file = tmp.path().join("quota-frac.txt");
    fs::write(&quota_file, "0.15").unwrap(); // start in Yellow

    let mock_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
FRAC="$(cat "{}")"
cat <<JSON
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":$FRAC,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
"#,
            quota_file.display()
        ),
    );

    let notify_log = tmp.path().join("notify.log");
    let mock_notify = write_exec_script(
        &tmp.path().join("mock-notify.sh"),
        &format!("printf '%s\\n' \"$*\" >> \"{}\"", notify_log.display()),
    );

    let systemctl_log = tmp.path().join("systemctl.log");
    let _mock_systemctl = write_exec_script(
        &mock_bin.join("systemctl"),
        &format!("printf '%s\\n' \"$*\" >> \"{}\"", systemctl_log.display()),
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let combined_path = format!("{}:{orig_path}", mock_bin.display());

    let child = Command::new(bin_path())
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .env("PATH", &combined_path)
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--notify-bin",
            mock_notify.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--red-grace-turns",
            "2",
            "--plain",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut watcher = ChildGuard(child);

    wait_for_watcher_zone(&rt_dir, &repo, Some("YELLOW"));

    let pre_payload = serde_json::json!({
        "conversationId": "conv-life",
        "cwd": repo.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium"
    })
    .to_string();

    // Yellow: 1x warning then dedup to {}
    let y1: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &pre_payload, None).stdout,
    )
    .unwrap();
    assert!(y1.get("injectSteps").is_some());
    let y2: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &pre_payload, None).stdout,
    )
    .unwrap();
    assert_eq!(y2, serde_json::json!({}));

    // PostToolUse returns {}
    let tool_payload = serde_json::json!({
        "conversationId": "conv-life",
        "cwd": repo.to_str().unwrap(),
        "stepIdx": 2,
        "toolCall": {"name": "bash", "args": {"cmd": "cargo test"}},
        "error": {"message": "test failed"}
    })
    .to_string();
    let t_out: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "PostToolUse"], &tool_payload, None).stdout,
    )
    .unwrap();
    assert_eq!(t_out, serde_json::json!({}));

    // Transition quota to RED and trigger immediate poll via `quotanap control poll`
    fs::write(&quota_file, "0.04").unwrap();
    let poll_out = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "poll",
        ])
        .output()
        .unwrap();
    assert!(poll_out.status.success());
    wait_for_watcher_zone(&rt_dir, &repo, Some("RED"));

    // Red stage 1 (hit 0): checkpoint systemMessage
    let r0: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &pre_payload, None).stdout,
    )
    .unwrap();
    assert!(r0.get("injectSteps").is_some());
    assert!(r0.get("terminationBehavior").is_none());

    // Red stage 2 (hits 1 & 2): grace turns return {}
    for _ in 0..2 {
        let g: Value = serde_json::from_slice(
            &invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &pre_payload, None).stdout,
        )
        .unwrap();
        assert_eq!(g, serde_json::json!({}));
    }

    // Red stage 3 (hit 3): hard terminate backstop on PreInvocation and PostInvocation
    let r3: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &pre_payload, None).stdout,
    )
    .unwrap();
    assert_eq!(r3["terminationBehavior"], "terminate");
    assert!(
        r3["injectSteps"][0]["errorMessage"]["userMessage"]
            .as_str()
            .is_some()
    );

    let post_inv: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "PostInvocation"], &pre_payload, None).stdout,
    )
    .unwrap();
    assert_eq!(post_inv["terminationBehavior"], "terminate");

    // Stop hook replies {} and triggers handoff synthesis + notify-send + XDG_CONFIG_HOME systemd timer
    let stop_payload = serde_json::json!({
        "conversationId": "conv-life",
        "cwd": repo.to_str().unwrap(),
        "executionNum": 1,
        "terminationReason": "TERMINAL_CUSTOM_HOOK"
    })
    .to_string();
    let s_out: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "Stop"], &stop_payload, None).stdout,
    )
    .unwrap();
    assert_eq!(s_out, serde_json::json!({}));

    // Cleanly detach so post-Stop background tasks drain before inspecting files
    let detach = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "detach",
        ])
        .output()
        .unwrap();
    assert!(detach.status.success());
    let output = watcher.0.wait().unwrap();
    assert!(output.success());

    let handoff =
        quotanap::schema::HandoffState::load(&repo.join(".quotanap/handoff.json")).unwrap();
    assert!(!handoff.completed);
    assert_eq!(handoff.conversation_id.as_deref(), Some("conv-life"));

    let notify_recorded = fs::read_to_string(&notify_log).unwrap();
    assert!(notify_recorded.contains("quotanap checkpoint:"));

    let unit_dir = xdg_cfg.join("systemd").join("user");
    let service_body =
        fs::read_to_string(unit_dir.join(format!("quotanap-resume-{}.service", handoff.task_id)))
            .unwrap();
    let timer_body =
        fs::read_to_string(unit_dir.join(format!("quotanap-resume-{}.timer", handoff.task_id)))
            .unwrap();
    assert!(service_body.contains(&format!("ExecStartPre=-{}", mock_notify.display())));
    assert!(service_body.contains(" run --handoff "));
    assert!(service_body.contains("--loop"));
    assert!(service_body.contains("--schedule-systemd"));
    assert!(timer_body.contains("Persistent=true"));

    let systemctl_recorded = fs::read_to_string(&systemctl_log).unwrap();
    assert!(systemctl_recorded.contains("--user daemon-reload"));
    assert!(systemctl_recorded.contains(&format!(
        "--user enable --now quotanap-resume-{}.timer",
        handoff.task_id
    )));
}

#[cfg(unix)]
#[test]
fn watch_control_checkpoint_triggers_red_flow_in_green_zone() {
    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    let repo = tmp.path().join("ckpt-repo");
    let systemd_dir = tmp.path().join("systemd");
    fs::create_dir_all(&rt_dir).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);

    let mock_agy = write_fake_agy(
        tmp.path(),
        r#"
cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.90,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.85,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
"#,
    );

    let child = Command::new(bin_path())
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--notify-bin",
            "/nonexistent/notify-send",
            "--systemd-dir",
            systemd_dir.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--plain",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut watcher = ChildGuard(child);

    wait_for_watcher_zone(&rt_dir, &repo, Some("GREEN"));

    // Arm manual checkpoint
    let ckpt = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "checkpoint",
        ])
        .output()
        .unwrap();
    assert!(ckpt.status.success());
    let ckpt_json: Value = serde_json::from_slice(&ckpt.stdout).unwrap();
    assert_eq!(ckpt_json["ok"], true);
    assert_eq!(ckpt_json["manual_checkpoint"], true);

    let pre_payload = serde_json::json!({
        "conversationId": "conv-ckpt",
        "cwd": repo.to_str().unwrap()
    })
    .to_string();
    let pre_out: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &pre_payload, None).stdout,
    )
    .unwrap();
    assert!(pre_out.get("injectSteps").is_some());

    let stop_payload = serde_json::json!({
        "conversationId": "conv-ckpt",
        "cwd": repo.to_str().unwrap(),
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();
    let stop_out: Value = serde_json::from_slice(
        &invoke_hook_cli(&rt_dir, &["--event", "Stop"], &stop_payload, None).stdout,
    )
    .unwrap();
    assert_eq!(stop_out, serde_json::json!({}));

    let detach = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "detach",
        ])
        .output()
        .unwrap();
    assert!(detach.status.success());
    assert!(watcher.0.wait().unwrap().success());

    let handoff =
        quotanap::schema::HandoffState::load(&repo.join(".quotanap/handoff.json")).unwrap();
    assert!(
        systemd_dir
            .join(format!("quotanap-resume-{}.timer", handoff.task_id))
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn hook_non_utf8_stdin_fails_open_even_inside_watched_red_repo() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    fs::create_dir_all(&rt_dir).unwrap();
    let repo = tmp.path().join("repo-red-nonutf8");
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);

    let mock_agy = write_fake_agy(
        tmp.path(),
        r#"
cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.70,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.04,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
"#,
    );

    let child = Command::new(bin_path())
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--plain",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _watcher = ChildGuard(child);

    let status = wait_for_watcher_zone(&rt_dir, &repo, Some("RED"));
    assert_eq!(status["zone"], "RED");

    // Non-UTF8 stdin inside the watched RED repo cwd must fail open ({} exit 0)
    // rather than degrading into HookPayload::default() and hitting the RED watcher.
    let mut hook_child = Command::new(bin_path())
        .args(["hook", "--event", "PreInvocation"])
        .current_dir(&repo)
        .env("QUOTANAP_RUNTIME_DIR", &rt_dir)
        .env_remove("QUOTANAP_MANAGED")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(e) = hook_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"\xff\xfe\x00\x80{bad")
    {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let out = hook_child.wait_with_output().unwrap();
    assert!(out.status.success());
    let json_out: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json_out, serde_json::json!({}));

    // Confirm the RED watcher was actually live and responds to valid UTF-8 PreInvocation.
    let valid_payload = serde_json::json!({
        "conversationId": "conv-valid-after-nonutf8",
        "cwd": repo.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium",
        "hookEventName": "PreInvocation"
    })
    .to_string();
    let valid_out = invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &valid_payload, None);
    assert!(valid_out.status.success());
    let valid_json: Value = serde_json::from_slice(&valid_out.stdout).unwrap();
    assert!(valid_json.get("injectSteps").is_some());
}

#[test]
fn negative_max_session_weekly_pct_cli_is_rejected_without_panic() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();

    let out = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--max-session-weekly-pct",
            "-5",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked at"), "stderr: {stderr}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "FAILED");
}

#[test]
fn malformed_config_toml_fails_watch_dry_run_cleanly_while_hook_stays_fail_open() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let rt_dir = tmp.path().join("rt");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&rt_dir).unwrap();
    fs::create_dir_all(repo.join(".quotanap")).unwrap();
    fs::write(repo.join(".quotanap/config.toml"), "this = [unterminated\n").unwrap();

    let watch_out = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args(["watch", "-d", repo.to_str().unwrap(), "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(watch_out.status.code(), Some(1));
    assert!(
        !String::from_utf8_lossy(&watch_out.stderr).contains("panicked at"),
        "watch panicked on malformed config.toml"
    );

    let payload = serde_json::json!({
        "conversationId": "c-corrupt-cfg",
        "cwd": repo.to_str().unwrap(),
        "modelName": "gemini-4-neon-medium",
        "hookEventName": "PreInvocation"
    })
    .to_string();
    let hook_out = invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &payload, None);
    assert!(hook_out.status.success());
    let hook_json: Value = serde_json::from_slice(&hook_out.stdout).unwrap();
    assert_eq!(hook_json, serde_json::json!({}));
}

#[cfg(unix)]
#[test]
fn headless_run_loop_enforces_weekly_burn_breaker_across_slices() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);
    let handoff = repo.join(".quotanap/handoff.json");
    let count_file = tmp.path().join("usage-count");

    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  c=0
  if [[ -f "{cf}" ]]; then c=$(cat "{cf}"); fi
  c=$((c + 1))
  echo "$c" > "{cf}"
  if [[ "$c" -eq 1 ]]; then
    wk="0.90"
  else
    wk="0.74"
  fi
  cat <<JSON
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":$wk,"reset_time":"2099-01-10T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.85,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
  exit 0
fi

echo '{{"event":"result","result":{{"conversation_id":"conv-wk-loop","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
            cf = count_file.display()
        ),
    );

    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "wk-loop",
            "--goal",
            "Test weekly breaker in run_loop",
            "--next-action",
            "Slice 1",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let out = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--loop",
            "--max-slices",
            "3",
            "--cooldown-secs",
            "0",
            "--max-burn-rate",
            "10000",
            "--max-turn-pct",
            "100",
            "--max-session-weekly-pct",
            "15",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "QUOTA_EXHAUSTED");
    assert_eq!(v["constraining_bucket"], "gemini-weekly");
}

#[cfg(unix)]
#[test]
fn config_toml_precedence_global_repo_cli_controls_watcher_burn_policy() {
    use std::process::Stdio;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    let xdg_dir = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&rt_dir).unwrap();
    fs::create_dir_all(xdg_dir.join("quotanap")).unwrap();
    fs::create_dir_all(repo.join(".quotanap")).unwrap();
    init_temp_git_repo(&repo);

    // Global: 20%, Repo: 5%, CLI: 25%
    fs::write(
        xdg_dir.join("quotanap/config.toml"),
        "max_session_weekly_pct = 20.0\n",
    )
    .unwrap();
    fs::write(
        repo.join(".quotanap/config.toml"),
        "max_session_weekly_pct = 5.0\n",
    )
    .unwrap();

    let mock_agy = write_fake_agy(
        tmp.path(),
        r#"
cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.90,"reset_time":"2099-01-10T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.85,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
"#,
    );

    // Repo (5.0) overrides global (20.0)
    let child1 = Command::new(bin_path())
        .env("XDG_CONFIG_HOME", &xdg_dir)
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--plain",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut g1 = ChildGuard(child1);
    let st1 = wait_for_watcher_zone(&rt_dir, &repo, Some("GREEN"));
    assert_eq!(st1["max_session_weekly_pct"].as_f64(), Some(5.0));
    let _ = g1.0.kill();
    let _ = g1.0.wait();

    // CLI (25.0) overrides repo (5.0)
    let child2 = Command::new(bin_path())
        .env("XDG_CONFIG_HOME", &xdg_dir)
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--max-session-weekly-pct",
            "25",
            "--plain",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _g2 = ChildGuard(child2);
    let st2 = wait_for_watcher_zone(&rt_dir, &repo, Some("GREEN"));
    assert_eq!(st2["max_session_weekly_pct"].as_f64(), Some(25.0));
}

#[cfg(unix)]
#[test]
fn headless_run_forwards_dangerously_skip_permissions_and_mode_with_config_and_cli_overrides() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);

    let handoff = repo.join(".quotanap/handoff.json");
    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "perm-test",
            "--goal",
            "Test headless permissions",
            "--next-action",
            "Check agy args",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let args_log = tmp.path().join("agy-args.log");
    let fake_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
printf '%s\n' "$(printf '%s' "$*" | tr '\n' ' ')" >> "{log}"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.95,"reset_time":"2099-01-10T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.90,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
  exit 0
fi
echo '{{"event":"result","result":{{"conversation_id":"conv-perm","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
            log = args_log.display()
        ),
    );

    // 1. Default `quotanap run` passes --dangerously-skip-permissions to worker (never on /usage)
    let out1 = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );

    let log1 = fs::read_to_string(&args_log).unwrap();
    let lines1: Vec<&str> = log1.lines().collect();
    assert_eq!(lines1.len(), 2);
    assert!(!lines1[0].contains("--dangerously-skip-permissions"));
    assert!(lines1[1].contains("--dangerously-skip-permissions"));
    assert!(lines1[1].contains("--mode accept-edits"));
    assert!(!log1.contains("--agent"));
    assert!(!log1.contains("systemPrompt"));
    assert!(!log1.contains("--permission-mode"));
    assert!(!log1.contains("--allow-all-tools"));

    // 2. `--no-skip-permissions` omits `--dangerously-skip-permissions`
    fs::write(&args_log, "").unwrap();
    let out2 = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--no-skip-permissions",
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let log2 = fs::read_to_string(&args_log).unwrap();
    assert!(!log2.contains("--dangerously-skip-permissions"));

    // 3. `.quotanap/config.toml` sets `dangerously_skip_permissions = false` and `[runner] mode = "auto"`
    fs::write(&args_log, "").unwrap();
    fs::write(
        repo.join(".quotanap/config.toml"),
        "dangerously_skip_permissions = false\n[runner]\nmode = \"auto\"\n",
    )
    .unwrap();
    let out3 = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out3.status.success());
    let log3 = fs::read_to_string(&args_log).unwrap();
    let lines3: Vec<&str> = log3.lines().collect();
    assert_eq!(lines3.len(), 2);
    assert!(!lines3[1].contains("--dangerously-skip-permissions"));
    assert!(lines3[1].contains("--mode auto"));

    // 4. `quotanap --dangerously-skip-permissions "Refactor parser" --dry-run` parses prompt cleanly
    let out4 = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "--dangerously-skip-permissions",
            "Refactor parser",
            "-d",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--dry-run",
            "--no-schedule",
        ])
        .output()
        .unwrap();
    assert!(
        out4.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out4.stderr)
    );
    let v4: Value = serde_json::from_slice(&out4.stdout).unwrap();
    assert_eq!(v4["status"], "CHECKPOINTED");
    assert_eq!(v4["handoff"]["goal"], "Refactor parser");
}

#[cfg(unix)]
#[test]
fn headless_run_retries_usage_poll_timeouts_and_failures_before_failing() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);

    let handoff = repo.join(".quotanap/handoff.json");
    let init = Command::new(bin_path())
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "retry-test",
            "--goal",
            "Test usage retry",
            "--next-action",
            "Recover on 3rd attempt",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let count_file = tmp.path().join("usage-attempts");
    let flaky_agy = write_fake_agy(
        tmp.path(),
        &format!(
            r#"
if [[ "$*" == *"/usage"* ]]; then
  c=0
  if [[ -f "{cf}" ]]; then c=$(cat "{cf}"); fi
  c=$((c + 1))
  echo "$c" > "{cf}"
  if [[ "$c" -eq 1 ]]; then
    sleep 3
    exit 0
  elif [[ "$c" -eq 2 ]]; then
    echo "temporary network error" >&2
    exit 1
  fi
  cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.90,"reset_time":"2099-01-10T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.85,"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
  exit 0
fi
echo '{{"event":"result","result":{{"conversation_id":"conv-retry","status":"SUCCESS","num_turns":1,"usage":{{"input_tokens":10,"output_tokens":5,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":15}}}}}}'
"#,
            cf = count_file.display()
        ),
    );

    let out = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            flaky_agy.to_str().unwrap(),
            "--usage-timeout-secs",
            "1",
            "--usage-retries",
            "2",
            "--usage-retry-backoff-ms",
            "20",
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
    assert_eq!(fs::read_to_string(&count_file).unwrap().trim(), "3");

    // Exhausting all attempts exits 1 with FAILED JSON
    let always_fail_count = tmp.path().join("always-fail-attempts");
    let failing_agy = write_exec_script(
        &tmp.path().join("always-fail-agy.sh"),
        &format!(
            r#"
c=0
if [[ -f "{cf}" ]]; then c=$(cat "{cf}"); fi
c=$((c + 1))
echo "$c" > "{cf}"
echo "persistent poll failure" >&2
exit 1
"#,
            cf = always_fail_count.display()
        ),
    );

    let fail_out = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            failing_agy.to_str().unwrap(),
            "--usage-timeout-secs",
            "1",
            "--usage-retries",
            "2",
            "--usage-retry-backoff-ms",
            "10",
        ])
        .output()
        .unwrap();
    assert_eq!(fail_out.status.code(), Some(1));
    let fail_v: Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fail_v["status"], "FAILED");
    assert!(
        fail_v["error"]
            .as_str()
            .is_some_and(|e| e.contains("failed after 3 attempt(s)")),
        "unexpected error: {fail_v}"
    );
    assert_eq!(fs::read_to_string(&always_fail_count).unwrap().trim(), "3");
}

#[cfg(unix)]
#[test]
fn headless_run_systemd_dir_schedules_with_restart_and_cleans_stale_same_repo_timers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let systemd_dir = tmp.path().join("systemd");
    let mock_bin = tmp.path().join("mock-bin");
    let systemctl_log = tmp.path().join("systemctl.log");
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    for d in [&home, &xdg_cfg, &systemd_dir, &mock_bin, &repo_a, &repo_b] {
        fs::create_dir_all(d).unwrap();
    }
    init_temp_git_repo(&repo_a);
    init_temp_git_repo(&repo_b);

    let _mock_systemctl = write_exec_script(
        &mock_bin.join("systemctl"),
        &format!("printf '%s\\n' \"$*\" >> \"{}\"", systemctl_log.display()),
    );
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let combined_path = format!("{}:{orig_path}", mock_bin.display());

    let red_agy = write_fake_agy(
        tmp.path(),
        r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.85,"reset_time":"2099-01-10T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.03,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
  exit 0
fi
exit 0
"#,
    );

    let h_a1 = repo_a.join(".quotanap/h1.json");
    let h_a2 = repo_a.join(".quotanap/h2.json");
    let h_b = repo_b.join(".quotanap/hb.json");
    for (hp, tid) in [
        (&h_a1, "old-task"),
        (&h_a2, "new-task"),
        (&h_b, "other-task"),
    ] {
        let init = Command::new(bin_path())
            .args([
                "init",
                "--handoff",
                hp.to_str().unwrap(),
                "--task-id",
                tid,
                "--goal",
                "Test timer hygiene",
                "--next-action",
                "Step",
            ])
            .output()
            .unwrap();
        assert!(init.status.success());
    }

    // 1. Using --systemd-dir skips live systemctl while scheduling and cleaning same-repo timers
    for (hp, repo) in [(&h_a1, &repo_a), (&h_b, &repo_b)] {
        let out = Command::new(bin_path())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg_cfg)
            .env("PATH", &combined_path)
            .args([
                "run",
                "--handoff",
                hp.to_str().unwrap(),
                "--repo",
                repo.to_str().unwrap(),
                "--agy-bin",
                red_agy.to_str().unwrap(),
                "--schedule-systemd",
                "--systemd-dir",
                systemd_dir.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["status"], "QUOTA_EXHAUSTED");
    }
    assert!(
        !systemctl_log.exists(),
        "--systemd-dir must not invoke systemctl"
    );
    assert!(systemd_dir.join("quotanap-resume-old-task.timer").exists());
    assert!(
        systemd_dir
            .join("quotanap-resume-other-task.timer")
            .exists()
    );

    // Scheduling new-task on repo_a cleans up old-task on repo_a while keeping other-task on repo_b
    let out_new = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .env("PATH", &combined_path)
        .args([
            "run",
            "--handoff",
            h_a2.to_str().unwrap(),
            "--repo",
            repo_a.to_str().unwrap(),
            "--agy-bin",
            red_agy.to_str().unwrap(),
            "--schedule-systemd",
            "--systemd-dir",
            systemd_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out_new.status.success());
    assert!(!systemd_dir.join("quotanap-resume-old-task.timer").exists());
    assert!(
        !systemd_dir
            .join("quotanap-resume-old-task.service")
            .exists()
    );
    assert!(systemd_dir.join("quotanap-resume-new-task.timer").exists());
    assert!(
        systemd_dir
            .join("quotanap-resume-other-task.timer")
            .exists()
    );

    let svc_body =
        fs::read_to_string(systemd_dir.join("quotanap-resume-new-task.service")).unwrap();
    assert!(svc_body.contains("StartLimitIntervalSec=600\n"));
    assert!(svc_body.contains("StartLimitBurst=5\n"));
    assert!(svc_body.contains("Restart=on-failure\n"));
    assert!(svc_body.contains("RestartSec=30s\n"));
    assert!(svc_body.contains("# quotanap-repo-hash="));

    // Completing repo_a cleans up remaining repo_a timers while leaving repo_b intact
    let mut done_h = quotanap::schema::HandoffState::load(&h_a2).unwrap();
    done_h.completed = true;
    done_h.save_atomic(&h_a2).unwrap();
    let out_done = Command::new(bin_path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .env("PATH", &combined_path)
        .args([
            "run",
            "--handoff",
            h_a2.to_str().unwrap(),
            "--repo",
            repo_a.to_str().unwrap(),
            "--agy-bin",
            red_agy.to_str().unwrap(),
            "--schedule-systemd",
            "--systemd-dir",
            systemd_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out_done.status.success());
    assert!(!systemd_dir.join("quotanap-resume-new-task.timer").exists());
    assert!(
        systemd_dir
            .join("quotanap-resume-other-task.timer")
            .exists()
    );

    if cfg!(target_os = "linux") {
        // 2. Without --systemd-dir (isolated XDG_CONFIG_HOME + mock systemctl), verify systemctl calls
        for (hp, repo) in [(&h_a1, &repo_a), (&h_b, &repo_b)] {
            let out = Command::new(bin_path())
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &xdg_cfg)
                .env("PATH", &combined_path)
                .args([
                    "run",
                    "--handoff",
                    hp.to_str().unwrap(),
                    "--repo",
                    repo.to_str().unwrap(),
                    "--agy-bin",
                    red_agy.to_str().unwrap(),
                    "--schedule-systemd",
                ])
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        let mut h_a2_open = quotanap::schema::HandoffState::load(&h_a2).unwrap();
        h_a2_open.completed = false;
        h_a2_open.save_atomic(&h_a2).unwrap();
        let out_xdg_new = Command::new(bin_path())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg_cfg)
            .env("PATH", &combined_path)
            .args([
                "run",
                "--handoff",
                h_a2.to_str().unwrap(),
                "--repo",
                repo_a.to_str().unwrap(),
                "--agy-bin",
                red_agy.to_str().unwrap(),
                "--schedule-systemd",
            ])
            .output()
            .unwrap();
        assert!(out_xdg_new.status.success());

        let xdg_systemd = xdg_cfg.join("systemd").join("user");
        assert!(!xdg_systemd.join("quotanap-resume-old-task.timer").exists());
        assert!(xdg_systemd.join("quotanap-resume-new-task.timer").exists());
        assert!(
            xdg_systemd
                .join("quotanap-resume-other-task.timer")
                .exists()
        );

        let sys_log = fs::read_to_string(&systemctl_log).unwrap();
        assert!(sys_log.contains("--user disable --now quotanap-resume-old-task.timer"));
        assert!(sys_log.contains("--user daemon-reload"));
        assert!(sys_log.contains("--user enable --now quotanap-resume-new-task.timer"));
        assert!(!sys_log.contains("disable --now quotanap-resume-other-task.timer"));
    }
}

#[test]
fn cli_help_exposes_cross_platform_wake_flags() {
    for (subcmd, flags) in [
        (
            "run",
            &["--schedule-wake", "--wake-dir", "--wake-backend"][..],
        ),
        ("watch", &["--wake-dir", "--wake-backend"][..]),
    ] {
        let out = Command::new(bin_path())
            .args([subcmd, "--help"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        for flag in flags {
            assert!(
                stdout.contains(flag),
                "expected `{flag}` in `quotanap {subcmd} --help`:\n{stdout}"
            );
        }
    }

    let invalid = Command::new(bin_path())
        .args(["run", "--wake-backend", "invalid-os"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
}

#[cfg(unix)]
#[test]
fn headless_run_wake_dir_schedules_launchd_and_windows_and_cleans_stale_same_repo() {
    let tmp = TempDir::new().unwrap();
    let launchd_dir = tmp.path().join("launchd");
    let win_dir = tmp.path().join("win");
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    for d in [&launchd_dir, &win_dir, &repo_a, &repo_b] {
        fs::create_dir_all(d).unwrap();
    }
    init_temp_git_repo(&repo_a);
    init_temp_git_repo(&repo_b);

    let red_agy = write_fake_agy(
        tmp.path(),
        r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.04,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
  exit 0
fi
exit 99
"#,
    );

    let h_a1 = repo_a.join(".quotanap/h1.json");
    let h_a2 = repo_a.join(".quotanap/h2.json");
    let h_b = repo_b.join(".quotanap/hb.json");
    for (hp, id) in [
        (&h_a1, "old-task"),
        (&h_a2, "new-task"),
        (&h_b, "other-task"),
    ] {
        let init = Command::new(bin_path())
            .args([
                "init",
                "--handoff",
                hp.to_str().unwrap(),
                "--task-id",
                id,
                "--goal",
                "Cross-platform wake",
                "--next-action",
                "Resume",
            ])
            .output()
            .unwrap();
        assert!(init.status.success());
    }

    for (backend, dir, old_file, new_file, other_file, marker) in [
        (
            "launchd",
            &launchd_dir,
            "com.quotanap.resume.old-task.plist",
            "com.quotanap.resume.new-task.plist",
            "com.quotanap.resume.other-task.plist",
            "<key>StartCalendarInterval</key>",
        ),
        (
            "windows",
            &win_dir,
            "quotanap-resume-old-task.xml",
            "quotanap-resume-new-task.xml",
            "quotanap-resume-other-task.xml",
            "<StartWhenAvailable>true</StartWhenAvailable>",
        ),
    ] {
        // Ensure new-task starts uncompleted across backend iterations
        let mut h2_state = quotanap::schema::HandoffState::load(&h_a2).unwrap();
        h2_state.completed = false;
        h2_state.save_atomic(&h_a2).unwrap();

        for (hp, repo) in [(&h_a1, &repo_a), (&h_b, &repo_b), (&h_a2, &repo_a)] {
            let out = Command::new(bin_path())
                .args([
                    "run",
                    "--handoff",
                    hp.to_str().unwrap(),
                    "--repo",
                    repo.to_str().unwrap(),
                    "--agy-bin",
                    red_agy.to_str().unwrap(),
                    "--schedule-wake",
                    "--wake-backend",
                    backend,
                    "--wake-dir",
                    dir.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "backend={backend} stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        assert!(
            !dir.join(old_file).exists(),
            "stale {old_file} should be cleaned up"
        );
        let new_body = fs::read_to_string(dir.join(new_file)).unwrap();
        assert!(new_body.contains(marker));
        assert!(dir.join(other_file).exists());

        // Completed handoff cleans up only its own repo's wake artifact
        h2_state.completed = true;
        h2_state.save_atomic(&h_a2).unwrap();
        let out_done = Command::new(bin_path())
            .args([
                "run",
                "--handoff",
                h_a2.to_str().unwrap(),
                "--repo",
                repo_a.to_str().unwrap(),
                "--agy-bin",
                red_agy.to_str().unwrap(),
                "--schedule-wake",
                "--wake-backend",
                backend,
                "--wake-dir",
                dir.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out_done.status.success());
        assert!(!dir.join(new_file).exists());
        assert!(dir.join(other_file).exists());
    }
}

#[cfg(unix)]
#[test]
fn watch_control_checkpoint_schedules_launchd_and_windows_on_stop() {
    for (backend, expected_marker) in [
        ("launchd", "<key>StartCalendarInterval</key>"),
        ("windows", "<StartWhenAvailable>true</StartWhenAvailable>"),
    ] {
        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        let repo = tmp.path().join("ckpt-repo");
        let wake_dir = tmp.path().join("wake");
        fs::create_dir_all(&rt_dir).unwrap();
        fs::create_dir_all(&repo).unwrap();
        init_temp_git_repo(&repo);

        let mock_agy = write_fake_agy(
            tmp.path(),
            r#"
cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.90,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.85,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
"#,
        );

        let child = Command::new(bin_path())
            .args([
                "watch",
                "-d",
                repo.to_str().unwrap(),
                "--runtime-dir",
                rt_dir.to_str().unwrap(),
                "--agy-bin",
                mock_agy.to_str().unwrap(),
                "--wake-backend",
                backend,
                "--wake-dir",
                wake_dir.to_str().unwrap(),
                "--poll-secs",
                "60",
                "--plain",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut watcher = ChildGuard(child);

        wait_for_watcher_zone(&rt_dir, &repo, Some("GREEN"));

        let ckpt = Command::new(bin_path())
            .args([
                "control",
                "-d",
                repo.to_str().unwrap(),
                "--runtime-dir",
                rt_dir.to_str().unwrap(),
                "checkpoint",
            ])
            .output()
            .unwrap();
        assert!(ckpt.status.success());

        let pre_payload = serde_json::json!({
            "conversationId": "conv-ckpt",
            "cwd": repo.to_str().unwrap()
        })
        .to_string();
        let pre_out: Value = serde_json::from_slice(
            &invoke_hook_cli(&rt_dir, &["--event", "PreInvocation"], &pre_payload, None).stdout,
        )
        .unwrap();
        assert!(pre_out.get("injectSteps").is_some());

        let stop_payload = serde_json::json!({
            "conversationId": "conv-ckpt",
            "cwd": repo.to_str().unwrap(),
            "terminationReason": "NO_TOOL_CALL"
        })
        .to_string();
        let stop_out: Value = serde_json::from_slice(
            &invoke_hook_cli(&rt_dir, &["--event", "Stop"], &stop_payload, None).stdout,
        )
        .unwrap();
        assert_eq!(stop_out, serde_json::json!({}));

        let detach = Command::new(bin_path())
            .args([
                "control",
                "-d",
                repo.to_str().unwrap(),
                "--runtime-dir",
                rt_dir.to_str().unwrap(),
                "detach",
            ])
            .output()
            .unwrap();
        assert!(detach.status.success());
        assert!(watcher.0.wait().unwrap().success());

        let handoff =
            quotanap::schema::HandoffState::load(&repo.join(".quotanap/handoff.json")).unwrap();
        let artifact = match backend {
            "launchd" => wake_dir.join(format!("com.quotanap.resume.{}.plist", handoff.task_id)),
            "windows" => wake_dir.join(format!("quotanap-resume-{}.xml", handoff.task_id)),
            _ => unreachable!(),
        };
        let body = fs::read_to_string(&artifact).unwrap();
        assert!(body.contains(expected_marker));
    }
}

#[test]
fn init_bootstrap_bare_and_dir_creates_artifacts_backs_up_hooks_and_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("workspace");
    let caller_dir = tmp.path().join("caller");
    fs::create_dir_all(home.join(".gemini/config")).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&caller_dir).unwrap();

    let orig_hooks = r#"{"user-hook":{"Stop":[{"type":"command","command":"echo keep-me"}]}}"#;
    let hooks_path = home.join(".gemini/config/hooks.json");
    fs::write(&hooks_path, orig_hooks).unwrap();

    // Bare `quotanap init` in repo
    let out1 = Command::new(bin_path())
        .current_dir(&repo)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .arg("init")
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "bare init failed: stderr={}",
        String::from_utf8_lossy(&out1.stderr)
    );

    let bak_path = home.join(".gemini/config/hooks.json.bak");
    assert!(bak_path.is_file(), "hooks.json.bak should be created");
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), orig_hooks);

    let merged: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(
        merged.get("user-hook").is_some(),
        "existing user hook preserved"
    );
    let q = merged.get("quotanap").expect("quotanap hooks merged");
    for ev in ["PreInvocation", "PostToolUse", "PostInvocation", "Stop"] {
        assert!(q.get(ev).is_some(), "missing hook event {ev}");
    }
    let pre_cmd = q["PreInvocation"][0]["command"].as_str().unwrap();
    assert!(
        pre_cmd.contains("hook --event PreInvocation --red-grace-turns 2"),
        "unexpected PreInvocation command: {pre_cmd}"
    );
    let post_tool_cmd = q["PostToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
    assert!(post_tool_cmd.contains("hook --event PostToolUse --red-grace-turns 2"));

    let global_skill = home.join(".gemini/config/skills/quotanap/SKILL.md");
    let ws_skill = repo.join(".agents/skills/quotanap/SKILL.md");
    assert!(global_skill.is_file());
    assert!(ws_skill.is_file());
    assert_eq!(
        fs::read_to_string(&global_skill).unwrap(),
        fs::read_to_string(&ws_skill).unwrap()
    );
    assert!(fs::read_to_string(&ws_skill).unwrap().contains("/quotanap"));

    let cfg_path = repo.join(".quotanap/config.toml");
    assert!(cfg_path.is_file());
    let cfg_text = fs::read_to_string(&cfg_path).unwrap();
    assert!(cfg_text.contains("min_burn_window_secs = 120"));

    let gi_path = repo.join(".gitignore");
    assert_eq!(fs::read_to_string(&gi_path).unwrap(), ".quotanap/\n");

    // Customize config.toml & .gitignore before second run
    fs::write(&cfg_path, format!("{cfg_text}\n# user-custom-line\n")).unwrap();
    fs::write(&gi_path, ".quotanap/\n/target\n").unwrap();

    // Second run via `-d <repo>` from an unrelated directory must be idempotent
    let out2 = Command::new(bin_path())
        .current_dir(&caller_dir)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args(["init", "-d", repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "second init -d failed: stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );

    assert_eq!(
        fs::read_to_string(&bak_path).unwrap(),
        orig_hooks,
        "re-running init must NOT overwrite pre-quotanap hooks.json.bak"
    );
    assert!(
        fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("# user-custom-line"),
        "re-running init must NOT overwrite existing .quotanap/config.toml"
    );
    let gi_after = fs::read_to_string(&gi_path).unwrap();
    assert_eq!(
        gi_after.matches(".quotanap/").count(),
        1,
        "must not duplicate .quotanap/ in .gitignore: {gi_after:?}"
    );
}

#[test]
fn init_bootstrap_dir_flag_handles_no_prior_hooks_and_gitignore_without_newline() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    let caller_dir = tmp.path().join("caller");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&caller_dir).unwrap();

    // Existing .gitignore without trailing newline
    fs::write(repo.join(".gitignore"), "/target").unwrap();

    let out = Command::new(bin_path())
        .current_dir(&caller_dir)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "init",
            "-d",
            repo.to_str().unwrap(),
            "--red-grace-turns",
            "3",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !home.join(".gemini/config/hooks.json.bak").exists(),
        "should not create hooks.json.bak when hooks.json did not previously exist"
    );
    let hooks_val: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap())
            .unwrap();
    assert!(
        hooks_val["quotanap"]["PreInvocation"][0]["command"]
            .as_str()
            .unwrap()
            .contains("--red-grace-turns 3")
    );
    assert_eq!(
        fs::read_to_string(repo.join(".gitignore")).unwrap(),
        "/target\n.quotanap/\n"
    );
    assert!(repo.join(".agents/skills/quotanap/SKILL.md").is_file());
    assert!(repo.join(".quotanap/config.toml").is_file());
}

#[test]
fn init_legacy_mode_and_partial_flag_validation() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // Partial flags must fail cleanly without running bootstrap
    let partial = Command::new(bin_path())
        .current_dir(&repo)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args(["init", "--task-id", "only-one"])
        .output()
        .unwrap();
    assert!(!partial.status.success());
    assert!(!home.join(".gemini/config/hooks.json").exists());
    assert!(!repo.join(".quotanap/config.toml").exists());

    // Full legacy mode preserves handoff.json creation without touching IDE hooks
    let handoff = repo.join("handoff.json");
    let legacy = Command::new(bin_path())
        .current_dir(&repo)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "legacy-1",
            "--goal",
            "Preserve legacy",
            "--next-action",
            "Verify",
        ])
        .output()
        .unwrap();
    assert!(
        legacy.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&legacy.stderr)
    );
    let parsed: Value = serde_json::from_slice(&legacy.stdout).unwrap();
    assert_eq!(parsed["task_id"], "legacy-1");
    assert!(handoff.is_file());
    assert!(!home.join(".gemini/config/hooks.json").exists());
}

#[cfg(unix)]
#[test]
fn burn_velocity_min_window_blocks_15s_false_trigger_and_allows_cli_override() {
    use std::process::Stdio;
    use std::thread;
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("rt");
    let xdg_cfg = tmp.path().join("xdg");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&rt_dir).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_temp_git_repo(&repo);

    let quota_file = tmp.path().join("quota.json");
    let write_q = |h5: f64| {
        let body = serde_json::json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "usage": { "total_tokens": 0 },
            "command": {
                "name": "usage",
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly",
                                "window": "weekly",
                                "remaining_fraction": 0.95,
                                "reset_time": "2099-01-10T00:00:00Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "5h",
                                "window": "5h",
                                "remaining_fraction": h5,
                                "reset_time": "2099-01-01T05:00:00Z"
                            }
                        ]
                    }]
                }
            }
        });
        fs::write(&quota_file, body.to_string()).unwrap();
    };
    write_q(0.80);

    let mock_agy = write_fake_agy(tmp.path(), &format!("cat \"{}\"", quota_file.display()));

    // 1. Default 120s window: 1% drop over 11s (>200%/hr extrapolation) must NOT trip RED
    let child1 = Command::new(bin_path())
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--plain",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut g1 = ChildGuard(child1);
    wait_for_watcher_zone(&rt_dir, &repo, Some("GREEN"));

    thread::sleep(Duration::from_secs(11));
    write_q(0.79);
    let poll1 = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "poll",
        ])
        .output()
        .unwrap();
    assert!(poll1.status.success());

    let mut st1 = serde_json::Value::Null;
    for _ in 0..40 {
        let out = Command::new(bin_path())
            .args([
                "control",
                "-d",
                repo.to_str().unwrap(),
                "--runtime-dir",
                rt_dir.to_str().unwrap(),
                "status",
            ])
            .output()
            .unwrap();
        if out.status.success() {
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            if v["remaining_fraction"].as_f64().is_some_and(|f| f <= 0.795) {
                st1 = v;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(st1["zone"].as_str(), Some("GREEN"), "status={st1}");
    assert!(
        st1["burn_pct_per_min"].as_f64().is_some_and(|r| r > 0.0),
        "10s telemetry burn_pct_per_min should still populate: {st1}"
    );
    assert!(st1.get("breaker_reason").is_none());

    let _ = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "detach",
        ])
        .output();
    assert!(g1.0.wait().unwrap().success());

    // 2. Explicit --min-burn-window-secs 10: 1% drop over 11s DOES trip RED
    write_q(0.80);
    let child2 = Command::new(bin_path())
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "watch",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "--agy-bin",
            mock_agy.to_str().unwrap(),
            "--poll-secs",
            "60",
            "--min-burn-window-secs",
            "10",
            "--plain",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut g2 = ChildGuard(child2);
    wait_for_watcher_zone(&rt_dir, &repo, Some("GREEN"));

    thread::sleep(Duration::from_secs(11));
    write_q(0.79);
    let poll2 = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "poll",
        ])
        .output()
        .unwrap();
    assert!(poll2.status.success());

    let st2 = wait_for_watcher_zone(&rt_dir, &repo, Some("RED"));
    assert!(
        st2["breaker_reason"]
            .as_str()
            .is_some_and(|r| r.contains("burn velocity")),
        "expected burn velocity breaker reason: {st2}"
    );

    let _ = Command::new(bin_path())
        .args([
            "control",
            "-d",
            repo.to_str().unwrap(),
            "--runtime-dir",
            rt_dir.to_str().unwrap(),
            "detach",
        ])
        .output();
    assert!(g2.0.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn min_burn_window_secs_boundary_cli_rejects_overflow_without_panicking() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let xdg_cfg = tmp.path().join("xdg");
    let home = tmp.path().join("home");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&xdg_cfg).unwrap();
    fs::create_dir_all(&home).unwrap();

    let handoff = repo.join("handoff.json");
    let init = Command::new(bin_path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "init",
            "--handoff",
            handoff.to_str().unwrap(),
            "--task-id",
            "bounds-1",
            "--goal",
            "Check bounds",
            "--next-action",
            "Verify exit code",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());

    let fake_agy = write_fake_agy(
        tmp.path(),
        r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.95,"reset_time":"2099-01-10T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.85,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
  exit 0
fi
exit 99
"#,
    );

    // i64::MAX exceeds chrono::Duration::try_seconds upper bound -> clean exit 1, NO panic (101)
    let overflow = Command::new(bin_path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--min-burn-window-secs",
            "9223372036854775807",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_eq!(
        overflow.status.code(),
        Some(1),
        "expected clean exit code 1, got {:?}, stdout={}, stderr={}",
        overflow.status.code(),
        String::from_utf8_lossy(&overflow.stdout),
        String::from_utf8_lossy(&overflow.stderr)
    );
    let overflow_stderr = String::from_utf8_lossy(&overflow.stderr);
    assert!(
        !overflow_stderr.contains("panicked at"),
        "unexpected panic in stderr: {overflow_stderr}"
    );
    let err_json: Value = serde_json::from_slice(&overflow.stdout).unwrap();
    assert_eq!(err_json["status"].as_str(), Some("FAILED"));
    assert!(
        err_json["error"]
            .as_str()
            .is_some_and(|e| e.contains("min_burn_window_secs")),
        "unexpected error json: {err_json}"
    );

    // Exact MAX_MIN_BURN_WINDOW_SECS (i64::MAX / 1_000) succeeds cleanly without panicking
    let max_ok = Command::new(bin_path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .args([
            "run",
            "--handoff",
            handoff.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--min-burn-window-secs",
            "9223372036854775",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        max_ok.status.success(),
        "expected clean exit 0 for MAX_MIN_BURN_WINDOW_SECS, got {:?}, stdout={}, stderr={}",
        max_ok.status.code(),
        String::from_utf8_lossy(&max_ok.stdout),
        String::from_utf8_lossy(&max_ok.stderr)
    );
}

#[cfg(unix)]
#[test]
fn plan_subcommand_json_returns_weekly_pace_plan() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let history_path = tmp.path().join("history.jsonl");
    let fake_agy = write_fake_agy(
        tmp.path(),
        r#"
if [[ "$*" == *"/usage"* ]]; then
  cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.64,"reset_time":"2099-01-10T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.85,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
  exit 0
fi
exit 99
"#,
    );

    let out = Command::new(bin_path())
        .args([
            "plan",
            "--json",
            "--dir",
            repo.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
            "--history-path",
            history_path.to_str().unwrap(),
            "--sprints",
            "4",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "plan --json failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v["pace_status"].as_str().is_some(),
        "expected pace_status in JSON: {v}"
    );
    assert!(
        v["estimated_sprints_remaining"].as_f64().is_some(),
        "expected estimated_sprints_remaining in JSON: {v}"
    );
    assert!(
        v["recommended_session_weekly_pct"].as_f64().is_some(),
        "expected recommended_session_weekly_pct in JSON: {v}"
    );
    assert_eq!(v["planned_sprints_per_week"].as_u64(), Some(4));
}
