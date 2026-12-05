use std::borrow::Cow;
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
