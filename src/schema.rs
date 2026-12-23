use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const HANDOFF_SCHEMA_VERSION: u32 = 1;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct HandoffState {
    #[serde(default = "default_version")]
    pub version: u32,
    pub task_id: String,
    pub goal: String,
    pub current_phase: String,
    #[serde(default)]
    pub completed_steps: Vec<String>,
    #[serde(default)]
    pub working_set: Vec<String>,
    pub next_action: String,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub last_commit_sha: Option<String>,
    #[serde(default)]
    pub completed: bool,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub touched_file_hashes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_diff_shortstat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
}

fn default_version() -> u32 {
    HANDOFF_SCHEMA_VERSION
}

impl HandoffState {
    pub fn new(
        task_id: String,
        goal: String,
        current_phase: String,
        next_action: String,
        working_set: Vec<String>,
    ) -> Self {
        Self {
            version: HANDOFF_SCHEMA_VERSION,
            task_id,
            goal,
            current_phase,
            completed_steps: Vec::new(),
            working_set,
            next_action,
            blockers: Vec::new(),
            conversation_id: None,
            last_commit_sha: None,
            completed: false,
            updated_at: Utc::now(),
            excluded_secrets: Vec::new(),
            touched_file_hashes: BTreeMap::new(),
            git_branch: None,
            git_diff_shortstat: None,
            transcript_path: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != HANDOFF_SCHEMA_VERSION {
            bail!(
                "unsupported handoff schema version {} (expected {})",
                self.version,
                HANDOFF_SCHEMA_VERSION
            );
        }
        if self.task_id.trim().is_empty() {
            bail!("handoff.task_id must not be empty");
        }
        if self.goal.trim().is_empty() {
            bail!("handoff.goal must not be empty");
        }
        if !self.completed && self.next_action.trim().is_empty() {
            bail!("handoff.next_action must not be empty when task is not completed");
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read handoff file {}", path.display()))?;
        let state: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse handoff JSON {}", path.display()))?;
        state.validate()?;
        Ok(state)
    }

    /// Atomically writes handoff JSON via a sibling temp file + rename.
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let parent_dir = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create directory {}", parent.display()))?;
                parent
            }
            _ => Path::new("."),
        };
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or(Cow::Borrowed("handoff"));
        let pid = std::process::id();
        let epoch_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent_dir.join(format!(".{file_name}.{pid}.{epoch_nanos}.{seq}.tmp"));

        let pretty = serde_json::to_string_pretty(self)?;
        if let Err(err) = fs::write(&tmp_path, format!("{pretty}\n")) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err)
                .with_context(|| format!("failed to write temp handoff {}", tmp_path.display()));
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err)
                .with_context(|| format!("failed to atomically replace {}", path.display()));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct UsageSummary {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub thinking_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub num_turns: u32,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "status", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SupervisorOutcome {
    Completed {
        handoff: HandoffState,
        active_model: String,
        usage: UsageSummary,
    },
    Checkpointed {
        handoff: HandoffState,
        active_model: String,
        active_group: String,
        remaining_fraction: f64,
        usage: UsageSummary,
    },
    QuotaExhausted {
        handoff: HandoffState,
        group: String,
        constraining_bucket: String,
        remaining_fraction: f64,
        resume_at: DateTime<Utc>,
        #[serde(skip_serializing_if = "Option::is_none")]
        scheduled_unit: Option<String>,
    },
    CircuitTripped {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        stash_ref: Option<String>,
        handoff: HandoffState,
    },
    Failed {
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
}

/// Re-hashes only the recorded paths in `hashes` and returns paths whose SHA-256
/// digest changed or that no longer exist on disk.
pub fn detect_touched_file_drift(
    repo_root: &Path,
    hashes: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut drifted = Vec::new();
    for (rel_path, expected_hash) in hashes {
        let full_path = repo_root.join(rel_path);
        match crate::git::sha256_file_hex(&full_path) {
            Ok(actual_hash) if actual_hash.eq_ignore_ascii_case(expected_hash) => {}
            _ => drifted.push(rel_path.clone()),
        }
    }
    drifted
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn deserializes_legacy_handoff_without_new_optional_fields() {
        let legacy_json = r#"{
            "version": 1,
            "task_id": "t-1",
            "goal": "ship feature",
            "current_phase": "impl",
            "completed_steps": ["step 1"],
            "working_set": ["src/main.rs"],
            "next_action": "run tests",
            "blockers": [],
            "conversation_id": null,
            "last_commit_sha": "abc1234",
            "completed": false,
            "updated_at": "2026-01-01T00:00:00Z"
        }"#;

        let state: HandoffState = serde_json::from_str(legacy_json).unwrap();
        state.validate().unwrap();
        assert!(state.excluded_secrets.is_empty());
        assert!(state.touched_file_hashes.is_empty());
        assert_eq!(state.git_branch, None);
        assert_eq!(state.git_diff_shortstat, None);
        assert_eq!(state.transcript_path, None);

        // New empty/None fields should be omitted when serialized.
        let serialized = serde_json::to_string(&state).unwrap();
        assert!(!serialized.contains("excluded_secrets"));
        assert!(!serialized.contains("touched_file_hashes"));
        assert!(!serialized.contains("git_branch"));
        assert!(!serialized.contains("git_diff_shortstat"));
        assert!(!serialized.contains("transcript_path"));
    }

    #[test]
    fn detect_touched_file_drift_reports_modified_and_missing_only() {
        let tmp = TempDir::new().unwrap();
        let unchanged = tmp.path().join("unchanged.txt");
        let modified = tmp.path().join("modified.txt");
        let deleted = tmp.path().join("deleted.txt");
        let untracked = tmp.path().join("untracked.txt");

        fs::write(&unchanged, "alpha").unwrap();
        fs::write(&modified, "beta").unwrap();
        fs::write(&deleted, "gamma").unwrap();
        fs::write(&untracked, "delta").unwrap();

        let mut hashes = BTreeMap::new();
        hashes.insert(
            "unchanged.txt".to_string(),
            crate::git::sha256_file_hex(&unchanged).unwrap(),
        );
        hashes.insert(
            "modified.txt".to_string(),
            crate::git::sha256_file_hex(&modified).unwrap(),
        );
        hashes.insert(
            "deleted.txt".to_string(),
            crate::git::sha256_file_hex(&deleted).unwrap(),
        );

        fs::write(&modified, "beta-changed").unwrap();
        fs::remove_file(&deleted).unwrap();
        fs::write(&untracked, "delta-changed").unwrap();

        let drifted = detect_touched_file_drift(tmp.path(), &hashes);
        assert_eq!(
            drifted,
            vec!["deleted.txt".to_string(), "modified.txt".to_string()]
        );
    }
}
