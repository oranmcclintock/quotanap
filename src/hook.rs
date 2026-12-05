use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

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
    let home = std::env::var("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join(".gemini").join("config"))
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

fn inject_system_message(msg: &str) -> Value {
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

/// Evaluates a `PreInvocation` hook payload and returns the JSON object to print to stdout.
/// Always fails open (`{}`) on errors so a hook issue can never brick an IDE session.
pub async fn run_pre_invocation_hook(input: &PreInvocationInput, cfg: &HookConfig) -> Value {
    if std::env::var_os(MANAGED_ENV_VAR).is_some() {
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
            if entry.warned_yellow || entry.red_hits > 0 {
                entry.warned_yellow = false;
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
                json!({
                    "terminationBehavior": "terminate",
                    "userMessage": format!(
                        "[quotanap] Hard-stopped session in RED quota zone ({pct:.1}% remaining on {}, resets around {reset}) after grace window to prevent token waste. Resume with `/quotanap` or `quotanap -d <repo>`.",
                        eval.constraining_bucket
                    )
                })
            }
        }
    }
}

/// Installs the global `/quotanap` skill symlink and (optionally) merges the `PreInvocation`
/// hook entry into `<config_dir>/hooks.json` without clobbering existing hooks.
pub fn install_ide_in_dir(
    config_dir: &Path,
    skill_src: Option<&Path>,
    exe_path: &str,
    install_hook: bool,
    red_grace_turns: u32,
    cache_ttl_secs: u64,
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
        Some(dst)
    } else {
        None
    };

    let installed_hooks = if install_hook {
        let hooks_path = config_dir.join("hooks.json");
        let mut root: Map<String, Value> = if hooks_path.exists() {
            let raw = fs::read_to_string(&hooks_path)
                .with_context(|| format!("failed to read {}", hooks_path.display()))?;
            serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse existing {}", hooks_path.display()))?
        } else {
            Map::new()
        };

        let cmd = format!(
            "{exe_path} hook --red-grace-turns {red_grace_turns} --cache-ttl-secs {cache_ttl_secs}"
        );
        root.insert(
            "quotanap".to_string(),
            json!({
                "PreInvocation": [
                    {
                        "type": "command",
                        "command": cmd,
                        "timeout": 15
                    }
                ]
            }),
        );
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
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn write_mock_agy(dir: &Path, remaining: f64) -> PathBuf {
        let p = dir.join("mock-agy.sh");
        let body = format!(
            r#"#!/usr/bin/env bash
cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":{remaining},"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
"#
        );
        fs::write(&p, body).unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    }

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

        let (skill, hooks) =
            install_ide_in_dir(&cfg_dir, Some(&skill_src), "/bin/quotanap", true, 2, 60).unwrap();
        assert!(skill.unwrap().exists());
        let hooks_val: Value =
            serde_json::from_str(&fs::read_to_string(hooks.unwrap()).unwrap()).unwrap();
        assert!(hooks_val.get("other-hook").is_some());
        assert!(hooks_val.get("quotanap").is_some());

        let (rm_skill, rm_hook) = uninstall_ide_in_dir(&cfg_dir).unwrap();
        assert!(rm_skill);
        assert!(rm_hook);
        let after: Value =
            serde_json::from_str(&fs::read_to_string(cfg_dir.join("hooks.json")).unwrap()).unwrap();
        assert!(after.get("other-hook").is_some());
        assert!(after.get("quotanap").is_none());
    }
}
