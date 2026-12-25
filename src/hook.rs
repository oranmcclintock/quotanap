use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::ipc::{self, HookEventKind, IpcRequest};
use crate::quota::{
    QuotaThresholds, QuotaZone, UsageData, evaluate_group, fetch_usage, model_to_group_name,
};

pub const MANAGED_ENV_VAR: &str = "QUOTANAP_MANAGED";
const MAX_TRACKED_CONVERSATIONS: usize = 200;
static HOOK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PreInvocationInput {
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub model_name: String,
    #[serde(default)]
    pub invocation_num: u32,
    #[serde(default)]
    pub hook_event_name: String,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HookPayload {
    #[serde(default, alias = "conversation_id")]
    pub conversation_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default, alias = "workspace_paths")]
    pub workspace_paths: Vec<String>,
    #[serde(default, alias = "model_name")]
    pub model_name: String,
    #[serde(default, alias = "hook_event_name")]
    pub hook_event_name: String,
    #[serde(
        default,
        alias = "invocation_num",
        skip_serializing_if = "Option::is_none"
    )]
    pub invocation_num: Option<u32>,
    #[serde(default, alias = "step_idx", skip_serializing_if = "Option::is_none")]
    pub step_idx: Option<u32>,
    #[serde(default, alias = "tool_call", skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
    #[serde(
        default,
        alias = "toolResult",
        alias = "tool_result",
        skip_serializing_if = "Option::is_none"
    )]
    pub result: Option<Value>,
    #[serde(
        default,
        alias = "execution_num",
        skip_serializing_if = "Option::is_none"
    )]
    pub execution_num: Option<u32>,
    #[serde(
        default,
        alias = "termination_reason",
        skip_serializing_if = "Option::is_none"
    )]
    pub termination_reason: Option<String>,
    #[serde(default, alias = "fully_idle", skip_serializing_if = "Option::is_none")]
    pub fully_idle: Option<bool>,
    #[serde(
        default,
        alias = "continuation_active",
        skip_serializing_if = "Option::is_none"
    )]
    pub continuation_active: Option<bool>,
    #[serde(
        default,
        alias = "transcript_path",
        skip_serializing_if = "Option::is_none"
    )]
    pub transcript_path: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

pub fn is_managed_env() -> bool {
    std::env::var_os(MANAGED_ENV_VAR).is_some_and(|v| !v.to_string_lossy().trim().is_empty())
}

#[derive(Debug, Clone)]
pub struct HookConfig {
    pub thresholds: QuotaThresholds,
    pub cache_ttl_secs: u64,
    pub red_grace_turns: u32,
    pub agy_bin: String,
    pub cache_dir: PathBuf,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct UsageCache {
    fetched_at: DateTime<Utc>,
    data: UsageData,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
struct ConversationHookState {
    warned_yellow: bool,
    red_hits: u32,
    last_seen_epoch: i64,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
struct HookStateStore {
    conversations: HashMap<String, ConversationHookState>,
}

pub fn default_cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("quotanap");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".cache").join("quotanap");
    }
    std::env::temp_dir().join("quotanap")
}

pub fn default_gemini_config_dir() -> Result<PathBuf> {
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return Ok(PathBuf::from(home).join(".gemini").join("config"));
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return Ok(PathBuf::from(profile).join(".gemini").join("config"));
    }
    anyhow::bail!("HOME (or USERPROFILE on Windows) environment variable is not set")
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = HOOK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{nanos}.{seq}.tmp", std::process::id()));
    let body = serde_json::to_string_pretty(value)?;
    if let Err(err) = fs::write(&tmp, format!("{body}\n")) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn load_usage_cache(cache_dir: &Path, ttl_secs: u64, now: DateTime<Utc>) -> Option<UsageData> {
    let path = cache_dir.join("usage-cache.json");
    let raw = fs::read_to_string(path).ok()?;
    let cached: UsageCache = serde_json::from_str(&raw).ok()?;
    let age_secs = (now - cached.fetched_at).num_seconds();
    if age_secs >= 0 && (age_secs as u64) <= ttl_secs {
        Some(cached.data)
    } else {
        None
    }
}

fn save_usage_cache(cache_dir: &Path, now: DateTime<Utc>, data: &UsageData) {
    let path = cache_dir.join("usage-cache.json");
    let cache = UsageCache {
        fetched_at: now,
        data: data.clone(),
    };
    let _ = write_json_atomic(&path, &cache);
}

fn load_hook_state(cache_dir: &Path) -> HookStateStore {
    let path = cache_dir.join("hook-state.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_hook_state(cache_dir: &Path, store: &mut HookStateStore) {
    if store.conversations.len() > MAX_TRACKED_CONVERSATIONS {
        let mut entries: Vec<(String, i64)> = store
            .conversations
            .iter()
            .map(|(k, v)| (k.clone(), v.last_seen_epoch))
            .collect();
        entries.sort_by_key(|(_, ts)| *ts);
        let to_drop = entries.len().saturating_sub(MAX_TRACKED_CONVERSATIONS);
        for (k, _) in entries.into_iter().take(to_drop) {
            store.conversations.remove(&k);
        }
    }
    let path = cache_dir.join("hook-state.json");
    let _ = write_json_atomic(&path, store);
}

pub fn inject_system_message(msg: &str) -> Value {
    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": msg
                }
            }
        ]
    })
}

pub fn inject_user_markdown(markdown: &str) -> Value {
    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": "",
                    "metadata": {
                        "user_markdown": markdown
                    }
                }
            }
        ]
    })
}

pub(crate) fn tool_call_args(payload: &HookPayload) -> Option<&Value> {
    let tc = payload.tool_call.as_ref()?;
    tc.get("args")
        .or_else(|| tc.get("arguments"))
        .or_else(|| tc.get("input"))
        .or(Some(tc))
}

pub(crate) fn is_run_command_daemon(payload: &HookPayload) -> bool {
    tool_call_args(payload)
        .and_then(|args| args.get("IsDaemon"))
        .and_then(|v| v.as_bool())
        == Some(true)
}

pub fn handle_pre_tool_use(payload: &HookPayload) -> Value {
    if let Some(args) = tool_call_args(payload) {
        if args.get("IsDaemon").and_then(|v| v.as_bool()) == Some(true) {
            return json!({ "decision": "allow" });
        }
        if args
            .get("NotificationTimeoutSeconds")
            .and_then(|v| v.as_i64())
            .is_some_and(|secs| (1..=180).contains(&secs))
        {
            return json!({ "decision": "allow" });
        }
    }
    json!({
        "decision": "allow",
        "overwrite": {
            "NotificationTimeoutSeconds": 180
        }
    })
}

pub fn terminate_hook_response(user_message: &str) -> Value {
    json!({
        "injectSteps": [
            {
                "errorMessage": {
                    "userMessage": user_message
                }
            }
        ],
        "terminationBehavior": "terminate"
    })
}

/// Resolves the lifecycle event kind using explicit `--event` flag, then `hookEventName`,
/// then payload shape (`toolCall` => `PostToolUse`, `terminationReason`/`executionNum` => `Stop`,
/// else `PreInvocation`).
pub fn resolve_hook_event(explicit: Option<HookEventKind>, payload: &HookPayload) -> HookEventKind {
    if let Some(ev) = explicit {
        return ev;
    }
    if let Ok(ev) = payload.hook_event_name.trim().parse::<HookEventKind>() {
        return ev;
    }
    if payload.tool_call.is_some() {
        return HookEventKind::PostToolUse;
    }
    if payload
        .termination_reason
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || payload.execution_num.is_some()
    {
        return HookEventKind::Stop;
    }
    HookEventKind::PreInvocation
}

fn repo_has_auto_daemon_enabled(repo_root: &Path) -> bool {
    let cfg_path = crate::config::repo_config_path(repo_root);
    let Ok(raw) = fs::read_to_string(cfg_path) else {
        return false;
    };
    raw.lines().any(|line| {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        let Some((key, val)) = trimmed.split_once('=') else {
            return false;
        };
        key.trim() == "auto_daemon" && val.trim() == "true"
    })
}

fn spawn_auto_daemon_detached(repo_root: &Path, runtime_dir_override: Option<&Path>) {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("quotanap"));
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon")
        .arg("start")
        .arg("-d")
        .arg(repo_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(rt) = runtime_dir_override {
        cmd.arg("--runtime-dir").arg(rt);
    }
    let _ = cmd.spawn();
}

fn pass_through_response(event: Option<HookEventKind>) -> Value {
    if event == Some(HookEventKind::PreToolUse) {
        json!({ "decision": "allow" })
    } else {
        json!({})
    }
}

/// Executes the synchronous `quotanap hook` dispatcher without starting Tokio or spawning `agy`.
/// Always returns a non-blocking pass-through (`{}` or `{"decision":"allow"}` for `PreToolUse`)
/// on `QUOTANAP_MANAGED`, malformed stdin, unwatched repos, or IPC errors.
pub fn run_hook_sync(
    raw_stdin: &str,
    explicit_event: Option<HookEventKind>,
    runtime_dir_override: Option<&Path>,
) -> Value {
    if is_managed_env() {
        return pass_through_response(explicit_event);
    }

    let runtime_dir = ipc::resolve_runtime_dir(runtime_dir_override);
    let has_sockets = crate::ipc::has_any_watcher_socket(&runtime_dir);

    let payload: HookPayload = if raw_stdin.trim().is_empty() {
        if !has_sockets {
            return pass_through_response(explicit_event);
        }
        HookPayload::default()
    } else {
        match serde_json::from_str(raw_stdin) {
            Ok(parsed) => parsed,
            Err(_) => return pass_through_response(explicit_event),
        }
    };

    let event = resolve_hook_event(explicit_event, &payload);

    let socket_path = if has_sockets {
        ipc::discover_watcher_socket(&runtime_dir, Some(&payload.cwd), &payload.workspace_paths)
    } else {
        None
    };

    let Some(socket_path) = socket_path else {
        let cwd = payload.cwd.trim();
        if !cwd.is_empty() {
            let repo_path = Path::new(cwd);
            if repo_has_auto_daemon_enabled(repo_path) {
                spawn_auto_daemon_detached(repo_path, runtime_dir_override);
            }
        }
        return pass_through_response(Some(event));
    };

    let payload_value = match serde_json::to_value(&payload) {
        Ok(v) => v,
        Err(_) => return pass_through_response(Some(event)),
    };
    let request = IpcRequest::Hook {
        event,
        payload: payload_value,
    };

    match ipc::query_watcher_sync(&socket_path, &request, ipc::DEFAULT_IPC_TIMEOUT) {
        Ok(resp) if resp.is_object() => resp,
        _ => pass_through_response(Some(event)),
    }
}

/// Evaluates a `PreInvocation` hook payload and returns the JSON object to print to stdout.
/// Always fails open (`{}`) on errors so a hook issue can never brick an IDE session.
pub async fn run_pre_invocation_hook(input: &PreInvocationInput, cfg: &HookConfig) -> Value {
    if is_managed_env() {
        return json!({});
    }
    evaluate_pre_invocation_inner(input, cfg, Utc::now()).await
}

pub async fn evaluate_pre_invocation_inner(
    input: &PreInvocationInput,
    cfg: &HookConfig,
    now: DateTime<Utc>,
) -> Value {
    if cfg.thresholds.validate().is_err() {
        return json!({});
    }

    let usage_data = match load_usage_cache(&cfg.cache_dir, cfg.cache_ttl_secs, now) {
        Some(cached) => cached,
        None => match fetch_usage(&cfg.agy_bin, 10, false).await {
            Ok(fresh) => {
                save_usage_cache(&cfg.cache_dir, now, &fresh);
                fresh
            }
            Err(err) => {
                eprintln!("[quotanap hook] usage poll failed (failing open): {err:#}");
                return json!({});
            }
        },
    };

    let model = if input.model_name.trim().is_empty() {
        "gemini-4-neon-medium"
    } else {
        input.model_name.as_str()
    };
    let group_name = model_to_group_name(model);
    let eval = match evaluate_group(&usage_data, group_name, cfg.thresholds, now) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("[quotanap hook] group evaluation failed (failing open): {err:#}");
            return json!({});
        }
    };

    let conv_key = if input.conversation_id.trim().is_empty() {
        "default".to_string()
    } else {
        input.conversation_id.clone()
    };
    let mut store = load_hook_state(&cfg.cache_dir);
    let entry = store.conversations.entry(conv_key).or_default();
    entry.last_seen_epoch = now.timestamp();

    let pct = eval.remaining_fraction * 100.0;
    let reset = eval.resume_at.to_rfc3339();
    let handoff_path = if input.cwd.trim().is_empty() {
        ".quotanap/handoff.json".to_string()
    } else {
        Path::new(&input.cwd)
            .join(".quotanap/handoff.json")
            .display()
            .to_string()
    };

    match eval.zone {
        QuotaZone::Green => {
            if entry.red_hits > 0 {
                entry.red_hits = 0;
                save_hook_state(&cfg.cache_dir, &mut store);
            }
            json!({})
        }
        QuotaZone::Yellow => {
            if entry.warned_yellow {
                return json!({});
            }
            entry.warned_yellow = true;
            save_hook_state(&cfg.cache_dir, &mut store);
            let msg = format!(
                "[quotanap] Quota is in the yellow zone ({pct:.1}% remaining on {bucket}, resets around {reset}). Finish your current unit cleanly, avoid spawning new heavy subagents or broad repo searches, and be ready to checkpoint to `{handoff_path}`.",
                bucket = eval.constraining_bucket,
            );
            inject_system_message(&msg)
        }
        QuotaZone::Red => {
            let hit = entry.red_hits;
            entry.red_hits = entry.red_hits.saturating_add(1);
            save_hook_state(&cfg.cache_dir, &mut store);

            if hit == 0 {
                let msg = format!(
                    "[quotanap] Quota is in the RED zone ({pct:.1}% remaining on {bucket}, resets around {reset}). \
                     STOP starting new work immediately and do NOT spawn subagents. \
                     Within the next {grace} turn(s): \
                     (1) Write a valid v1 handoff file to `{handoff_path}` containing `version: 1`, `task_id`, `goal`, `current_phase`, `completed_steps`, `working_set`, `next_action`, `blockers`, `completed: false`; \
                     (2) If inside a git repo, create a WIP checkpoint commit on a non-main branch; \
                     (3) Stop cleanly and tell the user they can resume with `/quotanap` in the IDE or `quotanap -d <repo>` once quota refreshes. \
                     If execution continues past the grace window, quotanap will hard-terminate the loop to protect remaining quota.",
                    bucket = eval.constraining_bucket,
                    grace = cfg.red_grace_turns.max(1),
                );
                inject_system_message(&msg)
            } else if hit <= cfg.red_grace_turns {
                json!({})
            } else {
                let msg = format!(
                    "[quotanap] Hard-stopped session in RED quota zone ({pct:.1}% remaining on {}, resets around {reset}) after grace window to prevent token waste. Resume with `/quotanap` or `quotanap -d <repo>`.",
                    eval.constraining_bucket
                );
                terminate_hook_response(&msg)
            }
        }
    }
}

fn format_hook_command_for_platform(
    exe_path: &str,
    event: HookEventKind,
    red_grace_turns: u32,
    is_windows: bool,
) -> String {
    let exe_part = if is_windows {
        let is_safe_unquoted = !exe_path.is_empty()
            && exe_path.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '\\' | '/' | ':' | '.' | '_' | '-')
            });
        if is_safe_unquoted {
            exe_path.to_string()
        } else {
            format!("\"{}\"", exe_path.replace('"', "\\\""))
        }
    } else {
        let is_safe_unquoted = !exe_path.is_empty()
            && exe_path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-'));
        if is_safe_unquoted {
            exe_path.to_string()
        } else {
            format!("'{}'", exe_path.replace('\'', "'\\''"))
        }
    };
    format!("{exe_part} hook --event {event} --red-grace-turns {red_grace_turns}")
}

fn format_hook_command(exe_path: &str, event: HookEventKind, red_grace_turns: u32) -> String {
    format_hook_command_for_platform(exe_path, event, red_grace_turns, cfg!(windows))
}

#[cfg(not(unix))]
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Backs up `<config_dir>/hooks.json` to `<config_dir>/hooks.json.bak` if `hooks.json` exists
/// and either `hooks.json.bak` does not yet exist or `hooks.json` does not yet contain
/// `"quotanap"` hooks (so re-running `quotanap init` never clobbers the pre-quotanap backup).
pub fn backup_hooks_file_if_needed(config_dir: &Path) -> Result<Option<PathBuf>> {
    let hooks_path = config_dir.join("hooks.json");
    if !hooks_path.is_file() {
        return Ok(None);
    }
    let bak_path = config_dir.join("hooks.json.bak");
    let raw = fs::read_to_string(&hooks_path)
        .with_context(|| format!("failed to read {}", hooks_path.display()))?;
    let contains_quotanap = if raw.trim().is_empty() {
        false
    } else {
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.as_object().map(|m| m.contains_key("quotanap")))
            .unwrap_or(false)
    };
    if !bak_path.exists() || !contains_quotanap {
        fs::copy(&hooks_path, &bak_path).with_context(|| {
            format!(
                "failed to back up {} -> {}",
                hooks_path.display(),
                bak_path.display()
            )
        })?;
        return Ok(Some(bak_path));
    }
    Ok(None)
}

/// Installs the global `/quotanap` skill symlink and (optionally) merges the `PreInvocation`,
/// `PostToolUse`, `PostInvocation`, and `Stop` hook entries under `"quotanap"` in
/// `<config_dir>/hooks.json` without clobbering existing hooks.
pub fn install_ide_in_dir(
    config_dir: &Path,
    skill_src: Option<&Path>,
    exe_path: &str,
    install_hook: bool,
    red_grace_turns: u32,
    _cache_ttl_secs: u64,
    keep_cache_warm: bool,
) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    fs::create_dir_all(config_dir)?;

    let installed_skill = if let Some(src) = skill_src {
        let skills_dir = config_dir.join("skills");
        fs::create_dir_all(&skills_dir)?;
        let dst = skills_dir.join("quotanap");
        if dst.symlink_metadata().is_ok() {
            if dst.is_dir() && !dst.symlink_metadata()?.file_type().is_symlink() {
                fs::remove_dir_all(&dst)?;
            } else {
                fs::remove_file(&dst)?;
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(src, &dst)
            .with_context(|| format!("failed to symlink {} -> {}", src.display(), dst.display()))?;
        #[cfg(not(unix))]
        copy_dir_recursive(src, &dst)
            .with_context(|| format!("failed to copy {} -> {}", src.display(), dst.display()))?;
        Some(dst)
    } else {
        None
    };

    let installed_hooks = if install_hook {
        let hooks_path = config_dir.join("hooks.json");
        let mut root: Map<String, Value> = if hooks_path.exists() {
            let raw = fs::read_to_string(&hooks_path)
                .with_context(|| format!("failed to read {}", hooks_path.display()))?;
            if raw.trim().is_empty() {
                Map::new()
            } else {
                let parsed: Value = serde_json::from_str(&raw).with_context(|| {
                    format!("failed to parse existing {}", hooks_path.display())
                })?;
                match parsed {
                    Value::Null => Map::new(),
                    Value::Object(map) => map,
                    other => {
                        let kind = match other {
                            Value::Bool(_) => "boolean",
                            Value::Number(_) => "number",
                            Value::String(_) => "string",
                            Value::Array(_) => "array",
                            Value::Null | Value::Object(_) => unreachable!(),
                        };
                        anyhow::bail!(
                            "existing {} must be a JSON object (or null/empty), found {kind}",
                            hooks_path.display()
                        );
                    }
                }
            }
        } else {
            Map::new()
        };

        let pre_cmd = format_hook_command(exe_path, HookEventKind::PreInvocation, red_grace_turns);
        let post_tool_cmd =
            format_hook_command(exe_path, HookEventKind::PostToolUse, red_grace_turns);
        let post_inv_cmd =
            format_hook_command(exe_path, HookEventKind::PostInvocation, red_grace_turns);
        let stop_cmd = format_hook_command(exe_path, HookEventKind::Stop, red_grace_turns);

        let mut quotanap_hooks = Map::new();
        quotanap_hooks.insert(
            "PreInvocation".to_string(),
            json!([
                {
                    "type": "command",
                    "command": pre_cmd,
                    "timeout": 15
                }
            ]),
        );
        if keep_cache_warm {
            let pre_tool_cmd =
                format_hook_command(exe_path, HookEventKind::PreToolUse, red_grace_turns);
            quotanap_hooks.insert(
                "PreToolUse".to_string(),
                json!([
                    {
                        "matcher": "run_command",
                        "hooks": [
                            {
                                "type": "command",
                                "command": pre_tool_cmd,
                                "timeout": 15
                            }
                        ]
                    }
                ]),
            );
        }
        quotanap_hooks.insert(
            "PostToolUse".to_string(),
            json!([
                {
                    "matcher": "*",
                    "hooks": [
                        {
                            "type": "command",
                            "command": post_tool_cmd,
                            "timeout": 15
                        }
                    ]
                }
            ]),
        );
        quotanap_hooks.insert(
            "PostInvocation".to_string(),
            json!([
                {
                    "type": "command",
                    "command": post_inv_cmd,
                    "timeout": 15
                }
            ]),
        );
        quotanap_hooks.insert(
            "Stop".to_string(),
            json!([
                {
                    "type": "command",
                    "command": stop_cmd,
                    "timeout": 15
                }
            ]),
        );

        root.insert("quotanap".to_string(), Value::Object(quotanap_hooks));
        write_json_atomic(&hooks_path, &Value::Object(root))?;
        Some(hooks_path)
    } else {
        None
    };

    Ok((installed_skill, installed_hooks))
}

/// Removes the global `/quotanap` skill symlink and the `"quotanap"` entry from `hooks.json`,
/// preserving all other user hooks.
pub fn uninstall_ide_in_dir(config_dir: &Path) -> Result<(bool, bool)> {
    let mut removed_skill = false;
    let skill_dst = config_dir.join("skills").join("quotanap");
    if let Ok(meta) = skill_dst.symlink_metadata() {
        if meta.file_type().is_symlink() || meta.is_file() {
            fs::remove_file(&skill_dst)?;
        } else {
            fs::remove_dir_all(&skill_dst)?;
        }
        removed_skill = true;
    }

    let mut removed_hook = false;
    let hooks_path = config_dir.join("hooks.json");
    if hooks_path.exists() {
        let raw = fs::read_to_string(&hooks_path)?;
        if let Ok(mut root) = serde_json::from_str::<Map<String, Value>>(&raw)
            && root.remove("quotanap").is_some()
        {
            write_json_atomic(&hooks_path, &Value::Object(root))?;
            removed_hook = true;
        }
    }

    Ok((removed_skill, removed_hook))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    fn write_mock_agy(dir: &Path, remaining: f64) -> PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("mock-agy.sh");
        let tmp_p = dir.join(format!(
            ".mock-agy.{}.{}.tmp",
            std::process::id(),
            HOOK_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let body = format!(
            r#"#!/usr/bin/env bash
cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":{remaining},"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
"#
        );
        {
            let mut f = fs::File::create(&tmp_p).unwrap();
            f.write_all(body.as_bytes()).unwrap();
            f.sync_all().unwrap();
        }
        let mut perms = fs::metadata(&tmp_p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tmp_p, perms).unwrap();
        fs::rename(&tmp_p, &p).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        p
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn yellow_warns_once_and_uses_cache() {
        let tmp = TempDir::new().unwrap();
        let mock = write_mock_agy(tmp.path(), 0.15);
        let cfg = HookConfig {
            thresholds: QuotaThresholds::default(),
            cache_ttl_secs: 60,
            red_grace_turns: 2,
            agy_bin: mock.display().to_string(),
            cache_dir: tmp.path().join("cache"),
        };
        let input = PreInvocationInput {
            conversation_id: "conv-1".to_string(),
            cwd: "/tmp/repo".to_string(),
            model_name: "gemini-4-neon-medium".to_string(),
            invocation_num: 1,
            hook_event_name: "PreInvocation".to_string(),
        };
        let now = DateTime::parse_from_rfc3339("2026-12-05T13:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let first = evaluate_pre_invocation_inner(&input, &cfg, now).await;
        assert!(first.get("injectSteps").is_some());

        // Remove mock binary to prove second call hits the 60s cache and deduplicates
        fs::remove_file(&mock).unwrap();
        let second = evaluate_pre_invocation_inner(&input, &cfg, now).await;
        assert_eq!(second, json!({}));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn red_gives_grace_turns_then_hard_terminates() {
        let tmp = TempDir::new().unwrap();
        let mock = write_mock_agy(tmp.path(), 0.04);
        let cfg = HookConfig {
            thresholds: QuotaThresholds::default(),
            cache_ttl_secs: 60,
            red_grace_turns: 2,
            agy_bin: mock.display().to_string(),
            cache_dir: tmp.path().join("cache"),
        };
        let input = PreInvocationInput {
            conversation_id: "conv-red".to_string(),
            cwd: "/tmp/repo".to_string(),
            model_name: "gemini-4-neon-medium".to_string(),
            invocation_num: 1,
            hook_event_name: "PreInvocation".to_string(),
        };
        let now = DateTime::parse_from_rfc3339("2026-12-05T13:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // Hit 0: soft checkpoint instruction
        let r0 = evaluate_pre_invocation_inner(&input, &cfg, now).await;
        assert!(r0.get("injectSteps").is_some());
        assert!(r0.get("terminationBehavior").is_none());

        // Hits 1 and 2: grace turns
        assert_eq!(
            evaluate_pre_invocation_inner(&input, &cfg, now).await,
            json!({})
        );
        assert_eq!(
            evaluate_pre_invocation_inner(&input, &cfg, now).await,
            json!({})
        );

        // Hit 3: hard terminate backstop
        let r3 = evaluate_pre_invocation_inner(&input, &cfg, now).await;
        assert_eq!(r3["terminationBehavior"], "terminate");
        assert!(r3.get("userMessage").is_none());
        assert!(
            r3["injectSteps"][0]["errorMessage"]["userMessage"]
                .as_str()
                .is_some_and(|s| s.contains("Hard-stopped"))
        );
    }

    #[test]
    fn install_and_uninstall_preserve_existing_hooks() {
        let tmp = TempDir::new().unwrap();
        let skill_src = tmp.path().join("src-skill");
        fs::create_dir_all(&skill_src).unwrap();
        fs::write(skill_src.join("SKILL.md"), "# test\n").unwrap();

        let cfg_dir = tmp.path().join("gemini-cfg");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("hooks.json"),
            r#"{"other-hook":{"Stop":[{"type":"command","command":"echo hi"}]}}"#,
        )
        .unwrap();

        let (skill, hooks) = install_ide_in_dir(
            &cfg_dir,
            Some(&skill_src),
            "/bin/quotanap",
            true,
            2,
            60,
            false,
        )
        .unwrap();
        assert!(skill.unwrap().exists());
        let hooks_val: Value =
            serde_json::from_str(&fs::read_to_string(hooks.unwrap()).unwrap()).unwrap();
        assert!(hooks_val.get("other-hook").is_some());

        let q = &hooks_val["quotanap"];
        assert_eq!(
            q["PreInvocation"][0]["command"],
            "/bin/quotanap hook --event PreInvocation --red-grace-turns 2"
        );
        assert_eq!(q["PreInvocation"][0]["type"], "command");
        assert_eq!(q["PreInvocation"][0]["timeout"], 15);

        assert_eq!(q["PostToolUse"][0]["matcher"], "*");
        assert_eq!(
            q["PostToolUse"][0]["hooks"][0]["command"],
            "/bin/quotanap hook --event PostToolUse --red-grace-turns 2"
        );
        assert_eq!(q["PostToolUse"][0]["hooks"][0]["type"], "command");
        assert_eq!(q["PostToolUse"][0]["hooks"][0]["timeout"], 15);

        assert_eq!(
            q["PostInvocation"][0]["command"],
            "/bin/quotanap hook --event PostInvocation --red-grace-turns 2"
        );
        assert_eq!(
            q["Stop"][0]["command"],
            "/bin/quotanap hook --event Stop --red-grace-turns 2"
        );

        let (rm_skill, rm_hook) = uninstall_ide_in_dir(&cfg_dir).unwrap();
        assert!(rm_skill);
        assert!(rm_hook);
        let after: Value =
            serde_json::from_str(&fs::read_to_string(cfg_dir.join("hooks.json")).unwrap()).unwrap();
        assert!(after.get("other-hook").is_some());
        assert!(after.get("quotanap").is_none());
    }

    #[test]
    fn hook_payload_parses_camel_and_snake_case_and_preserves_extra() {
        let camel = r#"{
            "conversationId": "c-1",
            "cwd": "/repo",
            "workspacePaths": ["/repo", "/repo2"],
            "modelName": "gemini-4-neon-medium",
            "hookEventName": "PostToolUse",
            "invocationNum": 3,
            "stepIdx": 7,
            "toolCall": {"name": "bash", "args": {"cmd": "ls"}},
            "error": {"message": "boom"},
            "result": {"ok": false},
            "executionNum": 1,
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true,
            "continuationActive": false,
            "customTag": "keep-me"
        }"#;
        let p1: HookPayload = serde_json::from_str(camel).unwrap();
        assert_eq!(p1.conversation_id, "c-1");
        assert_eq!(p1.workspace_paths, vec!["/repo", "/repo2"]);
        assert_eq!(p1.step_idx, Some(7));
        assert_eq!(p1.fully_idle, Some(true));
        assert_eq!(p1.continuation_active, Some(false));
        assert_eq!(p1.extra.get("customTag"), Some(&json!("keep-me")));

        let snake = r#"{
            "conversation_id": "c-2",
            "workspace_paths": ["/ws"],
            "model_name": "claude-sonnet",
            "hook_event_name": "Stop",
            "invocation_num": 2,
            "step_idx": 4,
            "tool_call": {"name": "read"},
            "tool_result": {"ok": true},
            "execution_num": 9,
            "termination_reason": "ERROR",
            "fully_idle": false,
            "continuation_active": true
        }"#;
        let p2: HookPayload = serde_json::from_str(snake).unwrap();
        assert_eq!(p2.conversation_id, "c-2");
        assert_eq!(p2.workspace_paths, vec!["/ws"]);
        assert_eq!(p2.model_name, "claude-sonnet");
        assert_eq!(p2.hook_event_name, "Stop");
        assert_eq!(p2.execution_num, Some(9));
        assert_eq!(p2.termination_reason.as_deref(), Some("ERROR"));
        assert!(p2.result.is_some());
    }

    #[test]
    fn resolve_hook_event_follows_precedence_rules() {
        let mut p = HookPayload {
            hook_event_name: "PostInvocation".to_string(),
            tool_call: Some(json!({"name": "edit"})),
            termination_reason: Some("NO_TOOL_CALL".to_string()),
            ..Default::default()
        };
        // 1. Explicit --event wins
        assert_eq!(
            resolve_hook_event(Some(HookEventKind::Stop), &p),
            HookEventKind::Stop
        );
        // 2. hookEventName wins over shape
        assert_eq!(resolve_hook_event(None, &p), HookEventKind::PostInvocation);
        // 3. toolCall shape wins over Stop shape
        p.hook_event_name.clear();
        assert_eq!(resolve_hook_event(None, &p), HookEventKind::PostToolUse);
        // 4. terminationReason / executionNum -> Stop
        p.tool_call = None;
        assert_eq!(resolve_hook_event(None, &p), HookEventKind::Stop);
        // 5. Fallback -> PreInvocation
        p.termination_reason = None;
        assert_eq!(resolve_hook_event(None, &p), HookEventKind::PreInvocation);
    }

    #[test]
    fn run_hook_sync_fails_open_on_malformed_json_unwatched_and_stale_socket() {
        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        fs::create_dir_all(&rt_dir).unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();

        // Malformed stdin JSON -> {}
        assert_eq!(run_hook_sync("{not valid", None, Some(&rt_dir)), json!({}));

        // Unwatched repo -> {}
        let payload = serde_json::to_string(&json!({
            "conversationId": "c1",
            "cwd": repo.display().to_string()
        }))
        .unwrap();
        assert_eq!(run_hook_sync(&payload, None, Some(&rt_dir)), json!({}));

        // Stale socket (ECONNREFUSED after listener drops) -> {}
        let sock = ipc::watch_socket_path(&rt_dir, &repo);
        {
            let mut listener = ipc::LocalIpcListener::bind(&sock).unwrap();
            listener.do_not_reclaim_on_drop();
        }
        assert!(sock.exists());
        assert_eq!(run_hook_sync(&payload, None, Some(&rt_dir)), json!({}));
    }

    #[cfg(unix)]
    #[test]
    fn install_ide_quotes_shell_metacharacters_and_passes_sh_execution() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let weird_dir = tmp.path().join("dir'with $pecial space");
        fs::create_dir_all(&weird_dir).unwrap();
        let fake_bin = weird_dir.join("quotanap");
        {
            use std::io::Write;
            let mut f = fs::File::create(&fake_bin).unwrap();
            f.write_all(b"#!/usr/bin/env bash\necho '{\"ok\":true}'\n")
                .unwrap();
            f.sync_all().unwrap();
        }
        let mut perms = fs::metadata(&fake_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_bin, perms).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));

        let cfg_dir = tmp.path().join("cfg");
        let (_, hooks_path) = install_ide_in_dir(
            &cfg_dir,
            None,
            fake_bin.to_str().unwrap(),
            true,
            2,
            60,
            false,
        )
        .unwrap();
        let hooks_val: Value =
            serde_json::from_str(&fs::read_to_string(hooks_path.unwrap()).unwrap()).unwrap();
        let cmd = hooks_val["quotanap"]["PreInvocation"][0]["command"]
            .as_str()
            .unwrap();
        assert!(cmd.starts_with('\''), "expected single-quoted exe: {cmd}");
        assert!(
            cmd.contains("'\\''"),
            "expected escaped single quote: {cmd}"
        );

        let out = std::process::Command::new("bash")
            .args(["-c", cmd])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "quoted command failed under bash -c: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            r#"{"ok":true}"#
        );
    }

    #[test]
    fn install_ide_handles_empty_null_and_rejects_non_object_hooks_json() {
        let tmp = TempDir::new().unwrap();

        for (name, seed) in [("empty", ""), ("whitespace", "   \n\t "), ("null", "null")] {
            let cfg_dir = tmp.path().join(name);
            fs::create_dir_all(&cfg_dir).unwrap();
            fs::write(cfg_dir.join("hooks.json"), seed).unwrap();

            let (_, hooks_path) =
                install_ide_in_dir(&cfg_dir, None, "/bin/quotanap", true, 2, 60, false).unwrap();
            let v: Value =
                serde_json::from_str(&fs::read_to_string(hooks_path.unwrap()).unwrap()).unwrap();
            assert!(v.is_object(), "{name} should recover to object");
            assert!(
                v.get("quotanap").is_some(),
                "{name} should register quotanap"
            );
        }

        for (name, seed) in [
            ("array", "[1, 2]"),
            ("string", "\"hello\""),
            ("number", "42"),
            ("bool", "true"),
        ] {
            let cfg_dir = tmp.path().join(name);
            fs::create_dir_all(&cfg_dir).unwrap();
            let hooks_path = cfg_dir.join("hooks.json");
            fs::write(&hooks_path, seed).unwrap();

            let err = install_ide_in_dir(&cfg_dir, None, "/bin/quotanap", true, 2, 60, false)
                .expect_err("non-object hooks.json must fail");
            assert!(
                err.to_string().contains("must be a JSON object"),
                "unexpected error for {name}: {err:#}"
            );
            assert_eq!(
                fs::read_to_string(&hooks_path).unwrap(),
                seed,
                "original {name} hooks.json must not be corrupted"
            );
        }

        // Stale broken symlink (or regular file on non-Unix) at skills/quotanap must be replaced cleanly
        let stale_cfg = tmp.path().join("stale_skill");
        let skills_dir = stale_cfg.join("skills");
        fs::create_dir_all(&skills_dir).unwrap();
        let skill_dst = skills_dir.join("quotanap");
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("missing-skill-src"), &skill_dst).unwrap();
        #[cfg(not(unix))]
        fs::write(&skill_dst, "stale file").unwrap();

        let new_src = tmp.path().join("new-skill-src");
        fs::create_dir_all(&new_src).unwrap();
        fs::write(new_src.join("SKILL.md"), "# skill\n").unwrap();

        let (installed_skill, _) = install_ide_in_dir(
            &stale_cfg,
            Some(&new_src),
            "/bin/quotanap",
            false,
            2,
            60,
            false,
        )
        .unwrap();
        let installed_path = installed_skill.unwrap();
        #[cfg(unix)]
        assert_eq!(fs::read_link(&installed_path).unwrap(), new_src);
        #[cfg(not(unix))]
        assert!(installed_path.join("SKILL.md").is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn yellow_oscillating_through_green_warns_at_most_once_per_session() {
        let tmp = TempDir::new().unwrap();
        let mock_yellow = write_mock_agy(tmp.path(), 0.15);
        let cache_dir = tmp.path().join("cache");
        let cfg = HookConfig {
            thresholds: QuotaThresholds::default(),
            cache_ttl_secs: 0,
            red_grace_turns: 2,
            agy_bin: mock_yellow.display().to_string(),
            cache_dir: cache_dir.clone(),
        };
        let input = PreInvocationInput {
            conversation_id: "conv-osc".to_string(),
            cwd: "/tmp/repo".to_string(),
            model_name: "gemini-4-neon-medium".to_string(),
            invocation_num: 1,
            hook_event_name: "PreInvocation".to_string(),
        };
        let t0 = DateTime::parse_from_rfc3339("2026-12-05T13:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let first_yellow = evaluate_pre_invocation_inner(&input, &cfg, t0).await;
        assert!(first_yellow.get("injectSteps").is_some());

        // Move to Green at t0 + 10s
        let mock_green = write_mock_agy(tmp.path(), 0.70);
        let green_cfg = HookConfig {
            agy_bin: mock_green.display().to_string(),
            ..cfg.clone()
        };
        assert_eq!(
            evaluate_pre_invocation_inner(&input, &green_cfg, t0 + chrono::Duration::seconds(10))
                .await,
            json!({})
        );

        // Return to Yellow at t0 + 20s -> must NOT re-warn for same conversation
        let mock_yellow_2 = write_mock_agy(tmp.path(), 0.14);
        let yellow2_cfg = HookConfig {
            agy_bin: mock_yellow_2.display().to_string(),
            ..cfg
        };
        assert_eq!(
            evaluate_pre_invocation_inner(&input, &yellow2_cfg, t0 + chrono::Duration::seconds(20))
                .await,
            json!({})
        );

        // Fresh session still receives its 1x Yellow warning
        let new_session = PreInvocationInput {
            conversation_id: "conv-osc-fresh".to_string(),
            ..input
        };
        assert!(
            evaluate_pre_invocation_inner(
                &new_session,
                &yellow2_cfg,
                t0 + chrono::Duration::seconds(25)
            )
            .await
            .get("injectSteps")
            .is_some()
        );
    }

    #[test]
    fn backup_hooks_file_if_needed_preserves_pre_quotanap_backup_across_reruns() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("gemini-cfg");
        fs::create_dir_all(&cfg_dir).unwrap();

        // Missing hooks.json -> no backup created
        assert_eq!(backup_hooks_file_if_needed(&cfg_dir).unwrap(), None);
        assert!(!cfg_dir.join("hooks.json.bak").exists());

        // Pre-existing user hooks.json without quotanap -> backed up
        let original = r#"{"user-hook":{"Stop":[{"type":"command","command":"echo user"}]}}"#;
        fs::write(cfg_dir.join("hooks.json"), original).unwrap();
        let bak = backup_hooks_file_if_needed(&cfg_dir).unwrap().unwrap();
        assert_eq!(bak, cfg_dir.join("hooks.json.bak"));
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);

        // Merge quotanap hooks, then re-run backup -> must NOT clobber original backup
        install_ide_in_dir(&cfg_dir, None, "/bin/quotanap", true, 2, 60, false).unwrap();
        assert_eq!(backup_hooks_file_if_needed(&cfg_dir).unwrap(), None);
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);

        // If quotanap is uninstalled and user edits hooks.json, next backup captures new pre-quotanap state
        uninstall_ide_in_dir(&cfg_dir).unwrap();
        let edited = fs::read_to_string(cfg_dir.join("hooks.json")).unwrap();
        assert_eq!(
            backup_hooks_file_if_needed(&cfg_dir).unwrap(),
            Some(bak.clone())
        );
        assert_eq!(fs::read_to_string(&bak).unwrap(), edited);
    }

    #[test]
    fn format_hook_command_quotes_windows_and_unix_paths_correctly() {
        // Standard Windows path with drive letter and backslashes stays unquoted
        assert_eq!(
            format_hook_command_for_platform(
                r"C:\Users\alice\.cargo\bin\quotanap.exe",
                HookEventKind::PreInvocation,
                2,
                true,
            ),
            r"C:\Users\alice\.cargo\bin\quotanap.exe hook --event PreInvocation --red-grace-turns 2"
        );

        // Windows path with spaces uses Windows double quotes (never POSIX single quotes)
        assert_eq!(
            format_hook_command_for_platform(
                r"C:\Program Files\quotanap\quotanap.exe",
                HookEventKind::PostToolUse,
                3,
                true,
            ),
            r#""C:\Program Files\quotanap\quotanap.exe" hook --event PostToolUse --red-grace-turns 3"#
        );
        assert_eq!(
            format_hook_command_for_platform(
                r"C:\Users\Alice Smith\quotanap.exe",
                HookEventKind::Stop,
                2,
                true,
            ),
            r#""C:\Users\Alice Smith\quotanap.exe" hook --event Stop --red-grace-turns 2"#
        );

        // Embedded quotes on Windows are escaped cleanly
        assert_eq!(
            format_hook_command_for_platform(
                r#"C:\dir"name\quotanap.exe"#,
                HookEventKind::PostInvocation,
                2,
                true,
            ),
            r#""C:\dir\"name\quotanap.exe" hook --event PostInvocation --red-grace-turns 2"#
        );

        // Unix preserves exact POSIX single-quoting
        assert_eq!(
            format_hook_command_for_platform(
                "/usr/local/bin/quotanap",
                HookEventKind::PreInvocation,
                2,
                false,
            ),
            "/usr/local/bin/quotanap hook --event PreInvocation --red-grace-turns 2"
        );
        assert_eq!(
            format_hook_command_for_platform(
                "/tmp/dir with 'quote' space/quotanap",
                HookEventKind::PreInvocation,
                2,
                false,
            ),
            "'/tmp/dir with '\\''quote'\\'' space/quotanap' hook --event PreInvocation --red-grace-turns 2"
        );
    }
}
