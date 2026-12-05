use std::fs;
use std::os::unix::fs::PermissionsExt;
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

fn write_fake_agy(dir: &Path, body: &str) -> std::path::PathBuf {
    let script = dir.join("fake-agy.sh");
    fs::write(
        &script,
        format!("#!/usr/bin/env bash\nset -euo pipefail\n{body}\n"),
    )
    .unwrap();
    let mut perms = fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).unwrap();
    script
}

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

const GREEN_USAGE_JSON: &str = r#"{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.60,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}"#;

fn git_status_porcelain(repo: &Path) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["status", "--porcelain"])
        .output()
        .expect("git status failed");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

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
    let fake_agy = write_fake_agy(tmp.path(), "exit 99");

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
            fake_agy.to_str().unwrap(),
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
    let fake_agy = write_fake_agy(tmp.path(), "exit 99");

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
            fake_agy.to_str().unwrap(),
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
    assert_eq!(
        v["scheduled_unit"],
        "quotanap-resume-refactor-parser-cleanly.timer"
    );
}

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
        .args(["--dry-run", "--agy-bin", fake_agy.to_str().unwrap()])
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

#[test]
fn hook_subcommand_respects_managed_env_and_hard_stops_after_grace() {
    use std::io::Write;
    use std::process::Stdio;

    let tmp = TempDir::new().unwrap();
    let cache_dir = tmp.path().join("cache");
    let fake_agy = write_fake_agy(
        tmp.path(),
        r#"
cat <<'JSON'
{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.70,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.03,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}
JSON
"#,
    );

    let payload = r#"{"conversationId":"ide-conv-1","cwd":"/tmp/demo","modelName":"gemini-4-neon-medium","invocationNum":1,"hookEventName":"PreInvocation"}"#;

    let run_hook = |managed: bool| -> Value {
        let mut cmd = Command::new(bin_path());
        cmd.args([
            "hook",
            "--red-grace-turns",
            "1",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--agy-bin",
            fake_agy.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        if managed {
            cmd.env("QUOTANAP_MANAGED", "1");
        } else {
            cmd.env_remove("QUOTANAP_MANAGED");
        }
        let mut child = cmd.spawn().unwrap();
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

    // Managed subprocess must be a strict no-op
    assert_eq!(run_hook(true), serde_json::json!({}));

    // Hit 0: soft checkpoint instruction
    let first = run_hook(false);
    assert!(first.get("injectSteps").is_some());
    assert!(first.get("terminationBehavior").is_none());

    // Hit 1: grace turn
    assert_eq!(run_hook(false), serde_json::json!({}));

    // Hit 2: hard terminate backstop
    let third = run_hook(false);
    assert_eq!(third["terminationBehavior"], "terminate");
}
