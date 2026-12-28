use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use interprocess::local_socket::tokio::{
    Listener as LocalIpcAsyncListener, Stream as LocalIpcAsyncStream,
};
use interprocess::local_socket::traits::tokio::Listener as _;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinSet;

use crate::config::BurnPolicyConfig;
use crate::git::sanitize_slug;
use crate::hook::{
    HookPayload, handle_pre_tool_use, inject_system_message, inject_user_markdown,
    is_run_command_daemon, terminate_hook_response,
};
use crate::ipc::{
    self, ControlAction, ControlResponse, HookEventKind, IpcRequest, WatcherMetadata,
};
use crate::planner::{
    MIN_RECORDED_WEEKLY_PCT, SprintRecord, WeeklyPacePlan, append_sprint_record,
    compute_weekly_plan, default_history_path, format_pace_badge, load_sprint_history,
};
use crate::quota::{
    GroupEvaluation, QuotaThresholds, QuotaZone, UsageData, compute_resume_at, evaluate_group,
    fetch_usage, model_to_group_name,
};
use crate::schema::HandoffState;
use crate::telemetry::{
    BurnTracker, EventRingBuffer, MAX_EVENTS, PCT_COMPARE_EPSILON, TelemetryEventKind,
    WatcherSnapshot, build_bucket_snapshots, eta_to_red_secs,
};
use crate::wake::{self, ResolvedWakeBackend, ResumeCmdSpec, WakeBackend};

const MAX_CONVERSATIONS: usize = 200;
const MAX_BURN_HISTORY: usize = 30;
const POST_STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const IPC_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;
const IPC_IO_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_MAX_POLL_BACKOFF_SECS: u64 = 900;
const POST_INVOCATION_MIN_POLL_SECS: i64 = 5;

pub(crate) fn compute_poll_delay(base_poll_secs: u64, consecutive_errors: u32) -> Duration {
    let base = base_poll_secs.max(1);
    if consecutive_errors == 0 {
        return Duration::from_secs(base);
    }
    let shift = consecutive_errors.saturating_sub(1).min(20);
    let mult = 1u64 << shift;
    let max_backoff = base.max(DEFAULT_MAX_POLL_BACKOFF_SECS);
    Duration::from_secs(base.saturating_mul(mult).min(max_backoff))
}

#[derive(Debug, Clone)]
pub struct WatcherConfig {
    pub repo_root: PathBuf,
    pub runtime_dir: Option<PathBuf>,
    pub agy_bin: String,
    pub notify_bin: Option<String>,
    pub systemd_dir: Option<PathBuf>,
    pub wake_dir: Option<PathBuf>,
    pub wake_backend: WakeBackend,
    pub poll_secs: u64,
    pub thresholds: QuotaThresholds,
    pub burn_policy: BurnPolicyConfig,
    pub cli_max_burn_rate: Option<f64>,
    pub cli_max_session_weekly_pct: Option<f64>,
    pub history_path: Option<PathBuf>,
    pub red_grace_turns: u32,
    pub model: String,
    pub fallback_model: Option<String>,
    pub on_checkpoint_cmd: Option<String>,
    pub dry_run: bool,
    pub keep_cache_warm: bool,
    pub compact_warn_bytes: u64,
    pub secret_denylist: Vec<String>,
    pub global_mode: bool,
}

impl WatcherConfig {
    pub fn new(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            runtime_dir: None,
            agy_bin: "agy".to_string(),
            notify_bin: None,
            systemd_dir: None,
            wake_dir: None,
            wake_backend: WakeBackend::Auto,
            poll_secs: 30,
            thresholds: QuotaThresholds::default(),
            burn_policy: BurnPolicyConfig::default(),
            cli_max_burn_rate: None,
            cli_max_session_weekly_pct: None,
            history_path: None,
            red_grace_turns: 2,
            model: "gemini-4-neon-medium".to_string(),
            fallback_model: None,
            on_checkpoint_cmd: None,
            dry_run: false,
            keep_cache_warm: crate::config::DEFAULT_KEEP_CACHE_WARM,
            compact_warn_bytes: crate::config::DEFAULT_COMPACT_WARN_BYTES,
            secret_denylist: crate::config::default_secret_denylist(),
            global_mode: false,
        }
    }

    pub fn effective_wake_target(&self) -> (ResolvedWakeBackend, Option<&Path>) {
        if self.wake_backend == WakeBackend::Auto
            && self.systemd_dir.is_some()
            && self.wake_dir.is_none()
        {
            (ResolvedWakeBackend::Systemd, self.systemd_dir.as_deref())
        } else {
            (
                self.wake_backend.resolve(),
                self.wake_dir.as_deref().or(self.systemd_dir.as_deref()),
            )
        }
    }
}

/// RAII guard that removes the watcher socket and metadata file on `Drop`.
#[derive(Debug)]
struct SocketGuard {
    socket_path: PathBuf,
    metadata_path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_file(&self.metadata_path);
    }
}

#[derive(Debug, Clone, Default)]
struct ConversationState {
    warned_yellow: bool,
    red_hits: u32,
    awaiting_handoff_stop: bool,
    terminated: bool,
    last_seen_epoch: i64,
    in_flight_commands: u32,
    last_in_flight_task_id: Option<String>,
    consecutive_heartbeats: u32,
    last_invocation_epoch: Option<i64>,
    last_transcript_bytes: Option<u64>,
    last_transcript_path: Option<String>,
    warned_compact: bool,
    last_model_name: Option<String>,
    repo_root: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct PostStopContext {
    repo_root: PathBuf,
    conversation_id: Option<String>,
    transcript_path: Option<String>,
    secret_denylist: Vec<String>,
    active_model: String,
    fallback_model: Option<String>,
    evaluation: Option<GroupEvaluation>,
    thresholds: QuotaThresholds,
    agy_bin: String,
    notify_bin: Option<String>,
    wake_backend: ResolvedWakeBackend,
    wake_dir: Option<PathBuf>,
    on_checkpoint_cmd: Option<String>,
    history_path: Option<PathBuf>,
    active_group: String,
    duration_secs: u64,
    session_five_hour_used_pct: f64,
    session_weekly_used_pct: f64,
    dry_run: bool,
}

struct WatcherState {
    cfg: WatcherConfig,
    started_at: DateTime<Utc>,
    sprint_history: Vec<SprintRecord>,
    latest_usage: Option<UsageData>,
    burn_tracker: BurnTracker,
    burn_history_x10: VecDeque<u64>,
    events: EventRingBuffer,
    conversations: HashMap<String, ConversationState>,
    watched_repos: BTreeSet<PathBuf>,
    active_conversation_id: Option<String>,
    active_model: String,
    manual_checkpoint_armed: bool,
    last_poll_at: Option<DateTime<Utc>>,
    last_poll_error: Option<String>,
    consecutive_poll_errors: u32,
    poll_in_flight: bool,
    last_poll_attempt_at: Option<DateTime<Utc>>,
    last_post_invocation_notify_at: Option<DateTime<Utc>>,
    snapshot_tx: watch::Sender<WatcherSnapshot>,
}

impl WatcherState {
    fn new(cfg: WatcherConfig, snapshot_tx: watch::Sender<WatcherSnapshot>) -> Self {
        let active_model = cfg.model.clone();
        let history_path = cfg
            .history_path
            .clone()
            .unwrap_or_else(default_history_path);
        let sprint_history = load_sprint_history(&history_path);
        Self {
            cfg,
            started_at: Utc::now(),
            sprint_history,
            latest_usage: None,
            burn_tracker: BurnTracker::new(),
            burn_history_x10: VecDeque::with_capacity(MAX_BURN_HISTORY),
            events: EventRingBuffer::new(MAX_EVENTS),
            conversations: HashMap::new(),
            watched_repos: BTreeSet::new(),
            active_conversation_id: None,
            active_model,
            manual_checkpoint_armed: false,
            last_poll_at: None,
            last_poll_error: None,
            consecutive_poll_errors: 0,
            poll_in_flight: false,
            last_poll_attempt_at: None,
            last_post_invocation_notify_at: None,
            snapshot_tx,
        }
    }

    fn current_poll_delay(&self) -> Duration {
        compute_poll_delay(self.cfg.poll_secs, self.consecutive_poll_errors)
    }

    fn is_stale_at(&self, now: DateTime<Utc>) -> bool {
        let Some(polled) = self.last_poll_at else {
            return false;
        };
        if self.last_poll_error.is_some() {
            return true;
        }
        let age_secs = (now - polled).num_seconds().max(0) as u64;
        age_secs > self.cfg.poll_secs.max(1).saturating_mul(3)
    }

    fn should_trigger_post_invocation_poll(&self, now: DateTime<Utc>) -> bool {
        if self.poll_in_flight || self.consecutive_poll_errors > 0 {
            return false;
        }
        let Some(last_attempt) = self.last_poll_attempt_at else {
            return false;
        };
        let most_recent = self
            .last_post_invocation_notify_at
            .map_or(last_attempt, |n| last_attempt.max(n));
        (now - most_recent) >= ChronoDuration::seconds(POST_INVOCATION_MIN_POLL_SECS)
    }

    fn push_event(
        &mut self,
        ts: DateTime<Utc>,
        kind: TelemetryEventKind,
        summary: impl Into<String>,
    ) {
        self.events.push(ts, kind, summary);
    }

    fn active_group(&self) -> &'static str {
        model_to_group_name(&self.active_model)
    }

    fn compute_active_weekly_plan(&self, now: DateTime<Utc>) -> Option<WeeklyPacePlan> {
        let usage = self.latest_usage.as_ref()?;
        let group = usage
            .groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(self.active_group()))?;
        let weekly = group
            .buckets
            .iter()
            .find(|b| b.window.eq_ignore_ascii_case("weekly"))?;
        let five_h = group
            .buckets
            .iter()
            .find(|b| b.window.eq_ignore_ascii_case("5h"))
            .map(|b| b.remaining_fraction * 100.0);
        Some(compute_weekly_plan(
            &group.name,
            weekly.remaining_fraction * 100.0,
            &weekly.reset_time,
            five_h,
            now,
            self.cfg.burn_policy.planned_sprints_per_week,
            &self.sprint_history,
        ))
    }

    fn evaluate_runtime_policy(&self, now: DateTime<Utc>) -> Option<RuntimePolicyEvaluation> {
        let usage = self.latest_usage.as_ref()?;
        let mut effective_burn_policy = self.cfg.burn_policy.clone();
        if effective_burn_policy.auto_pace_weekly
            && self.cfg.cli_max_session_weekly_pct.is_none()
            && let Some(plan) = self.compute_active_weekly_plan(now)
        {
            effective_burn_policy.max_session_weekly_pct = plan.recommended_session_weekly_pct;
        }
        evaluate_group_runtime_policy(
            usage,
            self.active_group(),
            &self.active_model,
            self.cfg.thresholds,
            &effective_burn_policy,
            self.cfg.cli_max_burn_rate,
            &self.burn_tracker,
            now,
        )
    }

    fn prune_conversations_if_needed(&mut self) {
        if self.conversations.len() <= MAX_CONVERSATIONS {
            return;
        }
        let mut entries: Vec<(String, i64)> = self
            .conversations
            .iter()
            .map(|(k, v)| (k.clone(), v.last_seen_epoch))
            .collect();
        entries.sort_by_key(|(_, ts)| *ts);
        let to_drop = entries.len().saturating_sub(MAX_CONVERSATIONS);
        for (k, _) in entries.into_iter().take(to_drop) {
            self.conversations.remove(&k);
        }
    }

    fn publish_snapshot(&self, now: DateTime<Utc>) {
        let active_group = self.active_group().to_string();
        let policy = self.evaluate_runtime_policy(now);
        let zone = policy.as_ref().map(|p| p.effective_zone);
        let dynamic_red_pct = policy
            .as_ref()
            .map_or(self.cfg.thresholds.red * 100.0, |p| p.dynamic_red_pct);
        let burn_rate_cap_pct_per_hr = policy.as_ref().map_or_else(
            || {
                self.cfg
                    .burn_policy
                    .effective_burn_rate_cap(&self.active_model, self.cfg.cli_max_burn_rate)
            },
            |p| p.burn_rate_cap_pct_per_hr,
        );
        let burn_rate_pct_per_hr = policy.as_ref().and_then(|p| p.burn_rate_pct_per_hr);
        let last_turn_delta_pct = policy
            .as_ref()
            .and_then(|p| p.last_turn_delta_pct)
            .or_else(|| self.burn_tracker.group_last_turn_delta_pct(&active_group));
        let session_weekly_delta_pct = policy.as_ref().and_then(|p| p.session_weekly_delta_pct);
        let max_session_weekly_pct = policy
            .as_ref()
            .map_or(self.cfg.burn_policy.max_session_weekly_pct, |p| {
                p.max_session_weekly_pct
            });
        let breaker_reason = policy.as_ref().and_then(|p| p.breaker_reason.clone());
        let pace_summary = self
            .compute_active_weekly_plan(now)
            .as_ref()
            .map(format_pace_badge);

        let (mut bucket_5h, bucket_weekly, mut buckets) = if let Some(ref usage) = self.latest_usage
        {
            build_bucket_snapshots(
                usage,
                &active_group,
                &self.burn_tracker,
                self.cfg.thresholds.red,
            )
        } else {
            (None, None, Vec::new())
        };

        let dyn_red_fraction = dynamic_red_pct / 100.0;
        if dyn_red_fraction > self.cfg.thresholds.red + PCT_COMPARE_EPSILON {
            if let Some(ref mut b5) = bucket_5h {
                b5.eta_to_red_secs =
                    eta_to_red_secs(b5.remaining_fraction, dyn_red_fraction, b5.burn_pct_per_min);
            }
            for b in &mut buckets {
                if b.window.eq_ignore_ascii_case("5h") {
                    b.eta_to_red_secs =
                        eta_to_red_secs(b.remaining_fraction, dyn_red_fraction, b.burn_pct_per_min);
                }
            }
        }

        let conv_state = self
            .active_conversation_id
            .as_deref()
            .and_then(|id| self.conversations.get(id));
        let active_red_hits = conv_state.map_or(0, |c| c.red_hits);
        let awaiting_handoff_stop = conv_state.is_some_and(|c| c.awaiting_handoff_stop);
        let terminated = conv_state.is_some_and(|c| c.terminated);
        let cache_warm_remaining_secs =
            conv_state.and_then(|c| c.last_invocation_epoch).map(|ts| {
                let elapsed = now.timestamp().saturating_sub(ts).max(0);
                (300 - elapsed).max(0)
            });
        let transcript_bytes = conv_state.and_then(|c| c.last_transcript_bytes);
        let is_stale = self.is_stale_at(now);

        let base_summary = if terminated {
            "terminated (hard backstop)".to_string()
        } else if self.manual_checkpoint_armed {
            "manual checkpoint armed".to_string()
        } else if awaiting_handoff_stop {
            format!(
                "checkpoint requested (grace {}/{})",
                active_red_hits, self.cfg.red_grace_turns
            )
        } else {
            match zone {
                Some(QuotaZone::Red) => {
                    if let Some(ref reason) = breaker_reason {
                        format!("RED zone ({reason})")
                    } else {
                        "RED zone".to_string()
                    }
                }
                Some(QuotaZone::Yellow) => "YELLOW zone".to_string(),
                Some(QuotaZone::Green) => "GREEN zone (watching)".to_string(),
                None if self.last_poll_error.is_some() => {
                    "poll error (awaiting first quota sample)".to_string()
                }
                None => "watching (awaiting first quota poll)".to_string(),
            }
        };
        let state_summary = if is_stale {
            format!("{base_summary} [STALE]")
        } else {
            base_summary
        };

        let snap = WatcherSnapshot {
            repo_root: self.cfg.repo_root.clone(),
            active_conversation_id: self.active_conversation_id.clone(),
            active_model: self.active_model.clone(),
            active_group,
            zone,
            bucket_5h,
            bucket_weekly,
            buckets,
            manual_checkpoint_armed: self.manual_checkpoint_armed,
            last_poll_at: self.last_poll_at,
            last_poll_error: self.last_poll_error.clone(),
            poll_secs: self.cfg.poll_secs.max(1),
            consecutive_poll_errors: self.consecutive_poll_errors,
            is_stale,
            burn_rate_pct_per_hr,
            burn_history_x10: self.burn_history_x10.iter().copied().collect(),
            burn_rate_cap_pct_per_hr,
            dynamic_red_pct,
            last_turn_delta_pct,
            session_weekly_delta_pct,
            max_session_weekly_pct,
            breaker_reason,
            pace_summary,
            recent_events: self.events.snapshot(),
            state_summary,
            yellow_threshold: self.cfg.thresholds.yellow,
            red_threshold: self.cfg.thresholds.red,
            red_grace_turns: self.cfg.red_grace_turns,
            active_red_hits,
            awaiting_handoff_stop,
            terminated,
            cache_warm_remaining_secs,
            transcript_bytes,
            global_mode: self.cfg.global_mode,
            active_repos_count: self.watched_repos.len(),
        };
        let _ = self.snapshot_tx.send(snap);
    }

    fn apply_poll_success(&mut self, data: UsageData, now: DateTime<Utc>) {
        self.consecutive_poll_errors = 0;
        self.last_poll_attempt_at = Some(now);
        self.burn_tracker.record_usage(&data, now);
        self.latest_usage = Some(data);
        self.last_poll_at = Some(now);
        self.last_poll_error = None;

        let policy = self.evaluate_runtime_policy(now);
        let active_group = self.active_group().to_string();
        let vel_opt = policy
            .as_ref()
            .and_then(|p| p.burn_rate_pct_per_hr)
            .or_else(|| {
                self.latest_usage.as_ref().and_then(|u| {
                    self.burn_tracker
                        .max_group_burn_rate_pct_per_hr(u, &active_group)
                })
            });
        if let Some(vel) = vel_opt
            && vel.is_finite()
        {
            if self.burn_history_x10.len() >= MAX_BURN_HISTORY {
                self.burn_history_x10.pop_front();
            }
            self.burn_history_x10
                .push_back((vel * 10.0).round().max(0.0) as u64);
        }

        let summary = if let Some(policy) = policy {
            let eval = &policy.eval;
            let burn_str = self
                .burn_tracker
                .burn_rate_pct_per_min(&eval.group, &eval.constraining_bucket)
                .map(|r| format!(" burn={r:.2}%/min"))
                .unwrap_or_default();
            format!(
                "{:?} {:.1}% on {}{burn_str}",
                eval.zone,
                eval.remaining_fraction * 100.0,
                eval.constraining_bucket
            )
        } else {
            "usage updated".to_string()
        };
        self.push_event(now, TelemetryEventKind::QuotaPoll, summary);
        self.publish_snapshot(now);
    }

    fn apply_poll_error(&mut self, err_msg: String, now: DateTime<Utc>) {
        self.consecutive_poll_errors = self.consecutive_poll_errors.saturating_add(1);
        self.last_poll_attempt_at = Some(now);
        self.last_poll_error = Some(err_msg.clone());
        let delay_secs = self.current_poll_delay().as_secs();
        let summary = format!(
            "{err_msg} (err #{}, retry in {}s)",
            self.consecutive_poll_errors, delay_secs
        );
        self.push_event(now, TelemetryEventKind::QuotaError, summary);
        self.publish_snapshot(now);
    }

    fn handle_hook(
        &mut self,
        event: HookEventKind,
        payload: HookPayload,
        now: DateTime<Utc>,
        poll_notify: &Notify,
    ) -> (Value, Option<PostStopContext>) {
        let conv_key = if payload.conversation_id.trim().is_empty() {
            "default".to_string()
        } else {
            let cid = payload.conversation_id.trim().to_string();
            self.active_conversation_id = Some(cid.clone());
            cid
        };

        if !payload.model_name.trim().is_empty() {
            self.active_model = payload.model_name.trim().to_string();
        }
        if let Some(tp) = payload
            .transcript_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            self.conversations
                .entry(conv_key.clone())
                .or_default()
                .last_transcript_path = Some(tp.to_string());
        }

        if self.cfg.global_mode {
            let resolved =
                crate::ipc::resolve_git_repo_root(Some(&payload.cwd), &payload.workspace_paths);
            if let Some(root) = resolved {
                self.conversations
                    .entry(conv_key.clone())
                    .or_default()
                    .repo_root = Some(root.clone());
                self.watched_repos.insert(root);
            }
        }

        let conv_repo_root: Option<PathBuf> = if self.cfg.global_mode {
            self.conversations
                .get(&conv_key)
                .and_then(|c| c.repo_root.clone())
        } else {
            Some(self.cfg.repo_root.clone())
        };
        let repo_prefix = if self.cfg.global_mode {
            conv_repo_root
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(|name| format!("[{name}] "))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let handoff_path = conv_repo_root
            .as_ref()
            .map(|r| r.join(".quotanap").join("handoff.json"));
        let handoff_path_display = handoff_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".quotanap/handoff.json".to_string());
        let resume_dir_display = conv_repo_root
            .as_deref()
            .unwrap_or(&self.cfg.repo_root)
            .display()
            .to_string();

        let mut post_stop_ctx = None;
        let response = match event {
            HookEventKind::PreInvocation => {
                self.burn_tracker.on_pre_invocation(now);
                let policy = self.evaluate_runtime_policy(now);
                let eval = policy.as_ref().map(|p| p.eval.clone());
                let eval_zone = policy.as_ref().map(|p| p.effective_zone);

                let turn_tag = payload
                    .invocation_num
                    .map(|n| format!(" turn={n}"))
                    .unwrap_or_default();
                self.push_event(
                    now,
                    TelemetryEventKind::PreInvocation,
                    format!(
                        "{repo_prefix}conv={conv_key} model={}{turn_tag}",
                        self.active_model
                    ),
                );

                // 0-token advisories (Ranks #3 & #4): model-switch thrash + /compact pre-TTL & bloat.
                let mut advisories: Vec<String> = Vec::new();
                let mut model_switch_event: Option<String> = None;
                let mut compact_event: Option<String> = None;
                {
                    let entry = self.conversations.entry(conv_key.clone()).or_default();
                    entry.consecutive_heartbeats = 0;
                    let idle_gap_secs = entry
                        .last_invocation_epoch
                        .map(|prev| now.timestamp().saturating_sub(prev));
                    entry.last_invocation_epoch = Some(now.timestamp());

                    let current_model = payload.model_name.trim();
                    if !current_model.is_empty() {
                        if let Some(ref prev) = entry.last_model_name
                            && prev != current_model
                        {
                            model_switch_event =
                                Some(format!("conv={conv_key} {prev} -> {current_model}"));
                            advisories.push(format!(
                                "[quotanap] Model switched mid-thread ({prev} -> {current_model}); prompt cache invalidated."
                            ));
                        }
                        entry.last_model_name = Some(current_model.to_string());
                    }

                    if let Some(path) = payload
                        .transcript_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        && let Ok(meta) = fs::metadata(path)
                    {
                        let bytes = meta.len();
                        entry.last_transcript_bytes = Some(bytes);
                        let warn_bytes = self.cfg.compact_warn_bytes;
                        let size_trigger = warn_bytes > 0 && bytes >= warn_bytes;
                        let ttl_trigger = warn_bytes > 0
                            && idle_gap_secs.is_some_and(|gap| (210..=295).contains(&gap))
                            && bytes >= warn_bytes / 2;
                        if (size_trigger || ttl_trigger) && !entry.warned_compact {
                            entry.warned_compact = true;
                            let kb = bytes / 1024;
                            compact_event = Some(format!("conv={conv_key} transcript={kb}KB"));
                            advisories.push(format!(
                                "[quotanap] Context transcript is {kb} KB — consider running `/compact` to reduce token burn."
                            ));
                        }
                    }
                }
                if let Some(summary) = model_switch_event {
                    self.push_event(
                        now,
                        TelemetryEventKind::ModelSwitch,
                        format!("{repo_prefix}{summary}"),
                    );
                }
                if let Some(summary) = compact_event {
                    self.push_event(
                        now,
                        TelemetryEventKind::CompactAdvisory,
                        format!("{repo_prefix}{summary}"),
                    );
                }

                let force_red = self.manual_checkpoint_armed || eval_zone == Some(QuotaZone::Red);
                let red_grace_turns = self.cfg.red_grace_turns;

                if force_red {
                    let reason = if self.manual_checkpoint_armed {
                        "Manual checkpoint requested".to_string()
                    } else if let Some(ref p) = policy {
                        if let Some(ref br) = p.breaker_reason {
                            if p.static_zone == QuotaZone::Red {
                                format!(
                                    "Quota is in the RED zone ({:.1}% remaining on {}, resets around {}; {})",
                                    p.eval.remaining_fraction * 100.0,
                                    p.eval.constraining_bucket,
                                    p.eval.resume_at.to_rfc3339(),
                                    br
                                )
                            } else {
                                format!(
                                    "Quota burn-policy breaker tripped ({}; resets around {})",
                                    br,
                                    p.eval.resume_at.to_rfc3339()
                                )
                            }
                        } else {
                            format!(
                                "Quota is in the RED zone ({:.1}% remaining on {}, resets around {})",
                                p.eval.remaining_fraction * 100.0,
                                p.eval.constraining_bucket,
                                p.eval.resume_at.to_rfc3339()
                            )
                        }
                    } else {
                        "Quota is in the RED zone".to_string()
                    };

                    let entry = self.conversations.entry(conv_key.clone()).or_default();
                    entry.last_seen_epoch = now.timestamp();
                    let hit = entry.red_hits;
                    entry.red_hits = entry.red_hits.saturating_add(1);

                    if hit == 0 {
                        entry.awaiting_handoff_stop = true;
                        let grace_clause = if red_grace_turns == 0 {
                            "Before your next turn (execution will hard-stop on the next turn if not stopped now):".to_string()
                        } else {
                            format!("Within the next {red_grace_turns} turn(s):")
                        };
                        let msg = format!(
                            "[quotanap] {reason}. \
                             STOP starting new work immediately and do NOT spawn subagents. \
                             {grace_clause} \
                             (1) Write a valid v1 handoff file to `{}` containing `version: 1`, `task_id`, `goal`, `current_phase`, `completed_steps`, `working_set`, `next_action`, `blockers`, `completed: false`; \
                             (2) If inside a git repo, create a WIP checkpoint commit on a non-main branch; \
                             (3) Stop cleanly so quotanap can verify your handoff, notify you, and schedule auto-resume. \
                             If execution continues past the grace window, quotanap will hard-terminate the loop to protect remaining quota.",
                            handoff_path_display,
                        );
                        self.push_event(
                            now,
                            TelemetryEventKind::InjectRed,
                            format!("{repo_prefix}conv={conv_key} checkpoint instruction injected (grace={red_grace_turns})"),
                        );
                        inject_system_message(&msg)
                    } else if hit <= red_grace_turns {
                        json!({})
                    } else {
                        entry.terminated = true;
                        let msg = format!(
                            "[quotanap] Hard-stopped session ({reason}) after {red_grace_turns} grace turn(s) to prevent quota exhaustion. Resume with `/quotanap` or `quotanap -d {}`.",
                            resume_dir_display
                        );
                        self.push_event(
                            now,
                            TelemetryEventKind::Terminate,
                            format!(
                                "{repo_prefix}conv={conv_key} hard-terminated after grace window"
                            ),
                        );
                        terminate_hook_response(&msg)
                    }
                } else if eval_zone == Some(QuotaZone::Yellow) {
                    let entry = self.conversations.entry(conv_key.clone()).or_default();
                    entry.last_seen_epoch = now.timestamp();
                    entry.red_hits = 0;
                    entry.awaiting_handoff_stop = false;
                    entry.terminated = false;
                    if entry.warned_yellow {
                        json!({})
                    } else {
                        entry.warned_yellow = true;
                        let e = eval.as_ref().expect("yellow implies eval");
                        let msg = format!(
                            "[quotanap] Quota is in the yellow zone ({:.1}% remaining on {}, resets around {}). Finish your current unit cleanly, avoid spawning new heavy subagents or broad repo searches, and be ready to checkpoint to `{}`.",
                            e.remaining_fraction * 100.0,
                            e.constraining_bucket,
                            e.resume_at.to_rfc3339(),
                            handoff_path_display
                        );
                        self.push_event(
                            now,
                            TelemetryEventKind::InjectYellow,
                            format!(
                                "{repo_prefix}conv={conv_key} yellow warning ({:.1}% on {})",
                                e.remaining_fraction * 100.0,
                                e.constraining_bucket
                            ),
                        );
                        inject_system_message(&msg)
                    }
                } else if eval_zone == Some(QuotaZone::Green) {
                    let entry = self.conversations.entry(conv_key.clone()).or_default();
                    entry.last_seen_epoch = now.timestamp();
                    entry.red_hits = 0;
                    entry.awaiting_handoff_stop = false;
                    entry.terminated = false;
                    if advisories.is_empty() {
                        json!({})
                    } else {
                        inject_user_markdown(&advisories.join("\n\n"))
                    }
                } else {
                    let entry = self.conversations.entry(conv_key.clone()).or_default();
                    entry.last_seen_epoch = now.timestamp();
                    if advisories.is_empty() {
                        json!({})
                    } else {
                        inject_user_markdown(&advisories.join("\n\n"))
                    }
                }
            }
            HookEventKind::PreToolUse => {
                if !self.cfg.keep_cache_warm {
                    json!({ "decision": "allow" })
                } else {
                    let tool_name = payload
                        .tool_call
                        .as_ref()
                        .and_then(|tc| tc.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if tool_name == "run_command" && !is_run_command_daemon(&payload) {
                        let task_id = payload
                            .tool_call
                            .as_ref()
                            .and_then(|tc| tc.get("id"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("any")
                            .to_string();
                        {
                            let entry = self.conversations.entry(conv_key.clone()).or_default();
                            entry.last_seen_epoch = now.timestamp();
                            entry.in_flight_commands = entry.in_flight_commands.saturating_add(1);
                            entry.last_in_flight_task_id = Some(task_id.clone());
                        }
                        self.push_event(
                            now,
                            TelemetryEventKind::PreToolUse,
                            format!("{repo_prefix}conv={conv_key} tool=run_command id={task_id}"),
                        );
                        handle_pre_tool_use(&payload)
                    } else {
                        json!({ "decision": "allow" })
                    }
                }
            }
            HookEventKind::PostInvocation => {
                self.push_event(
                    now,
                    TelemetryEventKind::PostInvocation,
                    format!("{repo_prefix}conv={conv_key}"),
                );
                let terminated = {
                    let entry = self.conversations.entry(conv_key.clone()).or_default();
                    entry.last_seen_epoch = now.timestamp();
                    entry.terminated
                };
                let will_poll = self.should_trigger_post_invocation_poll(now);
                self.burn_tracker.on_post_invocation(will_poll);
                if will_poll {
                    self.last_post_invocation_notify_at = Some(now);
                    poll_notify.notify_one();
                }
                if terminated {
                    let msg = format!(
                        "[quotanap] Hard-stopped session after grace window. Resume with `/quotanap` or `quotanap -d {}`.",
                        resume_dir_display
                    );
                    terminate_hook_response(&msg)
                } else {
                    json!({})
                }
            }
            HookEventKind::PostToolUse => {
                let tool_name = payload
                    .tool_call
                    .as_ref()
                    .and_then(|tc| tc.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let has_error = payload.error.as_ref().is_some_and(|v| !v.is_null())
                    || payload.result.as_ref().is_some_and(|r| {
                        r.get("is_error").and_then(|v| v.as_bool()) == Some(true)
                            || r.get("ok").and_then(|v| v.as_bool()) == Some(false)
                    });
                let status = if has_error { "error" } else { "ok" };
                let step_str = payload
                    .step_idx
                    .map(|s| format!(" step={s}"))
                    .unwrap_or_default();
                self.push_event(
                    now,
                    TelemetryEventKind::PostToolUse,
                    format!(
                        "{repo_prefix}conv={conv_key} tool={tool_name} status={status}{step_str}"
                    ),
                );
                let entry = self.conversations.entry(conv_key.clone()).or_default();
                entry.last_seen_epoch = now.timestamp();
                if tool_name == "run_command" {
                    entry.in_flight_commands = entry.in_flight_commands.saturating_sub(1);
                    entry.consecutive_heartbeats = 0;
                }
                json!({})
            }
            HookEventKind::Stop => {
                self.burn_tracker.on_stop();
                let policy = self.evaluate_runtime_policy(now);
                let eval = policy.as_ref().map(|p| p.eval.clone());
                let eval_zone = policy.as_ref().map(|p| p.effective_zone);

                let reason = payload
                    .termination_reason
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("unknown");
                self.push_event(
                    now,
                    TelemetryEventKind::Stop,
                    format!("{repo_prefix}conv={conv_key} reason={reason}"),
                );

                let awaiting = self
                    .conversations
                    .get(&conv_key)
                    .is_some_and(|c| c.awaiting_handoff_stop);
                let should_handoff =
                    awaiting || self.manual_checkpoint_armed || eval_zone == Some(QuotaZone::Red);

                if should_handoff {
                    self.manual_checkpoint_armed = false;
                    if let Some(entry) = self.conversations.get_mut(&conv_key) {
                        entry.red_hits = 0;
                        entry.awaiting_handoff_stop = false;
                        entry.terminated = false;
                        entry.last_seen_epoch = now.timestamp();
                    }
                    let (wake_backend, wake_dir_ref) = self.cfg.effective_wake_target();
                    let active_group = self.active_group().to_string();
                    let duration_secs = (now - self.started_at).num_seconds().max(0) as u64;
                    let session_weekly_used_pct = self
                        .latest_usage
                        .as_ref()
                        .and_then(|u| self.burn_tracker.session_weekly_delta_pct(u, &active_group))
                        .unwrap_or(0.0);
                    let session_five_hour_used_pct = self
                        .latest_usage
                        .as_ref()
                        .and_then(|u| {
                            u.groups
                                .iter()
                                .find(|g| g.name.eq_ignore_ascii_case(&active_group))
                                .and_then(|g| {
                                    g.buckets
                                        .iter()
                                        .filter(|b| b.window.eq_ignore_ascii_case("5h"))
                                        .filter_map(|b| {
                                            self.burn_tracker.session_delta_pct(&g.name, &b.id)
                                        })
                                        .fold(None, |acc: Option<f64>, d| {
                                            Some(acc.map_or(d, |m| m.max(d)))
                                        })
                                })
                        })
                        .unwrap_or(0.0);
                    let transcript_path = payload
                        .transcript_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(ToOwned::to_owned)
                        .or_else(|| {
                            self.conversations
                                .get(&conv_key)
                                .and_then(|c| c.last_transcript_path.clone())
                        });
                    if let Some(target_repo_root) = conv_repo_root.clone() {
                        post_stop_ctx = Some(PostStopContext {
                            repo_root: target_repo_root,
                            conversation_id: if payload.conversation_id.trim().is_empty() {
                                self.active_conversation_id.clone()
                            } else {
                                Some(payload.conversation_id.trim().to_string())
                            },
                            transcript_path,
                            secret_denylist: self.cfg.secret_denylist.clone(),
                            active_model: self.active_model.clone(),
                            fallback_model: self.cfg.fallback_model.clone(),
                            evaluation: eval,
                            thresholds: self.cfg.thresholds,
                            agy_bin: self.cfg.agy_bin.clone(),
                            notify_bin: self.cfg.notify_bin.clone(),
                            wake_backend,
                            wake_dir: wake_dir_ref.map(Path::to_path_buf),
                            on_checkpoint_cmd: self.cfg.on_checkpoint_cmd.clone(),
                            history_path: self.cfg.history_path.clone(),
                            active_group,
                            duration_secs,
                            session_five_hour_used_pct,
                            session_weekly_used_pct,
                            dry_run: self.cfg.dry_run,
                        });
                    }
                    json!({})
                } else {
                    let red_hits = self.conversations.get(&conv_key).map_or(0, |c| c.red_hits);
                    let handoff_just_written = handoff_path.as_ref().is_some_and(|p| {
                        fs::metadata(p)
                            .and_then(|m| m.modified())
                            .ok()
                            .is_some_and(|mtime| DateTime::<Utc>::from(mtime) >= self.started_at)
                    });

                    if !self.cfg.keep_cache_warm
                        || eval_zone == Some(QuotaZone::Red)
                        || red_hits > 0
                        || payload.error.is_some()
                        || payload.fully_idle != Some(false)
                        || payload.continuation_active == Some(true)
                        || handoff_just_written
                    {
                        json!({})
                    } else {
                        let heartbeat_task = {
                            let entry = self.conversations.entry(conv_key.clone()).or_default();
                            entry.last_seen_epoch = now.timestamp();
                            if entry.in_flight_commands > 0 && entry.consecutive_heartbeats < 3 {
                                entry.consecutive_heartbeats =
                                    entry.consecutive_heartbeats.saturating_add(1);
                                Some((
                                    entry
                                        .last_in_flight_task_id
                                        .clone()
                                        .unwrap_or_else(|| "any".to_string()),
                                    entry.consecutive_heartbeats,
                                ))
                            } else {
                                None
                            }
                        };
                        if let Some((task_id, count)) = heartbeat_task {
                            self.push_event(
                                now,
                                TelemetryEventKind::CacheHeartbeat,
                                format!(
                                    "{repo_prefix}conv={conv_key} heartbeat #{count}/3 task={task_id}"
                                ),
                            );
                            json!({
                                "decision": "continue",
                                "reason": format!("Run schedule(DurationSeconds=180, TimerCondition=\"{task_id}\") to keep prompt cache warm.")
                            })
                        } else {
                            json!({})
                        }
                    }
                }
            }
        };

        self.prune_conversations_if_needed();
        self.publish_snapshot(now);
        (response, post_stop_ctx)
    }

    fn apply_control_action(
        &mut self,
        action: ControlAction,
        now: DateTime<Utc>,
        poll_notify: &Notify,
        shutdown_tx: &watch::Sender<bool>,
    ) -> ControlResponse {
        match action {
            ControlAction::Checkpoint => {
                if !self.manual_checkpoint_armed {
                    self.manual_checkpoint_armed = true;
                    self.push_event(
                        now,
                        TelemetryEventKind::ManualCheckpoint,
                        "manual checkpoint armed (will trigger on next PreInvocation)",
                    );
                    self.publish_snapshot(now);
                }
            }
            ControlAction::Poll => {
                poll_notify.notify_one();
            }
            ControlAction::Status => {}
            ControlAction::Detach => {
                self.push_event(now, TelemetryEventKind::WatcherDetached, "detach requested");
                self.publish_snapshot(now);
                let _ = shutdown_tx.send(true);
            }
        }

        let policy = self.evaluate_runtime_policy(now);
        let zone = policy
            .as_ref()
            .map(|p| format!("{:?}", p.effective_zone).to_ascii_uppercase());
        let mut extra = Map::new();
        extra.insert(
            "repo_root".to_string(),
            Value::String(self.cfg.repo_root.display().to_string()),
        );
        extra.insert("global_mode".to_string(), json!(self.cfg.global_mode));
        extra.insert(
            "active_repos_count".to_string(),
            json!(self.watched_repos.len()),
        );
        extra.insert(
            "active_model".to_string(),
            Value::String(self.active_model.clone()),
        );
        extra.insert(
            "active_group".to_string(),
            Value::String(self.active_group().to_string()),
        );
        extra.insert("poll_secs".to_string(), json!(self.cfg.poll_secs.max(1)));
        extra.insert(
            "consecutive_poll_errors".to_string(),
            json!(self.consecutive_poll_errors),
        );
        extra.insert("is_stale".to_string(), json!(self.is_stale_at(now)));
        if let Some(ref err) = self.last_poll_error {
            extra.insert("last_poll_error".to_string(), Value::String(err.clone()));
        }
        if let Some(ref cid) = self.active_conversation_id {
            extra.insert("conversation_id".to_string(), Value::String(cid.clone()));
        }

        let burn_rate_cap_pct_per_hr = policy.as_ref().map_or_else(
            || {
                self.cfg
                    .burn_policy
                    .effective_burn_rate_cap(&self.active_model, self.cfg.cli_max_burn_rate)
            },
            |p| p.burn_rate_cap_pct_per_hr,
        );
        let dynamic_red_pct = policy
            .as_ref()
            .map_or(self.cfg.thresholds.red * 100.0, |p| p.dynamic_red_pct);
        extra.insert(
            "burn_rate_cap_pct_per_hr".to_string(),
            json!(burn_rate_cap_pct_per_hr),
        );
        extra.insert("dynamic_red_pct".to_string(), json!(dynamic_red_pct));
        extra.insert(
            "max_session_weekly_pct".to_string(),
            json!(self.cfg.burn_policy.max_session_weekly_pct),
        );

        if let Some(ref p) = policy {
            let e = &p.eval;
            extra.insert(
                "remaining_fraction".to_string(),
                json!(e.remaining_fraction),
            );
            extra.insert(
                "constraining_bucket".to_string(),
                Value::String(e.constraining_bucket.clone()),
            );
            if let Some(burn) = self
                .burn_tracker
                .burn_rate_pct_per_min(&e.group, &e.constraining_bucket)
            {
                extra.insert("burn_pct_per_min".to_string(), json!(burn));
            }
            if let Some(vel) = p.burn_rate_pct_per_hr {
                extra.insert("burn_rate_pct_per_hr".to_string(), json!(vel));
            }
            if let Some(turn_delta) = p.last_turn_delta_pct {
                extra.insert("last_turn_delta_pct".to_string(), json!(turn_delta));
            }
            if let Some(wk_delta) = p.session_weekly_delta_pct {
                extra.insert("session_weekly_delta_pct".to_string(), json!(wk_delta));
            }
            if let Some(ref reason) = p.breaker_reason {
                extra.insert("breaker_reason".to_string(), Value::String(reason.clone()));
            }
        } else if let Some(turn_delta) = self
            .burn_tracker
            .group_last_turn_delta_pct(self.active_group())
        {
            extra.insert("last_turn_delta_pct".to_string(), json!(turn_delta));
        }

        ControlResponse {
            ok: true,
            action: action.to_string(),
            zone,
            manual_checkpoint: self.manual_checkpoint_armed,
            message: Some(self.snapshot_tx.borrow().state_summary.clone()),
            extra,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimePolicyEvaluation {
    pub eval: GroupEvaluation,
    pub static_zone: QuotaZone,
    pub effective_zone: QuotaZone,
    pub burn_rate_pct_per_hr: Option<f64>,
    pub burn_rate_cap_pct_per_hr: f64,
    pub last_turn_delta_pct: Option<f64>,
    pub dynamic_red_pct: f64,
    pub session_weekly_delta_pct: Option<f64>,
    pub max_session_weekly_pct: f64,
    pub trigger_reasons: Vec<String>,
    pub breaker_reason: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_group_runtime_policy(
    usage: &UsageData,
    group_name: &str,
    active_model: &str,
    thresholds: QuotaThresholds,
    burn_policy: &BurnPolicyConfig,
    cli_max_burn_rate: Option<f64>,
    burn_tracker: &BurnTracker,
    now: DateTime<Utc>,
) -> Option<RuntimePolicyEvaluation> {
    let static_eval = evaluate_group(usage, group_name, thresholds, now).ok()?;
    let static_zone = static_eval.zone;
    let static_red_pct = (thresholds.red * 100.0).max(0.0);
    let last_turn_delta_pct = burn_tracker.group_last_turn_delta_pct(&static_eval.group);
    let dynamic_red_pct = static_red_pct
        .max(last_turn_delta_pct.unwrap_or(0.0) * burn_policy.spike_runway_multiplier);
    let burn_rate_cap_pct_per_hr =
        burn_policy.effective_burn_rate_cap(active_model, cli_max_burn_rate);
    let burn_rate_pct_per_hr = burn_tracker.max_group_burn_rate_pct_per_hr_with_min_span(
        usage,
        &static_eval.group,
        burn_policy.min_burn_window_secs,
    );
    let session_weekly_delta_pct = burn_tracker.session_weekly_delta_pct(usage, &static_eval.group);
    let max_session_weekly_pct = burn_policy.max_session_weekly_pct;

    let mut trigger_reasons = Vec::new();
    let mut eval = static_eval.clone();

    if let Some(wk_delta) = session_weekly_delta_pct
        && wk_delta + PCT_COMPARE_EPSILON >= max_session_weekly_pct
    {
        trigger_reasons.push(format!(
            "session weekly burn {wk_delta:.1}% >= {max_session_weekly_pct:.1}%"
        ));
        if static_zone != QuotaZone::Red
            && let Some(group) = usage
                .groups
                .iter()
                .find(|g| g.name.eq_ignore_ascii_case(&static_eval.group))
            && let Some(wk_bucket) = group
                .buckets
                .iter()
                .filter(|b| b.window.eq_ignore_ascii_case("weekly"))
                .max_by(|a, b| {
                    let da = burn_tracker
                        .session_delta_pct(&group.name, &a.id)
                        .unwrap_or(0.0);
                    let db = burn_tracker
                        .session_delta_pct(&group.name, &b.id)
                        .unwrap_or(0.0);
                    da.total_cmp(&db)
                })
        {
            eval.constraining_bucket = wk_bucket.id.clone();
            eval.constraining_window = "weekly".to_string();
            eval.remaining_fraction = wk_bucket.remaining_fraction;
            eval.resume_at = compute_resume_at(
                &wk_bucket.reset_time,
                "weekly",
                now,
                thresholds.resume_buffer_secs,
            );
        }
    }

    if let Some(vel) = burn_rate_pct_per_hr
        && vel + PCT_COMPARE_EPSILON >= burn_rate_cap_pct_per_hr
    {
        trigger_reasons.push(format!(
            "burn velocity {vel:.1}%/h >= cap {burn_rate_cap_pct_per_hr:.1}%/h"
        ));
    }

    if let Some(turn_delta) = last_turn_delta_pct
        && turn_delta + PCT_COMPARE_EPSILON >= burn_policy.max_turn_pct
    {
        trigger_reasons.push(format!(
            "single-turn drop {turn_delta:.1}% >= {:.1}%",
            burn_policy.max_turn_pct
        ));
    }

    let remaining_pct = static_eval.remaining_fraction * 100.0;
    if dynamic_red_pct > static_red_pct + PCT_COMPARE_EPSILON
        && remaining_pct + PCT_COMPARE_EPSILON < dynamic_red_pct
    {
        trigger_reasons.push(format!(
            "remaining {remaining_pct:.1}% < dynamic red floor {dynamic_red_pct:.1}%"
        ));
    }

    let effective_zone = if !trigger_reasons.is_empty() {
        QuotaZone::Red
    } else {
        static_zone
    };
    eval.zone = effective_zone;
    let breaker_reason = if trigger_reasons.is_empty() {
        None
    } else {
        Some(trigger_reasons.join("; "))
    };

    Some(RuntimePolicyEvaluation {
        eval,
        static_zone,
        effective_zone,
        burn_rate_pct_per_hr,
        burn_rate_cap_pct_per_hr,
        last_turn_delta_pct,
        dynamic_red_pct,
        session_weekly_delta_pct,
        max_session_weekly_pct,
        trigger_reasons,
        breaker_reason,
    })
}

/// Handle to a running background repository watcher.
/// Used by CLI `watch` (M2) and interactive TUI `tui.rs` (M3).
pub struct WatcherHandle {
    pub repo_root: PathBuf,
    pub socket_path: PathBuf,
    pub metadata_path: PathBuf,
    snapshot_rx: watch::Receiver<WatcherSnapshot>,
    control_tx: mpsc::UnboundedSender<ControlAction>,
    join_handle: tokio::task::JoinHandle<Result<()>>,
}

impl WatcherHandle {
    pub fn subscribe(&self) -> watch::Receiver<WatcherSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn snapshot(&self) -> WatcherSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub fn send_control(&self, action: ControlAction) -> Result<()> {
        self.control_tx
            .send(action)
            .map_err(|_| anyhow::anyhow!("watcher control channel closed"))
    }

    pub async fn wait(self) -> Result<()> {
        self.join_handle.await.context("watcher task panicked")?
    }

    pub async fn shutdown(self) -> Result<()> {
        let _ = self.control_tx.send(ControlAction::Detach);
        self.wait().await
    }
}

fn write_metadata_atomic(path: &Path, meta: &WatcherMetadata) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("watch.json"),
        std::process::id()
    ));
    let body = serde_json::to_string_pretty(meta)?;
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

/// Binds the per-repo Unix socket (cleaning stale sockets and rejecting live duplicates),
/// starts background quota polling, and returns a `WatcherHandle`.
pub async fn spawn_watcher(mut cfg: WatcherConfig) -> Result<WatcherHandle> {
    cfg.thresholds.validate()?;
    cfg.burn_policy.validate()?;
    if let Some(cli_cap) = cfg.cli_max_burn_rate
        && (!cli_cap.is_finite() || cli_cap <= 0.0)
    {
        bail!("max_burn_rate must be finite and > 0.0 (got {cli_cap})");
    }

    let canonical_repo = fs::canonicalize(&cfg.repo_root).with_context(|| {
        format!(
            "target repository path does not exist: {}",
            cfg.repo_root.display()
        )
    })?;
    if !canonical_repo.is_dir() {
        bail!(
            "target repository path is not a directory: {}",
            canonical_repo.display()
        );
    }
    cfg.repo_root = canonical_repo.clone();

    let runtime_dir = ipc::resolve_runtime_dir(cfg.runtime_dir.as_deref());
    fs::create_dir_all(&runtime_dir).with_context(|| {
        format!(
            "failed to create runtime directory {}",
            runtime_dir.display()
        )
    })?;

    let (repo_lock, socket_path, metadata_path) = if cfg.global_mode {
        let lock_path = runtime_dir.join("watch-global.lock");
        let Some(lock) = crate::lock::RepoLockGuard::try_acquire_at(&lock_path)? else {
            bail!(
                "global quotanap watcher is already running ({})",
                lock_path.display()
            );
        };
        (
            lock,
            ipc::global_watch_socket_path(&runtime_dir),
            ipc::global_watch_metadata_path(&runtime_dir),
        )
    } else {
        let Some(lock) = crate::lock::RepoLockGuard::try_acquire(&canonical_repo)? else {
            bail!(
                "repository '{}' is already watched or locked by another quotanap instance ({})",
                canonical_repo.display(),
                canonical_repo.join(".quotanap/quotanap.lock").display()
            );
        };
        (
            lock,
            ipc::watch_socket_path(&runtime_dir, &canonical_repo),
            ipc::watch_metadata_path(&runtime_dir, &canonical_repo),
        )
    };

    #[cfg(unix)]
    let listener = {
        if socket_path.symlink_metadata().is_ok() {
            match ipc::connect_sync(&socket_path) {
                Ok(_) => {
                    bail!(
                        "repository '{}' is already watched (active socket at {})",
                        canonical_repo.display(),
                        socket_path.display()
                    );
                }
                Err(err) => {
                    let is_stale = err
                        .chain()
                        .find_map(|e| e.downcast_ref::<std::io::Error>())
                        .is_some_and(|io_err| {
                            matches!(
                                io_err.kind(),
                                ErrorKind::ConnectionRefused | ErrorKind::NotFound
                            )
                        });
                    if is_stale {
                        let _ = fs::remove_file(&socket_path);
                        let _ = fs::remove_file(&metadata_path);
                    } else {
                        bail!(
                            "failed to probe existing watcher socket {}: {err:#}",
                            socket_path.display()
                        );
                    }
                }
            }
        }

        let mut listener = ipc::bind_tokio_listener(&socket_path)
            .with_context(|| format!("failed to bind watcher socket {}", socket_path.display()))?;
        listener.do_not_reclaim_name_on_drop();
        listener
    };

    #[cfg(not(unix))]
    let listener = {
        let listener = match ipc::bind_tokio_listener(&socket_path) {
            Ok(l) => l,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::AddrInUse
                ) =>
            {
                bail!(
                    "repository '{}' is already watched (active socket at {})",
                    canonical_repo.display(),
                    socket_path.display()
                );
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to bind watcher socket {}", socket_path.display())
                });
            }
        };
        fs::write(&socket_path, b"").with_context(|| {
            format!(
                "failed to write watcher marker file {}",
                socket_path.display()
            )
        })?;
        listener
    };

    let socket_guard = SocketGuard {
        socket_path: socket_path.clone(),
        metadata_path: metadata_path.clone(),
    };

    let meta = WatcherMetadata {
        pid: std::process::id(),
        repo_root: if cfg.global_mode {
            "GLOBAL".to_string()
        } else {
            canonical_repo.display().to_string()
        },
        started_at: Utc::now().to_rfc3339(),
    };
    write_metadata_atomic(&metadata_path, &meta)?;

    let mut initial_snap = WatcherSnapshot::initial(
        canonical_repo.clone(),
        cfg.model.clone(),
        model_to_group_name(&cfg.model).to_string(),
        cfg.thresholds.yellow,
        cfg.thresholds.red,
        cfg.red_grace_turns,
    );
    initial_snap.global_mode = cfg.global_mode;
    let (snapshot_tx, snapshot_rx) = watch::channel(initial_snap);
    let (control_tx, control_rx) = mpsc::unbounded_channel();

    let state = Arc::new(Mutex::new(WatcherState::new(cfg.clone(), snapshot_tx)));
    {
        let mut guard = state.lock().expect("watcher mutex poisoned");
        let now = Utc::now();
        let start_summary = if cfg.global_mode {
            "watching GLOBAL (multi-repo)".to_string()
        } else {
            format!("watching {}", canonical_repo.display())
        };
        guard.push_event(now, TelemetryEventKind::WatcherStarted, start_summary);
        guard.publish_snapshot(now);
    }

    let join_handle = tokio::spawn(run_watcher_loop(
        cfg,
        listener,
        socket_guard,
        repo_lock,
        state,
        control_rx,
    ));

    Ok(WatcherHandle {
        repo_root: canonical_repo,
        socket_path,
        metadata_path,
        snapshot_rx,
        control_tx,
        join_handle,
    })
}

async fn run_watcher_loop(
    cfg: WatcherConfig,
    listener: LocalIpcAsyncListener,
    socket_guard: SocketGuard,
    repo_lock: crate::lock::RepoLockGuard,
    state: Arc<Mutex<WatcherState>>,
    mut control_rx: mpsc::UnboundedReceiver<ControlAction>,
) -> Result<()> {
    let poll_notify = Arc::new(Notify::new());
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let poller_handle = tokio::spawn(run_quota_poller(
        cfg.agy_bin.clone(),
        state.clone(),
        poll_notify.clone(),
        shutdown_tx.subscribe(),
    ));

    let mut ipc_tasks: JoinSet<()> = JoinSet::new();
    let mut post_stop_tasks: JoinSet<()> = JoinSet::new();
    let (post_stop_tx, mut post_stop_rx) = mpsc::unbounded_channel::<PostStopContext>();

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe_action = control_rx.recv() => {
                if let Some(action) = maybe_action {
                    let mut guard = state.lock().expect("watcher mutex poisoned");
                    let _ = guard.apply_control_action(action, Utc::now(), &poll_notify, &shutdown_tx);
                }
            }
            maybe_post = post_stop_rx.recv() => {
                if let Some(post_ctx) = maybe_post {
                    let st_bg = state.clone();
                    post_stop_tasks.spawn(async move {
                        run_post_stop_actions(post_ctx, st_bg).await;
                    });
                }
            }
            Some(_) = ipc_tasks.join_next(), if !ipc_tasks.is_empty() => {}
            Some(_) = post_stop_tasks.join_next(), if !post_stop_tasks.is_empty() => {}
            accept_res = listener.accept() => {
                match accept_res {
                    Ok(stream) => {
                        let st = state.clone();
                        let pn = poll_notify.clone();
                        let s_tx = shutdown_tx.clone();
                        let ps_tx = post_stop_tx.clone();
                        ipc_tasks.spawn(handle_ipc_connection(stream, st, pn, s_tx, ps_tx));
                    }
                    Err(err) => {
                        eprintln!("[quotanap watch] accept error: {err}");
                    }
                }
            }
        }
    }

    drop(listener);
    let _ = shutdown_tx.send(true);
    poll_notify.notify_one();
    let _ = poller_handle.await;

    if !ipc_tasks.is_empty() {
        let drained = tokio::time::timeout(IPC_DRAIN_TIMEOUT, async {
            while ipc_tasks.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            ipc_tasks.abort_all();
            while ipc_tasks.join_next().await.is_some() {}
        }
    }

    drop(post_stop_tx);
    while let Some(post_ctx) = post_stop_rx.recv().await {
        let st_bg = state.clone();
        post_stop_tasks.spawn(async move {
            run_post_stop_actions(post_ctx, st_bg).await;
        });
    }

    if !post_stop_tasks.is_empty() {
        let _ = tokio::time::timeout(POST_STOP_DRAIN_TIMEOUT, async {
            while post_stop_tasks.join_next().await.is_some() {}
        })
        .await;
    }

    drop(socket_guard);
    drop(repo_lock);
    Ok(())
}

async fn run_quota_poller(
    agy_bin: String,
    state: Arc<Mutex<WatcherState>>,
    poll_notify: Arc<Notify>,
    shutdown_rx: watch::Receiver<bool>,
) {
    run_quota_poller_with(state, poll_notify, shutdown_rx, || {
        fetch_usage(&agy_bin, 20, false)
    })
    .await;
}

async fn run_quota_poller_with<F, Fut>(
    state: Arc<Mutex<WatcherState>>,
    poll_notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut fetch_fn: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<UsageData>>,
{
    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            guard.poll_in_flight = true;
            guard.last_poll_attempt_at = Some(Utc::now());
        }

        let poll_res = tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let mut guard = state.lock().expect("watcher mutex poisoned");
                    guard.poll_in_flight = false;
                    break;
                }
                continue;
            }
            res = fetch_fn() => res,
        };

        let sleep_dur = {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            guard.poll_in_flight = false;
            let now = Utc::now();
            match poll_res {
                Ok(data) => guard.apply_poll_success(data, now),
                Err(err) => guard.apply_poll_error(format!("{err:#}"), now),
            }
            guard.current_poll_delay()
        };

        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = poll_notify.notified() => {}
            _ = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

async fn handle_ipc_connection(
    stream: LocalIpcAsyncStream,
    state: Arc<Mutex<WatcherState>>,
    poll_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    post_stop_tx: mpsc::UnboundedSender<PostStopContext>,
) {
    let mut reader = BufReader::new((&stream).take((MAX_IPC_LINE_BYTES + 1) as u64));
    let mut buf = Vec::with_capacity(1024);

    match tokio::time::timeout(IPC_IO_TIMEOUT, reader.read_until(b'\n', &mut buf)).await {
        Ok(Ok(n)) if n > 0 => {
            if buf.len() > MAX_IPC_LINE_BYTES {
                let err_json = json!({"ok": false, "error": "IPC request exceeds 1 MiB limit"});
                let mut write_half = &stream;
                let _ = write_json_line(&mut write_half, &err_json).await;
                return;
            }
        }
        _ => return,
    }

    let line = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(_) => {
            let err_json = json!({"ok": false, "error": "invalid UTF-8 in IPC request"});
            let mut write_half = &stream;
            let _ = write_json_line(&mut write_half, &err_json).await;
            return;
        }
    };

    let req: IpcRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(err) => {
            let err_json = json!({"ok": false, "error": format!("invalid IPC request: {err}")});
            let mut write_half = &stream;
            let _ = write_json_line(&mut write_half, &err_json).await;
            return;
        }
    };

    let (resp_val, post_stop_ctx) = match req {
        IpcRequest::Hook { event, payload } => {
            let parsed_payload: HookPayload = serde_json::from_value(payload).unwrap_or_default();
            let mut guard = state.lock().expect("watcher mutex poisoned");
            guard.handle_hook(event, parsed_payload, Utc::now(), &poll_notify)
        }
        IpcRequest::Control { action } => {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            let ctrl_resp =
                guard.apply_control_action(action, Utc::now(), &poll_notify, &shutdown_tx);
            let val = serde_json::to_value(ctrl_resp).unwrap_or_else(|_| json!({"ok": false}));
            (val, None)
        }
    };

    if let Some(post_ctx) = post_stop_ctx {
        let _ = post_stop_tx.send(post_ctx);
    }

    let mut write_half = &stream;
    let _ = write_json_line(&mut write_half, &resp_val).await;
}

async fn write_json_line<W: AsyncWrite + Unpin>(write_half: &mut W, val: &Value) -> Result<()> {
    let mut body = serde_json::to_string(val)?;
    body.push('\n');
    tokio::time::timeout(IPC_IO_TIMEOUT, async {
        write_half.write_all(body.as_bytes()).await?;
        write_half.flush().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("IPC write timed out after {}ms", IPC_IO_TIMEOUT.as_millis()))??;
    Ok(())
}

async fn run_post_stop_actions(ctx: PostStopContext, state: Arc<Mutex<WatcherState>>) {
    if !ctx.dry_run && ctx.session_weekly_used_pct >= MIN_RECORDED_WEEKLY_PCT {
        let repo_name = ctx
            .repo_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let record = SprintRecord {
            timestamp: Utc::now(),
            repo_name,
            model_group: ctx.active_group.clone(),
            model: ctx.active_model.clone(),
            duration_secs: ctx.duration_secs,
            five_hour_used_pct: ctx.session_five_hour_used_pct,
            weekly_used_pct: ctx.session_weekly_used_pct,
        };
        let hist_path = ctx
            .history_path
            .clone()
            .unwrap_or_else(default_history_path);
        let _ = append_sprint_record(&hist_path, &record);
    }

    let preferred = ctx.repo_root.join(".quotanap").join("handoff.json");
    let fallback = ctx.repo_root.join("handoff.json");

    let (mut handoff, handoff_path) = if let Ok(h) = HandoffState::load(&preferred) {
        (h, preferred.clone())
    } else if let Ok(h) = HandoffState::load(&fallback) {
        (h, fallback.clone())
    } else {
        let dir_slug = ctx
            .repo_root
            .file_name()
            .and_then(|n| n.to_str())
            .map(sanitize_slug)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "quotanap-session".to_string());
        let mut synth = HandoffState::new(
            dir_slug,
            format!("Resume interrupted work in {}", ctx.repo_root.display()),
            "checkpointed".to_string(),
            "Inspect git status and recent changes, then continue the interrupted task."
                .to_string(),
            Vec::new(),
        );
        synth.conversation_id = ctx.conversation_id.clone();
        synth.completed = false;
        synth.blockers.push(
            "Synthesized fallback v1 handoff on Stop because .quotanap/handoff.json was missing or invalid"
                .to_string(),
        );

        if let Err(err) = synth.save_atomic(&preferred) {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            let now = Utc::now();
            guard.push_event(
                now,
                TelemetryEventKind::QuotaError,
                format!("failed to save fallback handoff: {err:#}"),
            );
            guard.publish_snapshot(now);
            return;
        }
        {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            let now = Utc::now();
            guard.push_event(
                now,
                TelemetryEventKind::HandoffSynthesized,
                format!("synthesized fallback handoff at {}", preferred.display()),
            );
            guard.publish_snapshot(now);
        }
        (synth, preferred)
    };

    finalize_post_stop_handoff(&ctx, &mut handoff, &handoff_path).await;

    if handoff.completed {
        if !ctx.dry_run {
            let _ = wake::cleanup_stale_wake_for_repo_in_dir(
                ctx.wake_backend,
                &ctx.repo_root,
                None,
                ctx.wake_dir.as_deref(),
                true,
            )
            .await;
        }
        let mut guard = state.lock().expect("watcher mutex poisoned");
        let now = Utc::now();
        guard.push_event(
            now,
            TelemetryEventKind::Stop,
            format!(
                "handoff '{}' already completed; skipping wake timer",
                handoff.task_id
            ),
        );
        guard.publish_snapshot(now);
        return;
    }

    if !ctx.dry_run
        && let Some(ref cmd) = ctx.on_checkpoint_cmd
    {
        let trimmed = cmd.trim();
        if !trimmed.is_empty()
            && let Err(err) = spawn_on_checkpoint_cmd(trimmed, &handoff_path, &ctx.repo_root)
        {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            let ts = Utc::now();
            guard.push_event(
                ts,
                TelemetryEventKind::QuotaError,
                format!("on_checkpoint_cmd failed to spawn: {err}"),
            );
            guard.publish_snapshot(ts);
        }
    }

    let now = Utc::now();
    let min_resume = now + ChronoDuration::seconds(60);
    let raw_resume = ctx
        .evaluation
        .as_ref()
        .map(|e| e.resume_at)
        .unwrap_or_else(|| {
            now + ChronoDuration::seconds(ctx.thresholds.resume_buffer_secs.max(60))
        });
    let resume_at = raw_resume.max(min_resume);

    let checkpoint_title = format!("quotanap checkpoint: {}", handoff.task_id);
    let checkpoint_body = format!(
        "Paused {} — auto-resume scheduled for {}",
        ctx.repo_root.display(),
        resume_at.to_rfc3339()
    );
    let _ = wake::notify_desktop(
        ctx.notify_bin.as_deref(),
        &checkpoint_title,
        &checkpoint_body,
    )
    .await;
    {
        let mut guard = state.lock().expect("watcher mutex poisoned");
        let ts = Utc::now();
        guard.push_event(
            ts,
            TelemetryEventKind::NotifySent,
            format!("sent checkpoint notification for {}", handoff.task_id),
        );
        guard.publish_snapshot(ts);
    }

    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "quotanap".to_string());
    let resume_cmd = wake::build_resume_cmd(
        &exe,
        &ResumeCmdSpec {
            handoff: handoff_path,
            repo: ctx.repo_root.clone(),
            model: ctx.active_model.clone(),
            fallback_model: ctx.fallback_model.clone(),
            mode: "accept-edits".to_string(),
            yellow: ctx.thresholds.yellow,
            red: ctx.thresholds.red,
            resume_buffer_secs: ctx.thresholds.resume_buffer_secs,
            double_check: false,
            max_consecutive_errors: 3,
            max_turn_tokens: None,
            turn_timeout_secs: 900,
            allow_main: false,
            loop_mode: true,
            max_slices: 20,
            cooldown_secs: 2,
            agy_bin: ctx.agy_bin.clone(),
        },
    );
    let wake_title = format!("quotanap waking: {}", handoff.task_id);
    let wake_body = format!(
        "Quota refreshed — resuming work in {}",
        ctx.repo_root.display()
    );
    let notify_cmd = wake::build_notify_cmd(
        ctx.notify_bin.as_deref().unwrap_or("notify-send"),
        &wake_title,
        &wake_body,
    );

    match wake::schedule_wake_in_dir(
        ctx.wake_backend,
        &handoff.task_id,
        resume_at,
        &resume_cmd,
        &notify_cmd,
        ctx.dry_run,
        ctx.wake_dir.as_deref(),
    )
    .await
    {
        Ok(unit) => {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            let ts = Utc::now();
            guard.push_event(
                ts,
                TelemetryEventKind::TimerScheduled,
                format!("scheduled {unit} at {}", resume_at.to_rfc3339()),
            );
            guard.publish_snapshot(ts);
        }
        Err(err) => {
            let mut guard = state.lock().expect("watcher mutex poisoned");
            let ts = Utc::now();
            guard.push_event(
                ts,
                TelemetryEventKind::QuotaError,
                format!("failed to schedule wake timer: {err:#}"),
            );
            guard.publish_snapshot(ts);
        }
    }
}

async fn finalize_post_stop_handoff(
    ctx: &PostStopContext,
    handoff: &mut HandoffState,
    handoff_path: &Path,
) {
    let mut dirty = false;

    if handoff.transcript_path.is_none()
        && let Some(ref tp) = ctx.transcript_path
    {
        handoff.transcript_path = Some(tp.clone());
        dirty = true;
    }

    if crate::git::is_git_repo(&ctx.repo_root).await {
        if let Ok(branch) = crate::git::current_branch(&ctx.repo_root).await {
            handoff.git_branch = Some(branch);
            dirty = true;
        }
        if let Some(shortstat) = crate::git::diff_shortstat(&ctx.repo_root).await {
            handoff.git_diff_shortstat = Some(shortstat);
            dirty = true;
        }
        if !ctx.dry_run && !handoff.completed {
            let msg = format!(
                "wip(quotanap): checkpoint {} [{}]",
                handoff.task_id, handoff.current_phase
            );
            if let Ok(commit_res) = crate::git::commit_checkpoint_with_denylist(
                &ctx.repo_root,
                &msg,
                &ctx.secret_denylist,
            )
            .await
            {
                if let Some(sha) = commit_res.commit_sha {
                    handoff.last_commit_sha = Some(sha);
                    dirty = true;
                }
                if !commit_res.excluded_secrets.is_empty() {
                    let warning = format!(
                        "Excluded potential secret(s) from WIP commit: {}",
                        commit_res.excluded_secrets.join(", ")
                    );
                    if !handoff.blockers.contains(&warning) {
                        handoff.blockers.push(warning);
                    }
                    handoff.excluded_secrets = commit_res.excluded_secrets;
                    dirty = true;
                }
                for rel_path in &commit_res.touched_files {
                    let full_path = ctx.repo_root.join(rel_path);
                    if let Ok(digest) = crate::git::sha256_file_hex(&full_path) {
                        handoff.touched_file_hashes.insert(rel_path.clone(), digest);
                        dirty = true;
                    }
                }
            }
        }
    }

    if dirty && !ctx.dry_run {
        handoff.updated_at = Utc::now();
        let _ = handoff.save_atomic(handoff_path);
    }
}

fn spawn_on_checkpoint_cmd(
    cmd: &str,
    handoff_path: &Path,
    repo_root: &Path,
) -> std::io::Result<std::process::Child> {
    use std::process::{Command, Stdio};

    #[cfg(unix)]
    let mut command = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    };

    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.raw_arg("/S").raw_arg("/C").raw_arg(format!("\"{cmd}\""));
        c
    };

    command
        .current_dir(repo_root)
        .env("QUOTANAP_HANDOFF_PATH", handoff_path)
        .env("QUOTANAP_REPO_DIR", repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    fn write_exec_atomic(path: &Path, body: &str) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let parent = path.parent().unwrap();
        let tmp_p = parent.join(format!(
            ".{}.{}.{}.tmp",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("sh"),
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        {
            let mut f = fs::File::create(&tmp_p).unwrap();
            f.write_all(body.as_bytes()).unwrap();
            f.sync_all().unwrap();
        }
        let mut perms = fs::metadata(&tmp_p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tmp_p, perms).unwrap();
        fs::rename(&tmp_p, path).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }

    #[cfg(unix)]
    fn write_mock_agy(dir: &Path, remaining: f64) -> PathBuf {
        let p = dir.join("mock-agy.sh");
        let body = format!(
            r#"#!/usr/bin/env bash
cat <<'JSON'
{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":{remaining},"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}
JSON
"#
        );
        write_exec_atomic(&p, &body);
        p
    }

    #[cfg(unix)]
    fn write_mock_notify(dir: &Path, log_path: &Path) -> PathBuf {
        let p = dir.join("mock-notify.sh");
        let body = format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            log_path.display()
        );
        write_exec_atomic(&p, &body);
        p
    }

    #[cfg(unix)]
    async fn wait_for_first_poll(handle: &WatcherHandle) {
        let mut rx = handle.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rx.borrow().last_poll_at.is_some() {
                    break;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("timed out waiting for initial quota poll");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_cleans_stale_socket_rejects_duplicate_and_unlinks_on_drop() {
        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&rt_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let mock_agy = write_mock_agy(tmp.path(), 0.75);
        let sock_path = ipc::watch_socket_path(&rt_dir, &repo);
        let meta_path = ipc::watch_metadata_path(&rt_dir, &repo);

        // Bind and immediately drop to leave a stale ECONNREFUSED socket
        {
            let mut dead = ipc::LocalIpcListener::bind(&sock_path).unwrap();
            dead.do_not_reclaim_on_drop();
        }
        // Wait briefly in case a parallel test's fork()->execve() momentarily holds the CLOEXEC fd.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ipc::connect_sync(&sock_path).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "stale test socket remained connectable"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        fs::write(&meta_path, "{}").unwrap();
        assert!(sock_path.exists());

        let mut cfg = WatcherConfig::new(repo.clone());
        cfg.runtime_dir = Some(rt_dir.clone());
        cfg.agy_bin = mock_agy.display().to_string();
        cfg.poll_secs = 60;

        let handle = spawn_watcher(cfg.clone()).await.unwrap();
        assert!(handle.socket_path.exists());
        assert!(handle.metadata_path.exists());

        // Duplicate watcher on the same repo must be rejected
        let dup_err = spawn_watcher(cfg).await.err().unwrap();
        assert!(
            dup_err.to_string().contains("already watched"),
            "unexpected error: {dup_err:#}"
        );

        handle.shutdown().await.unwrap();
        assert!(!sock_path.exists());
        assert!(!meta_path.exists());
    }

    #[cfg(unix)]
    async fn query_ipc(sock: &Path, req: IpcRequest) -> Value {
        let sock = sock.to_path_buf();
        tokio::task::spawn_blocking(move || {
            ipc::query_watcher_sync(&sock, &req, Duration::from_secs(2)).unwrap()
        })
        .await
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_enforces_yellow_dedup_red_grace_post_inv_and_stop_synthesis() {
        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        let repo = tmp.path().join("repo");
        let systemd_dir = tmp.path().join("systemd");
        let notify_log = tmp.path().join("notify.log");
        fs::create_dir_all(&rt_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let mock_agy = write_mock_agy(tmp.path(), 0.15); // Yellow
        let mock_notify = write_mock_notify(tmp.path(), &notify_log);

        let mut cfg = WatcherConfig::new(repo.clone());
        cfg.runtime_dir = Some(rt_dir.clone());
        cfg.agy_bin = mock_agy.display().to_string();
        cfg.notify_bin = Some(mock_notify.display().to_string());
        cfg.systemd_dir = Some(systemd_dir.clone());
        cfg.poll_secs = 60;
        cfg.red_grace_turns = 2;

        let handle = spawn_watcher(cfg).await.unwrap();
        wait_for_first_poll(&handle).await;
        assert_eq!(handle.snapshot().zone, Some(QuotaZone::Yellow));

        let sock = handle.socket_path.clone();

        // Yellow: 1st PreInvocation warns, 2nd deduplicates to {}
        let r1 = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::PreInvocation,
                payload: json!({"conversationId": "c1", "modelName": "gemini-4-neon-medium"}),
            },
        )
        .await;
        assert!(r1.get("injectSteps").is_some());

        let r2 = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::PreInvocation,
                payload: json!({"conversationId": "c1", "modelName": "gemini-4-neon-medium"}),
            },
        )
        .await;
        assert_eq!(r2, json!({}));

        // Manual checkpoint arms Red-path 3-stage flow: hit 0 -> inject, hits 1..=2 -> {}, hit 3 -> terminate
        let ctrl = query_ipc(
            &sock,
            IpcRequest::Control {
                action: ControlAction::Checkpoint,
            },
        )
        .await;
        assert_eq!(ctrl["ok"], true);
        assert_eq!(ctrl["manual_checkpoint"], true);

        let m0 = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::PreInvocation,
                payload: json!({"conversationId": "c1"}),
            },
        )
        .await;
        assert!(m0.get("injectSteps").is_some());
        assert!(m0.get("terminationBehavior").is_none());

        for _ in 0..2 {
            let grace = query_ipc(
                &sock,
                IpcRequest::Hook {
                    event: HookEventKind::PreInvocation,
                    payload: json!({"conversationId": "c1"}),
                },
            )
            .await;
            assert_eq!(grace, json!({}));
        }

        let term = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::PreInvocation,
                payload: json!({"conversationId": "c1"}),
            },
        )
        .await;
        assert_eq!(term["terminationBehavior"], "terminate");

        // PostInvocation backstop also returns terminate once terminated
        let post_inv = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::PostInvocation,
                payload: json!({"conversationId": "c1"}),
            },
        )
        .await;
        assert_eq!(post_inv["terminationBehavior"], "terminate");

        // Stop replies {} immediately and triggers fallback handoff synthesis + notify + timer
        let stop_resp = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::Stop,
                payload: json!({"conversationId": "c1", "terminationReason": "TERMINAL_CUSTOM_HOOK"}),
            },
        )
        .await;
        assert_eq!(stop_resp, json!({}));

        handle.shutdown().await.unwrap();

        // Verify fallback handoff was synthesized, notify-send ran, and Persistent=true timer was written
        let handoff = HandoffState::load(&repo.join(".quotanap/handoff.json")).unwrap();
        assert!(!handoff.completed);
        assert_eq!(handoff.conversation_id.as_deref(), Some("c1"));
        assert!(
            fs::read_to_string(&notify_log)
                .unwrap()
                .contains("quotanap checkpoint:")
        );

        let service_path = systemd_dir.join(format!("quotanap-resume-{}.service", handoff.task_id));
        let timer_path = systemd_dir.join(format!("quotanap-resume-{}.timer", handoff.task_id));
        let service_body = fs::read_to_string(&service_path).unwrap();
        let timer_body = fs::read_to_string(&timer_path).unwrap();
        assert!(service_body.contains("ExecStartPre=-"));
        assert!(service_body.contains("--loop"));
        assert!(service_body.contains("--schedule-systemd"));
        assert!(timer_body.contains("Persistent=true"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_skips_notify_and_timer_when_handoff_is_completed() {
        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        let repo = tmp.path().join("done-repo");
        let systemd_dir = tmp.path().join("systemd");
        let notify_log = tmp.path().join("notify.log");
        fs::create_dir_all(&rt_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let mut completed = HandoffState::new(
            "done-task".to_string(),
            "Finish".to_string(),
            "done".to_string(),
            String::new(),
            Vec::new(),
        );
        completed.completed = true;
        completed
            .save_atomic(&repo.join(".quotanap/handoff.json"))
            .unwrap();

        let mock_agy = write_mock_agy(tmp.path(), 0.03); // Red
        let mock_notify = write_mock_notify(tmp.path(), &notify_log);

        let mut cfg = WatcherConfig::new(repo.clone());
        cfg.runtime_dir = Some(rt_dir);
        cfg.agy_bin = mock_agy.display().to_string();
        cfg.notify_bin = Some(mock_notify.display().to_string());
        cfg.systemd_dir = Some(systemd_dir.clone());
        cfg.poll_secs = 60;

        let handle = spawn_watcher(cfg).await.unwrap();
        wait_for_first_poll(&handle).await;

        let sock = handle.socket_path.clone();
        let _ = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::Stop,
                payload: json!({"conversationId": "c-done"}),
            },
        )
        .await;

        handle.shutdown().await.unwrap();

        assert!(!notify_log.exists());
        assert!(!systemd_dir.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_cleans_up_stale_same_repo_timers_when_handoff_is_completed() {
        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        let repo = tmp.path().join("done-repo-clean");
        let other_repo = tmp.path().join("other-repo");
        let systemd_dir = tmp.path().join("systemd");
        let notify_log = tmp.path().join("notify.log");
        fs::create_dir_all(&rt_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(other_repo.join(".git")).unwrap();

        let dt = Utc::now() + ChronoDuration::hours(1);
        let stale_cmd = vec![
            "/bin/quotanap".to_string(),
            "run".to_string(),
            "--repo".to_string(),
            repo.to_string_lossy().into_owned(),
        ];
        let other_cmd = vec![
            "/bin/quotanap".to_string(),
            "run".to_string(),
            "--repo".to_string(),
            other_repo.to_string_lossy().into_owned(),
        ];
        wake::schedule_systemd_in_dir("old-task", dt, &stale_cmd, false, Some(&systemd_dir))
            .await
            .unwrap();
        wake::schedule_systemd_in_dir("other-task", dt, &other_cmd, false, Some(&systemd_dir))
            .await
            .unwrap();
        assert!(systemd_dir.join("quotanap-resume-old-task.timer").exists());
        assert!(
            systemd_dir
                .join("quotanap-resume-other-task.timer")
                .exists()
        );

        let mut completed = HandoffState::new(
            "done-task".to_string(),
            "Finish".to_string(),
            "done".to_string(),
            String::new(),
            Vec::new(),
        );
        completed.completed = true;
        completed
            .save_atomic(&repo.join(".quotanap/handoff.json"))
            .unwrap();

        let mock_agy = write_mock_agy(tmp.path(), 0.03);
        let mock_notify = write_mock_notify(tmp.path(), &notify_log);

        let mut cfg = WatcherConfig::new(repo.clone());
        cfg.runtime_dir = Some(rt_dir);
        cfg.agy_bin = mock_agy.display().to_string();
        cfg.notify_bin = Some(mock_notify.display().to_string());
        cfg.systemd_dir = Some(systemd_dir.clone());
        cfg.poll_secs = 60;

        let handle = spawn_watcher(cfg).await.unwrap();
        wait_for_first_poll(&handle).await;

        let sock = handle.socket_path.clone();
        let _ = query_ipc(
            &sock,
            IpcRequest::Hook {
                event: HookEventKind::Stop,
                payload: json!({"conversationId": "c-done-clean"}),
            },
        )
        .await;

        handle.shutdown().await.unwrap();

        assert!(!notify_log.exists());
        assert!(!systemd_dir.join("quotanap-resume-old-task.timer").exists());
        assert!(
            !systemd_dir
                .join("quotanap-resume-old-task.service")
                .exists()
        );
        assert!(
            systemd_dir
                .join("quotanap-resume-other-task.timer")
                .exists()
        );
    }

    fn make_usage(remaining_5h: f64) -> UsageData {
        let raw = format!(
            r#"{{"conversation_id":"","status":"SUCCESS","usage":{{"total_tokens":0}},"command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.80,"reset_time":"2099-01-07T00:00:00Z"}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":{remaining_5h},"reset_time":"2099-01-01T05:00:00Z"}}]}}]}}}}}}"#
        );
        crate::quota::parse_usage_json(&raw).unwrap()
    }

    #[test]
    fn yellow_checkpoint_stop_then_second_checkpoint_reinjects_prompt() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let mut cfg = WatcherConfig::new(repo);
        cfg.dry_run = true;
        cfg.red_grace_turns = 2;

        let init = WatcherSnapshot::initial(
            cfg.repo_root.clone(),
            cfg.model.clone(),
            "Gemini Models".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (snap_tx, _snap_rx) = watch::channel(init);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let notify = Notify::new();
        let mut st = WatcherState::new(cfg, snap_tx);
        let now = Utc::now();

        st.apply_poll_success(make_usage(0.15), now); // Yellow
        st.apply_control_action(ControlAction::Checkpoint, now, &notify, &shutdown_tx);

        let (r1, _) = st.handle_hook(
            HookEventKind::PreInvocation,
            HookPayload {
                conversation_id: "c-yellow".to_string(),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert!(
            r1["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .is_some_and(|s| s.contains("Manual checkpoint requested")),
            "expected first checkpoint prompt, got: {r1}"
        );

        let (stop_resp, post_stop) = st.handle_hook(
            HookEventKind::Stop,
            HookPayload {
                conversation_id: "c-yellow".to_string(),
                termination_reason: Some("STOP".to_string()),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(stop_resp, json!({}));
        assert!(post_stop.is_some());

        // Arm a second manual checkpoint in Yellow for the same conversation
        st.apply_control_action(ControlAction::Checkpoint, now, &notify, &shutdown_tx);
        let (r2, _) = st.handle_hook(
            HookEventKind::PreInvocation,
            HookPayload {
                conversation_id: "c-yellow".to_string(),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert!(
            r2["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .is_some_and(|s| s.contains("Manual checkpoint requested")),
            "expected fresh checkpoint prompt after Stop, got: {r2}"
        );
        assert!(r2.get("terminationBehavior").is_none());
    }

    #[test]
    fn green_checkpoint_exhaust_grace_stop_then_second_checkpoint_gives_full_grace() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let mut cfg = WatcherConfig::new(repo);
        cfg.dry_run = true;
        cfg.red_grace_turns = 2;

        let init = WatcherSnapshot::initial(
            cfg.repo_root.clone(),
            cfg.model.clone(),
            "Gemini Models".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (snap_tx, _snap_rx) = watch::channel(init);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let notify = Notify::new();
        let mut st = WatcherState::new(cfg, snap_tx);
        let now = Utc::now();

        st.apply_poll_success(make_usage(0.60), now); // Green
        st.apply_control_action(ControlAction::Checkpoint, now, &notify, &shutdown_tx);

        let payload = || HookPayload {
            conversation_id: "c-green".to_string(),
            ..Default::default()
        };

        // Hit 0 -> prompt, hits 1..=2 -> grace {}, hit 3 -> terminate
        assert!(
            st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify)
                .0
                .get("injectSteps")
                .is_some()
        );
        assert_eq!(
            st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify)
                .0,
            json!({})
        );
        assert_eq!(
            st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify)
                .0,
            json!({})
        );
        assert_eq!(
            st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify)
                .0["terminationBehavior"],
            "terminate"
        );

        // Stop resets grace & terminated state
        let _ = st.handle_hook(
            HookEventKind::Stop,
            HookPayload {
                conversation_id: "c-green".to_string(),
                termination_reason: Some("STOP".to_string()),
                ..Default::default()
            },
            now,
            &notify,
        );

        // Second manual checkpoint must inject fresh prompt + full 2-turn grace window
        st.apply_control_action(ControlAction::Checkpoint, now, &notify, &shutdown_tx);
        let (fresh, _) = st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify);
        assert!(
            fresh["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .is_some_and(|s| s.contains("Manual checkpoint requested")),
            "expected fresh checkpoint prompt after Stop, got: {fresh}"
        );
        assert!(fresh.get("terminationBehavior").is_none());
        assert_eq!(
            st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify)
                .0,
            json!({})
        );
        assert_eq!(
            st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify)
                .0,
            json!({})
        );
        assert_eq!(
            st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify)
                .0["terminationBehavior"],
            "terminate"
        );
    }

    #[test]
    fn red_to_yellow_recovery_clears_terminated_state_and_post_invocation_allows() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let mut cfg = WatcherConfig::new(repo);
        cfg.dry_run = true;
        cfg.red_grace_turns = 0;

        let init = WatcherSnapshot::initial(
            cfg.repo_root.clone(),
            cfg.model.clone(),
            "Gemini Models".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (snap_tx, _snap_rx) = watch::channel(init);
        let notify = Notify::new();
        let mut st = WatcherState::new(cfg, snap_tx);
        let now = Utc::now();

        let payload = || HookPayload {
            conversation_id: "c-recover".to_string(),
            ..Default::default()
        };

        // Enter Red with red_grace_turns=0: hit 0 prompts without "within the next 1 turn(s)"
        st.apply_poll_success(make_usage(0.03), now);
        let (r0, _) = st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify);
        let msg0 = r0["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(
            !msg0.to_ascii_lowercase().contains("within the next 1 turn"),
            "unexpected grace=1 wording when red_grace_turns=0: {msg0}"
        );
        assert!(
            msg0.contains("hard-stop on the next turn"),
            "missing immediate hard-stop warning: {msg0}"
        );

        // Hit 1 hard-terminates
        let (r1, _) = st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify);
        assert_eq!(r1["terminationBehavior"], "terminate");
        assert_eq!(
            st.handle_hook(HookEventKind::PostInvocation, payload(), now, &notify)
                .0["terminationBehavior"],
            "terminate"
        );

        // Recover directly from Red -> Yellow (without passing through Green)
        st.apply_poll_success(make_usage(0.15), now);
        let (ry, _) = st.handle_hook(HookEventKind::PreInvocation, payload(), now, &notify);
        assert!(ry.get("injectSteps").is_some());
        assert!(ry.get("terminationBehavior").is_none());

        // PostInvocation must no longer terminate after recovery to Yellow
        let (post, _) = st.handle_hook(HookEventKind::PostInvocation, payload(), now, &notify);
        assert_eq!(post, json!({}));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_shuts_down_immediately_when_agy_poll_is_blocked() {
        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        let repo = tmp.path().join("repo-blocked");
        fs::create_dir_all(&rt_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let started_marker = tmp.path().join("agy-started");
        let blocked_agy = tmp.path().join("blocked-agy.sh");
        write_exec_atomic(
            &blocked_agy,
            &format!(
                "#!/usr/bin/env bash\ntouch \"{}\"\nsleep 20\n",
                started_marker.display()
            ),
        );

        let mut cfg = WatcherConfig::new(repo);
        cfg.runtime_dir = Some(rt_dir);
        cfg.agy_bin = blocked_agy.display().to_string();
        cfg.poll_secs = 60;

        let handle = spawn_watcher(cfg).await.unwrap();
        let sock = handle.socket_path.clone();
        let meta = handle.metadata_path.clone();

        // Wait until blocked-agy.sh has actually spawned and is sleeping
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !started_marker.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(started_marker.exists(), "blocked mock agy never started");

        let start = std::time::Instant::now();
        handle.shutdown().await.unwrap();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(3),
            "watcher shutdown blocked on hung agy: {elapsed:?}"
        );
        assert!(!sock.exists(), "socket should be unlinked immediately");
        assert!(!meta.exists(), "metadata should be unlinked immediately");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_connection_rejects_oversized_line_over_1mib() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let tmp = TempDir::new().unwrap();
        let rt_dir = tmp.path().join("rt");
        let repo = tmp.path().join("repo-ipc");
        fs::create_dir_all(&rt_dir).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let mock_agy = write_mock_agy(tmp.path(), 0.75);
        let mut cfg = WatcherConfig::new(repo);
        cfg.runtime_dir = Some(rt_dir);
        cfg.agy_bin = mock_agy.display().to_string();
        cfg.poll_secs = 60;

        let handle = spawn_watcher(cfg).await.unwrap();
        wait_for_first_poll(&handle).await;

        let stream = ipc::connect_tokio(&handle.socket_path).await.unwrap();
        let oversized = "x".repeat(MAX_IPC_LINE_BYTES + 128) + "\n";
        let mut write_half = &stream;
        let _ = write_half.write_all(oversized.as_bytes()).await;
        let _ = write_half.flush().await;

        let mut reader = BufReader::new(&stream);
        let mut resp_line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut resp_line))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        let v: Value = serde_json::from_str(resp_line.trim()).unwrap();
        assert_eq!(v["ok"], false);
        assert!(
            v["error"]
                .as_str()
                .is_some_and(|e| e.contains("exceeds 1 MiB")),
            "unexpected error response: {v}"
        );

        handle.shutdown().await.unwrap();
    }

    fn test_state(
        repo: PathBuf,
    ) -> (
        WatcherState,
        watch::Receiver<WatcherSnapshot>,
        watch::Sender<bool>,
        Notify,
    ) {
        let mut cfg = WatcherConfig::new(repo);
        cfg.dry_run = true;
        cfg.poll_secs = 30;
        let init = WatcherSnapshot::initial(
            cfg.repo_root.clone(),
            cfg.model.clone(),
            "Gemini Models".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (snap_tx, snap_rx) = watch::channel(init);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let notify = Notify::new();
        let st = WatcherState::new(cfg, snap_tx);
        (st, snap_rx, shutdown_tx, notify)
    }

    #[test]
    fn checkpoint_control_is_idempotent_while_armed() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, snap_rx, shutdown_tx, notify) = test_state(repo);
        let now = Utc::now();

        st.apply_poll_success(make_usage(0.65), now);

        for _ in 0..3 {
            let resp =
                st.apply_control_action(ControlAction::Checkpoint, now, &notify, &shutdown_tx);
            assert!(resp.ok);
            assert!(resp.manual_checkpoint);
        }

        let ckpt_events = snap_rx
            .borrow()
            .recent_events
            .iter()
            .filter(|e| e.kind == TelemetryEventKind::ManualCheckpoint)
            .count();
        assert_eq!(
            ckpt_events, 1,
            "repeated Checkpoint calls while armed must emit only 1 event"
        );

        // Stop disarms manual checkpoint so a subsequent Checkpoint emits a fresh event
        let (_, post_ctx) = st.handle_hook(
            HookEventKind::Stop,
            HookPayload {
                conversation_id: "c-ckpt".to_string(),
                termination_reason: Some("STOP".to_string()),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert!(post_ctx.is_some());
        assert!(!snap_rx.borrow().manual_checkpoint_armed);

        let resp2 = st.apply_control_action(ControlAction::Checkpoint, now, &notify, &shutdown_tx);
        assert!(resp2.manual_checkpoint);
        let ckpt_events_after = snap_rx
            .borrow()
            .recent_events
            .iter()
            .filter(|e| e.kind == TelemetryEventKind::ManualCheckpoint)
            .count();
        assert_eq!(ckpt_events_after, 2);
    }

    #[test]
    fn poll_backoff_schedule_doubles_caps_and_resets_on_success() {
        let expected = [
            (0, 30),
            (1, 30),
            (2, 60),
            (3, 120),
            (4, 240),
            (5, 480),
            (6, 900),
            (7, 900),
            (u32::MAX, 900),
        ];
        for (errs, secs) in expected {
            assert_eq!(
                compute_poll_delay(30, errs),
                Duration::from_secs(secs),
                "unexpected delay for errors={errs}"
            );
        }
        assert_eq!(compute_poll_delay(1200, 1), Duration::from_secs(1200));

        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, snap_rx, _, _) = test_state(repo);
        let t0 = Utc::now();

        st.apply_poll_success(make_usage(0.65), t0);
        assert_eq!(snap_rx.borrow().consecutive_poll_errors, 0);
        assert!(!snap_rx.borrow().is_stale);

        st.apply_poll_error("timeout".to_string(), t0 + ChronoDuration::seconds(30));
        let snap_err = snap_rx.borrow().clone();
        assert_eq!(snap_err.consecutive_poll_errors, 1);
        assert!(snap_err.is_stale);
        assert_eq!(snap_err.last_poll_at, Some(t0));
        assert!(snap_err.bucket_5h.is_some());

        st.apply_poll_success(make_usage(0.60), t0 + ChronoDuration::seconds(60));
        let snap_ok = snap_rx.borrow().clone();
        assert_eq!(snap_ok.consecutive_poll_errors, 0);
        assert!(!snap_ok.is_stale);
        assert!(snap_ok.last_poll_error.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn run_quota_poller_exponential_backoff_and_manual_wake() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (st, snap_rx, shutdown_tx, _) = test_state(repo);
        let state = Arc::new(Mutex::new(st));
        let poll_notify = Arc::new(Notify::new());

        let call_times = Arc::new(Mutex::new(Vec::<tokio::time::Instant>::new()));
        let attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let ct = call_times.clone();
        let att = attempt.clone();
        let state_c = state.clone();
        let notify_c = poll_notify.clone();
        let rx = shutdown_tx.subscribe();

        let poller = tokio::spawn(async move {
            run_quota_poller_with(state_c, notify_c, rx, move || {
                let idx = att.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ct.lock().unwrap().push(tokio::time::Instant::now());
                async move {
                    if idx < 7 {
                        anyhow::bail!("simulated poll failure #{idx}")
                    } else {
                        Ok(make_usage(0.75))
                    }
                }
            })
            .await;
        });

        // Drive virtual time through 7 failures: t=0, 30, 90, 210, 450, 930, 1830 (deltas 30, 60, 120, 240, 480, 900)
        for _ in 0..80 {
            tokio::task::yield_now().await;
            if call_times.lock().unwrap().len() >= 7 {
                break;
            }
            tokio::time::advance(Duration::from_secs(30)).await;
        }
        assert_eq!(call_times.lock().unwrap().len(), 7);

        // Now poller is sleeping for 900s (7th error).
        // Advance 10s into that backoff sleep and wake manually via poll_notify (`[p]`).
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        poll_notify.notify_one();
        for _ in 0..10 {
            tokio::task::yield_now().await;
            if call_times.lock().unwrap().len() >= 8 {
                break;
            }
        }
        assert_eq!(call_times.lock().unwrap().len(), 8);
        assert_eq!(snap_rx.borrow().consecutive_poll_errors, 0);

        // Next automatic poll after success must happen at +30s
        tokio::time::advance(Duration::from_secs(30)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
            if call_times.lock().unwrap().len() >= 9 {
                break;
            }
        }
        assert_eq!(call_times.lock().unwrap().len(), 9);

        let _ = shutdown_tx.send(true);
        poll_notify.notify_one();
        poller.await.unwrap();

        let times = call_times.lock().unwrap().clone();
        let deltas: Vec<u64> = times
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_secs())
            .collect();
        assert_eq!(deltas, vec![30, 60, 120, 240, 480, 900, 10, 30]);
    }

    #[test]
    fn hooks_remain_nonblocking_and_fail_open_during_poll_err() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, _, _, notify) = test_state(repo.clone());
        let now = Utc::now();

        // Case 1: Initial poll failed (latest_usage = None, last_poll_error = Some)
        st.apply_poll_error("agy crashed".to_string(), now);
        for ev in [
            HookEventKind::PreInvocation,
            HookEventKind::PostToolUse,
            HookEventKind::PostInvocation,
            HookEventKind::Stop,
        ] {
            let (resp, _) = st.handle_hook(
                ev,
                HookPayload {
                    conversation_id: "c-err-1".to_string(),
                    ..Default::default()
                },
                now,
                &notify,
            );
            assert_eq!(resp, json!({}), "hook {ev} must fail open when usage=None");
        }

        // Case 2: Cached Green usage + repeated POLL_ERRs still returns {} non-blockingly
        st.apply_poll_success(make_usage(0.70), now);
        for i in 1..=4 {
            st.apply_poll_error(format!("err {i}"), now + ChronoDuration::seconds(i * 30));
        }
        for ev in [
            HookEventKind::PreInvocation,
            HookEventKind::PostToolUse,
            HookEventKind::PostInvocation,
            HookEventKind::Stop,
        ] {
            let (resp, _) = st.handle_hook(
                ev,
                HookPayload {
                    conversation_id: "c-err-2".to_string(),
                    ..Default::default()
                },
                now + ChronoDuration::seconds(150),
                &notify,
            );
            assert_eq!(
                resp,
                json!({}),
                "hook {ev} must remain fail-open in cached Green"
            );
        }

        // Case 3: Missing socket in run_hook_sync fails open quickly
        let rt_dir = tmp.path().join("rt");
        fs::create_dir_all(&rt_dir).unwrap();
        let payload = serde_json::to_string(&json!({
            "conversationId": "c-dead",
            "cwd": repo.display().to_string()
        }))
        .unwrap();
        let start = std::time::Instant::now();
        let out =
            crate::hook::run_hook_sync(&payload, Some(HookEventKind::PreInvocation), Some(&rt_dir));
        assert_eq!(out, json!({}));
        assert!(start.elapsed() < Duration::from_millis(250));
    }

    #[tokio::test]
    async fn post_invocation_polling_respects_floor_in_flight_and_poll_err_backoff() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, _, _, notify) = test_state(repo);
        let t0 = Utc::now();

        let post_payload = || HookPayload {
            conversation_id: "c-post".to_string(),
            ..Default::default()
        };

        // 1. Before any poll attempt: must NOT notify
        st.handle_hook(HookEventKind::PostInvocation, post_payload(), t0, &notify);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), notify.notified())
                .await
                .is_err()
        );

        // 2. Within < 5s floor after last poll: must NOT notify
        st.apply_poll_success(make_usage(0.70), t0);
        st.handle_hook(
            HookEventKind::PostInvocation,
            post_payload(),
            t0 + ChronoDuration::seconds(3),
            &notify,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), notify.notified())
                .await
                .is_err()
        );

        // 3. While poll_in_flight == true even after >= 5s: must NOT notify
        st.poll_in_flight = true;
        st.handle_hook(
            HookEventKind::PostInvocation,
            post_payload(),
            t0 + ChronoDuration::seconds(6),
            &notify,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), notify.notified())
                .await
                .is_err()
        );
        st.poll_in_flight = false;

        // 4. While consecutive_poll_errors > 0 (POLL_ERR backoff): must NOT notify
        st.apply_poll_error("err".to_string(), t0 + ChronoDuration::seconds(6));
        st.handle_hook(
            HookEventKind::PostInvocation,
            post_payload(),
            t0 + ChronoDuration::seconds(15),
            &notify,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), notify.notified())
                .await
                .is_err()
        );

        // 5. After healthy poll and >= 5s elapsed: MUST notify once, then respect 5s floor again
        st.apply_poll_success(make_usage(0.68), t0 + ChronoDuration::seconds(20));
        st.handle_hook(
            HookEventKind::PostInvocation,
            post_payload(),
            t0 + ChronoDuration::seconds(25),
            &notify,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), notify.notified())
                .await
                .is_ok()
        );
        st.handle_hook(
            HookEventKind::PostInvocation,
            post_payload(),
            t0 + ChronoDuration::seconds(27),
            &notify,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), notify.notified())
                .await
                .is_err()
        );
    }

    #[test]
    fn green_zero_prompt_mutation_and_yellow_warns_at_most_once_per_session() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, snap_rx, _, notify) = test_state(repo);
        st.cfg.burn_policy.max_turn_pct = 100.0;
        st.cfg.burn_policy.spike_runway_multiplier = 0.01;
        st.cfg.burn_policy.max_burn_rate_pct_per_hr = 1_000_000.0;
        let t0 = Utc::now();

        // Green: zero prompt mutation across all lifecycle hooks
        st.apply_poll_success(make_usage(0.75), t0);
        for ev in [
            HookEventKind::PreInvocation,
            HookEventKind::PostToolUse,
            HookEventKind::PostInvocation,
        ] {
            let (resp, _) = st.handle_hook(
                ev,
                HookPayload {
                    conversation_id: "c-green-only".to_string(),
                    ..Default::default()
                },
                t0,
                &notify,
            );
            assert_eq!(resp, json!({}));
        }
        assert_eq!(
            snap_rx
                .borrow()
                .recent_events
                .iter()
                .filter(|e| matches!(
                    e.kind,
                    TelemetryEventKind::InjectYellow | TelemetryEventKind::InjectRed
                ))
                .count(),
            0
        );

        // Yellow -> Yellow -> Green -> Yellow for same conversation warns only ONCE
        let sess_payload = HookPayload {
            conversation_id: "c-osc".to_string(),
            ..Default::default()
        };
        st.apply_poll_success(make_usage(0.15), t0 + ChronoDuration::seconds(1));
        assert!(
            st.handle_hook(
                HookEventKind::PreInvocation,
                sess_payload.clone(),
                t0 + ChronoDuration::seconds(2),
                &notify,
            )
            .0
            .get("injectSteps")
            .is_some()
        );
        assert_eq!(
            st.handle_hook(
                HookEventKind::PreInvocation,
                sess_payload.clone(),
                t0 + ChronoDuration::seconds(3),
                &notify,
            )
            .0,
            json!({})
        );
        st.apply_poll_success(make_usage(0.60), t0 + ChronoDuration::seconds(4));
        assert_eq!(
            st.handle_hook(
                HookEventKind::PreInvocation,
                sess_payload.clone(),
                t0 + ChronoDuration::seconds(5),
                &notify,
            )
            .0,
            json!({})
        );
        st.apply_poll_success(make_usage(0.14), t0 + ChronoDuration::seconds(6));
        assert_eq!(
            st.handle_hook(
                HookEventKind::PreInvocation,
                sess_payload,
                t0 + ChronoDuration::seconds(7),
                &notify,
            )
            .0,
            json!({})
        );

        // Fresh conversation in Yellow still gets its 1x warning
        assert!(
            st.handle_hook(
                HookEventKind::PreInvocation,
                HookPayload {
                    conversation_id: "c-osc-fresh".to_string(),
                    ..Default::default()
                },
                t0 + ChronoDuration::seconds(8),
                &notify,
            )
            .0
            .get("injectSteps")
            .is_some()
        );

        assert_eq!(
            snap_rx
                .borrow()
                .recent_events
                .iter()
                .filter(|e| e.kind == TelemetryEventKind::InjectYellow)
                .count(),
            2
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn post_stop_is_not_dropped_under_immediate_shutdown() {
        for iter in 0..15 {
            let tmp = TempDir::new().unwrap();
            let rt_dir = tmp.path().join("rt");
            let repo = tmp.path().join(format!("repo-stop-{iter}"));
            let systemd_dir = tmp.path().join("systemd");
            let notify_log = tmp.path().join("notify.log");
            fs::create_dir_all(&rt_dir).unwrap();
            fs::create_dir_all(repo.join(".git")).unwrap();

            let mock_agy = write_mock_agy(tmp.path(), 0.03); // Red
            let mock_notify = write_mock_notify(tmp.path(), &notify_log);

            let mut cfg = WatcherConfig::new(repo.clone());
            cfg.runtime_dir = Some(rt_dir);
            cfg.agy_bin = mock_agy.display().to_string();
            cfg.notify_bin = Some(mock_notify.display().to_string());
            cfg.systemd_dir = Some(systemd_dir.clone());
            cfg.poll_secs = 60;
            cfg.dry_run = true;

            let handle = spawn_watcher(cfg).await.unwrap();
            wait_for_first_poll(&handle).await;

            let stop_resp = query_ipc(
                &handle.socket_path,
                IpcRequest::Hook {
                    event: HookEventKind::Stop,
                    payload: json!({"conversationId": format!("c-stop-{iter}"), "terminationReason": "STOP"}),
                },
            )
            .await;
            assert_eq!(stop_resp, json!({}));

            // Immediately shut down right after Stop IPC returns {}
            handle.shutdown().await.unwrap();

            let handoff_path = repo.join(".quotanap/handoff.json");
            assert!(
                handoff_path.exists(),
                "iter {iter}: post-Stop handoff was dropped on immediate shutdown"
            );
            assert!(
                notify_log.exists(),
                "iter {iter}: post-Stop notify was dropped on immediate shutdown"
            );
        }
    }

    #[test]
    fn watcher_config_effective_wake_target_preserves_systemd_dir_compat() {
        let mut cfg = WatcherConfig::new(PathBuf::from("/tmp/repo"));
        assert_eq!(
            cfg.effective_wake_target(),
            (wake::native_wake_backend(), None)
        );

        let sd = PathBuf::from("/tmp/sd");
        cfg.systemd_dir = Some(sd.clone());
        assert_eq!(
            cfg.effective_wake_target(),
            (ResolvedWakeBackend::Systemd, Some(sd.as_path()))
        );

        let wd = PathBuf::from("/tmp/wd");
        cfg.wake_dir = Some(wd.clone());
        assert_eq!(
            cfg.effective_wake_target(),
            (wake::native_wake_backend(), Some(wd.as_path()))
        );

        cfg.wake_backend = WakeBackend::WindowsTaskScheduler;
        assert_eq!(
            cfg.effective_wake_target(),
            (
                ResolvedWakeBackend::WindowsTaskScheduler,
                Some(wd.as_path())
            )
        );
    }

    fn make_usage_with_weekly(wk: f64, wk_reset: &str, h5: f64, h5_reset: &str) -> UsageData {
        UsageData {
            groups: vec![crate::quota::ModelGroup {
                name: "Gemini Models".to_string(),
                description: String::new(),
                buckets: vec![
                    crate::quota::QuotaBucket {
                        id: "gemini-weekly".to_string(),
                        name: "Weekly".to_string(),
                        window: "weekly".to_string(),
                        remaining_fraction: wk,
                        reset_time: wk_reset.to_string(),
                    },
                    crate::quota::QuotaBucket {
                        id: "gemini-5h".to_string(),
                        name: "5h".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: h5,
                        reset_time: h5_reset.to_string(),
                    },
                ],
            }],
        }
    }

    #[test]
    fn r2_weekly_burn_breaker_triggers_red_while_5h_green_and_reanchors_on_refresh() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, snap_rx, shutdown_tx, notify) = test_state(repo);
        st.cfg.burn_policy.max_burn_rate_pct_per_hr = 10_000.0;
        st.cfg.burn_policy.max_turn_pct = 100.0;
        let t0 = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        st.apply_poll_success(
            make_usage_with_weekly(0.90, "2099-01-10T00:00:00Z", 0.85, "2099-01-01T05:00:00Z"),
            t0,
        );
        assert_eq!(snap_rx.borrow().zone, Some(QuotaZone::Green));

        // 14% weekly drop stays Green (< 15%)
        st.apply_poll_success(
            make_usage_with_weekly(0.76, "2099-01-10T00:00:00Z", 0.85, "2099-01-01T05:00:00Z"),
            t0 + ChronoDuration::seconds(5),
        );
        assert_eq!(snap_rx.borrow().zone, Some(QuotaZone::Green));

        // 16% weekly drop trips Red (>= 15%) even though 5h is 85% Green
        st.apply_poll_success(
            make_usage_with_weekly(0.74, "2099-01-10T00:00:00Z", 0.85, "2099-01-01T05:00:00Z"),
            t0 + ChronoDuration::seconds(10),
        );
        let snap = snap_rx.borrow().clone();
        assert_eq!(snap.zone, Some(QuotaZone::Red));
        assert!(snap.breaker_reason.as_deref().unwrap().contains("weekly"));

        let status = st.apply_control_action(
            ControlAction::Status,
            t0 + ChronoDuration::seconds(11),
            &notify,
            &shutdown_tx,
        );
        assert_eq!(status.zone.as_deref(), Some("RED"));
        assert!(status.extra["session_weekly_delta_pct"].as_f64().unwrap() >= 15.9);
        assert_eq!(status.extra["max_session_weekly_pct"].as_f64(), Some(15.0));

        // PreInvocation injects checkpoint instruction
        let pre = st
            .handle_hook(
                HookEventKind::PreInvocation,
                HookPayload {
                    conversation_id: "c-wk".to_string(),
                    ..Default::default()
                },
                t0 + ChronoDuration::seconds(12),
                &notify,
            )
            .0;
        assert!(pre.get("injectSteps").is_some());

        // Weekly refresh re-anchors baseline -> back to Green
        st.apply_poll_success(
            make_usage_with_weekly(1.00, "2099-01-17T00:00:00Z", 0.95, "2099-01-01T10:00:00Z"),
            t0 + ChronoDuration::seconds(20),
        );
        assert_eq!(snap_rx.borrow().zone, Some(QuotaZone::Green));
        assert_eq!(snap_rx.borrow().breaker_reason, None);
    }

    #[test]
    fn r2_burn_velocity_carbon_override_single_turn_shock_and_dynamic_red_floor() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, snap_rx, shutdown_tx, notify) = test_state(repo);
        st.active_model = "gemini-4-carbon-high".to_string();
        let t0 = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.8000, "2099-01-01T05:00:00Z"),
            t0,
        );
        assert_eq!(snap_rx.borrow().burn_rate_cap_pct_per_hr, 45.0);

        // 2.4% drop over 150s (>= 120s default window) => 57.6%/hr (> 45%/hr carbon cap, < 75%/hr default) -> Red
        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.7760, "2099-01-01T05:00:00Z"),
            t0 + ChronoDuration::seconds(150),
        );
        assert_eq!(snap_rx.borrow().zone, Some(QuotaZone::Red));
        assert!(
            snap_rx
                .borrow()
                .breaker_reason
                .as_deref()
                .unwrap()
                .contains("45.0%/h")
        );

        // Quota refresh clears velocity & dynamic floor
        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.22, "2099-01-01T10:00:00Z"),
            t0 + ChronoDuration::seconds(160),
        );
        assert_eq!(snap_rx.borrow().zone, Some(QuotaZone::Green));

        // Turn with 7% drop (0.22 -> 0.15) with high burn cap: dynamic floor = 7 * 2.5 = 17.5%, 15% < 17.5% -> Red
        st.cfg.burn_policy.max_burn_rate_pct_per_hr = 10_000.0;
        st.cfg.cli_max_burn_rate = Some(10_000.0);
        st.handle_hook(
            HookEventKind::PreInvocation,
            HookPayload {
                conversation_id: "c-dyn".to_string(),
                model_name: "gemini-4-carbon-high".to_string(),
                ..Default::default()
            },
            t0 + ChronoDuration::seconds(161),
            &notify,
        );
        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.15, "2099-01-01T10:00:00Z"),
            t0 + ChronoDuration::seconds(162),
        );
        st.handle_hook(
            HookEventKind::PostInvocation,
            HookPayload {
                conversation_id: "c-dyn".to_string(),
                model_name: "gemini-4-carbon-high".to_string(),
                ..Default::default()
            },
            t0 + ChronoDuration::seconds(163),
            &notify,
        );
        let status = st.apply_control_action(
            ControlAction::Status,
            t0 + ChronoDuration::seconds(164),
            &notify,
            &shutdown_tx,
        );
        assert_eq!(status.zone.as_deref(), Some("RED"));
        assert!((status.extra["dynamic_red_pct"].as_f64().unwrap() - 17.5).abs() < 1e-6);
        assert_eq!(
            status.extra["burn_rate_cap_pct_per_hr"].as_f64(),
            Some(10_000.0)
        );
    }

    #[test]
    fn r2_burn_velocity_breaker_requires_min_burn_window_and_respects_override() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let (mut st, snap_rx, shutdown_tx, notify) = test_state(repo);
        assert_eq!(st.cfg.burn_policy.min_burn_window_secs, 120);
        let t0 = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.80, "2099-01-01T05:00:00Z"),
            t0,
        );

        // 1% drop over 15s => 240%/hr extrapolation, but < 120s default window -> stays GREEN
        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.79, "2099-01-01T05:00:00Z"),
            t0 + ChronoDuration::seconds(15),
        );
        let snap15 = snap_rx.borrow().clone();
        assert_eq!(snap15.zone, Some(QuotaZone::Green));
        assert_eq!(snap15.breaker_reason, None);
        assert_eq!(snap15.burn_rate_pct_per_hr, None);
        // Telemetry 10s OLS burn_pct_per_min is still computed for display
        assert!(
            snap15
                .bucket_5h
                .as_ref()
                .and_then(|b| b.burn_pct_per_min)
                .is_some_and(|r| (r - 4.0).abs() < 1e-4)
        );

        // Explicitly lowering min_burn_window_secs to 10 trips the breaker on the same 15s window
        st.cfg.burn_policy.min_burn_window_secs = 10;
        let status_override = st.apply_control_action(
            ControlAction::Status,
            t0 + ChronoDuration::seconds(16),
            &notify,
            &shutdown_tx,
        );
        assert_eq!(status_override.zone.as_deref(), Some("RED"));
        assert!(
            status_override.extra["breaker_reason"]
                .as_str()
                .unwrap()
                .contains("burn velocity")
        );

        // Restoring default 120s window returns to GREEN until 120s elapses, then trips RED at 120s
        st.cfg.burn_policy.min_burn_window_secs = 120;
        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.79, "2099-01-01T05:00:00Z"),
            t0 + ChronoDuration::seconds(30),
        );
        assert_eq!(snap_rx.borrow().zone, Some(QuotaZone::Green));

        st.apply_poll_success(
            make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.76, "2099-01-01T05:00:00Z"),
            t0 + ChronoDuration::seconds(120),
        );
        assert_eq!(snap_rx.borrow().zone, Some(QuotaZone::Red));
        assert!(
            snap_rx
                .borrow()
                .breaker_reason
                .as_deref()
                .unwrap()
                .contains("burn velocity")
        );
    }

    #[tokio::test]
    async fn on_checkpoint_cmd_runs_on_red_stop_with_env_vars_and_fails_open() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let wake_dir = tmp.path().join("wake");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&wake_dir).unwrap();
        let marker = tmp.path().join("hook_ran.txt");

        #[cfg(unix)]
        let cmd = format!(
            "printf '%s\\n%s\\n' \"$QUOTANAP_HANDOFF_PATH\" \"$QUOTANAP_REPO_DIR\" > '{}'",
            marker.display()
        );
        #[cfg(windows)]
        let cmd = format!(
            "(echo %QUOTANAP_HANDOFF_PATH%&echo %QUOTANAP_REPO_DIR%) > \"{}\"",
            marker.display()
        );

        let mut cfg = WatcherConfig::new(repo.clone());
        cfg.wake_dir = Some(wake_dir.clone());
        cfg.on_checkpoint_cmd = Some(cmd);

        let initial = WatcherSnapshot::initial(
            repo.clone(),
            cfg.model.clone(),
            "gemini".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (snap_tx, _snap_rx) = watch::channel(initial);
        let state = Arc::new(Mutex::new(WatcherState::new(cfg, snap_tx)));
        let notify = Notify::new();
        let now = Utc::now();

        let post_ctx = {
            let mut st = state.lock().unwrap();
            st.apply_poll_success(
                make_usage_with_weekly(0.95, "2099-01-10T00:00:00Z", 0.03, "2099-01-01T05:00:00Z"),
                now,
            );
            let (_resp, ctx) = st.handle_hook(
                HookEventKind::Stop,
                HookPayload {
                    conversation_id: "conv-checkpoint-hook".to_string(),
                    model_name: "gemini-4-neon-medium".to_string(),
                    ..Default::default()
                },
                now,
                &notify,
            );
            ctx.expect("Red Stop must produce PostStopContext")
        };

        run_post_stop_actions(post_ctx, state.clone()).await;

        let expected_handoff = repo.join(".quotanap").join("handoff.json");
        assert!(
            expected_handoff.exists(),
            "fallback handoff must be written"
        );

        // Detached child writes marker asynchronously; poll briefly up to 2s.
        let mut content = String::new();
        for _ in 0..40 {
            if let Ok(text) = fs::read_to_string(&marker)
                && text.lines().count() >= 2
            {
                content = text;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let lines: Vec<&str> = content.lines().map(str::trim).collect();
        assert_eq!(
            lines.len(),
            2,
            "marker file should contain 2 lines: {content:?}"
        );
        assert_eq!(lines[0], expected_handoff.display().to_string());
        assert_eq!(lines[1], repo.display().to_string());

        // Missing / failing command must fail open without panicking or aborting post-stop
        let mut fail_ctx = {
            let mut st = state.lock().unwrap();
            st.cfg.on_checkpoint_cmd = Some("nonexistent_quotanap_cmd_xyz_12345".to_string());
            let (_resp, ctx) = st.handle_hook(
                HookEventKind::Stop,
                HookPayload {
                    conversation_id: "conv-checkpoint-fail".to_string(),
                    model_name: "gemini-4-neon-medium".to_string(),
                    ..Default::default()
                },
                now,
                &notify,
            );
            ctx.expect("Red Stop must produce PostStopContext")
        };
        fail_ctx.dry_run = false;
        run_post_stop_actions(fail_ctx, state).await;
    }

    #[test]
    fn pre_tool_use_and_stop_heartbeat_guardrails() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mut cfg = WatcherConfig::new(repo.clone());
        cfg.keep_cache_warm = true;

        let initial = WatcherSnapshot::initial(
            repo.clone(),
            cfg.model.clone(),
            "Gemini Models".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (tx, _rx) = watch::channel(initial);
        let mut st = WatcherState::new(cfg, tx);
        let now = DateTime::parse_from_rfc3339("2026-12-22T22:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let notify = Notify::new();

        // PreToolUse with IsDaemon: true -> pass-through {}
        let (resp_daemon, _) = st.handle_hook(
            HookEventKind::PreToolUse,
            HookPayload {
                conversation_id: "c-cache".to_string(),
                tool_call: Some(json!({
                    "id": "task-daemon",
                    "name": "run_command",
                    "args": { "IsDaemon": true }
                })),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(resp_daemon, json!({ "decision": "allow" }));

        // PreToolUse with valid NotificationTimeoutSeconds in 1..=180 -> pass-through allow
        let (resp_valid, _) = st.handle_hook(
            HookEventKind::PreToolUse,
            HookPayload {
                conversation_id: "c-cache".to_string(),
                tool_call: Some(json!({
                    "id": "task-valid",
                    "name": "run_command",
                    "args": { "NotificationTimeoutSeconds": 120 }
                })),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(resp_valid, json!({ "decision": "allow" }));

        // PreToolUse with missing or >180 NotificationTimeoutSeconds -> overwrite to 180
        let (resp_overwrite, _) = st.handle_hook(
            HookEventKind::PreToolUse,
            HookPayload {
                conversation_id: "c-cache".to_string(),
                tool_call: Some(json!({
                    "id": "task-long",
                    "name": "run_command",
                    "args": { "NotificationTimeoutSeconds": 600 }
                })),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(
            resp_overwrite,
            json!({
                "decision": "allow",
                "overwrite": { "NotificationTimeoutSeconds": 180 }
            })
        );

        // Stop with fully_idle: true -> short-circuit {}
        let (resp_idle, _) = st.handle_hook(
            HookEventKind::Stop,
            HookPayload {
                conversation_id: "c-cache".to_string(),
                fully_idle: Some(true),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(resp_idle, json!({}));

        // Stop with continuation_active: true -> short-circuit {}
        let (resp_cont, _) = st.handle_hook(
            HookEventKind::Stop,
            HookPayload {
                conversation_id: "c-cache".to_string(),
                fully_idle: Some(false),
                continuation_active: Some(true),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(resp_cont, json!({}));

        // Stop with fully_idle: false and in-flight command -> fires up to 3 times, then caps at {}
        for i in 1..=3 {
            let (resp_hb, _) = st.handle_hook(
                HookEventKind::Stop,
                HookPayload {
                    conversation_id: "c-cache".to_string(),
                    fully_idle: Some(false),
                    ..Default::default()
                },
                now,
                &notify,
            );
            assert_eq!(resp_hb["decision"], "continue", "heartbeat #{i}");
            assert!(
                resp_hb["reason"]
                    .as_str()
                    .unwrap()
                    .contains("TimerCondition=\"task-long\""),
                "unexpected reason: {resp_hb}"
            );
        }
        // 4th consecutive Stop -> capped at {}
        let (resp_cap, _) = st.handle_hook(
            HookEventKind::Stop,
            HookPayload {
                conversation_id: "c-cache".to_string(),
                fully_idle: Some(false),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(resp_cap, json!({}));

        // Red-zone Stop -> short-circuit {} even if heartbeats reset
        st.conversations
            .get_mut("c-cache")
            .unwrap()
            .consecutive_heartbeats = 0;
        st.apply_poll_success(make_usage(0.05), now);
        let (resp_red, _) = st.handle_hook(
            HookEventKind::Stop,
            HookPayload {
                conversation_id: "c-cache".to_string(),
                fully_idle: Some(false),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(resp_red, json!({}));
    }

    #[test]
    fn pre_invocation_zero_token_advisories_for_compact_and_model_switch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        fs::write(&transcript, vec![b'x'; 600_000]).unwrap();

        let cfg = WatcherConfig::new(repo.clone());
        let initial = WatcherSnapshot::initial(
            repo.clone(),
            cfg.model.clone(),
            "Gemini Models".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (tx, _rx) = watch::channel(initial);
        let mut st = WatcherState::new(cfg, tx);
        let now = DateTime::parse_from_rfc3339("2026-12-22T22:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let notify = Notify::new();
        st.apply_poll_success(make_usage(0.90), now);

        // First PreInvocation with bloated transcript -> 0-token user_markdown (/compact)
        let (r1, _) = st.handle_hook(
            HookEventKind::PreInvocation,
            HookPayload {
                conversation_id: "c-adv".to_string(),
                model_name: "gemini-4-neon-medium".to_string(),
                transcript_path: Some(transcript.display().to_string()),
                ..Default::default()
            },
            now,
            &notify,
        );
        assert_eq!(r1["injectSteps"][0]["systemMessage"]["systemMessage"], "");
        assert!(
            r1["injectSteps"][0]["systemMessage"]["metadata"]["user_markdown"]
                .as_str()
                .unwrap()
                .contains("/compact")
        );

        // Second PreInvocation with mid-thread model switch -> 0-token user_markdown (model switch)
        let (r2, _) = st.handle_hook(
            HookEventKind::PreInvocation,
            HookPayload {
                conversation_id: "c-adv".to_string(),
                model_name: "gemini-4-carbon-high".to_string(),
                transcript_path: Some(transcript.display().to_string()),
                ..Default::default()
            },
            now + ChronoDuration::seconds(10),
            &notify,
        );
        assert_eq!(r2["injectSteps"][0]["systemMessage"]["systemMessage"], "");
        let md2 = r2["injectSteps"][0]["systemMessage"]["metadata"]["user_markdown"]
            .as_str()
            .unwrap();
        assert!(md2.contains("gemini-4-neon-medium -> gemini-4-carbon-high"));
        // /compact already warned once, so it should not repeat
        assert!(!md2.contains("/compact"));
    }

    #[tokio::test]
    async fn global_mode_routes_handoffs_per_repo_and_skips_non_git_dirs() {
        let tmp = TempDir::new().unwrap();
        let repo_alpha = tmp.path().join("repo-alpha");
        let repo_alpha_sub = repo_alpha.join("src");
        let repo_beta = tmp.path().join("repo-beta");
        let repo_wt = tmp.path().join("repo-wt");
        let repo_wt_sub = repo_wt.join("pkg");
        let scratch = tmp.path().join("scratch");

        fs::create_dir_all(repo_alpha.join(".git")).unwrap();
        fs::create_dir_all(&repo_alpha_sub).unwrap();
        fs::create_dir_all(repo_beta.join(".git")).unwrap();
        fs::create_dir_all(&repo_wt_sub).unwrap();
        fs::write(
            repo_wt.join(".git"),
            "gitdir: /tmp/fake-main/.git/worktrees/repo-wt\n",
        )
        .unwrap();
        fs::create_dir_all(&scratch).unwrap();

        let mut cfg = WatcherConfig::new(tmp.path().to_path_buf());
        cfg.global_mode = true;
        cfg.dry_run = false;
        cfg.wake_dir = Some(tmp.path().join("wake"));
        cfg.history_path = Some(tmp.path().join("history.jsonl"));

        let initial = WatcherSnapshot::initial(
            cfg.repo_root.clone(),
            cfg.model.clone(),
            "Gemini Models".to_string(),
            cfg.thresholds.yellow,
            cfg.thresholds.red,
            cfg.red_grace_turns,
        );
        let (tx, rx) = watch::channel(initial);
        let state = Arc::new(Mutex::new(WatcherState::new(cfg, tx)));
        let now = DateTime::parse_from_rfc3339("2026-12-28T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let notify = Notify::new();

        {
            let mut st = state.lock().unwrap();
            st.apply_poll_success(make_usage(0.05), now);
        }

        // 1. Conversation in repo-alpha -> routes PostStopContext to repo-alpha and writes handoff.json there.
        let alpha_ctx = {
            let mut st = state.lock().unwrap();
            let (r_pre, _) = st.handle_hook(
                HookEventKind::PreInvocation,
                HookPayload {
                    conversation_id: "conv-alpha".to_string(),
                    model_name: "gemini-4-neon-medium".to_string(),
                    cwd: repo_alpha_sub.display().to_string(),
                    ..Default::default()
                },
                now,
                &notify,
            );
            let expected_alpha_handoff = std::fs::canonicalize(&repo_alpha)
                .unwrap_or_else(|_| repo_alpha.clone())
                .join(".quotanap")
                .join("handoff.json");
            assert!(
                r_pre["injectSteps"][0]["systemMessage"]["systemMessage"]
                    .as_str()
                    .unwrap()
                    .contains(&expected_alpha_handoff.display().to_string())
            );
            let (_, ctx) = st.handle_hook(
                HookEventKind::Stop,
                HookPayload {
                    conversation_id: "conv-alpha".to_string(),
                    cwd: repo_alpha_sub.display().to_string(),
                    termination_reason: Some("checkpoint".to_string()),
                    ..Default::default()
                },
                now + ChronoDuration::seconds(5),
                &notify,
            );
            ctx
        };
        let alpha_ctx = alpha_ctx.expect("repo-alpha should produce PostStopContext");
        assert_eq!(alpha_ctx.repo_root, fs::canonicalize(&repo_alpha).unwrap());
        run_post_stop_actions(alpha_ctx, Arc::clone(&state)).await;
        assert!(repo_alpha.join(".quotanap").join("handoff.json").exists());
        assert!(!repo_beta.join(".quotanap").join("handoff.json").exists());

        // 2. Conversation in git worktree (.git file) -> routes to repo-wt with [repo-wt] prefix.
        let wt_ctx = {
            let mut st = state.lock().unwrap();
            let _ = st.handle_hook(
                HookEventKind::PreInvocation,
                HookPayload {
                    conversation_id: "conv-wt".to_string(),
                    model_name: "gemini-4-neon-medium".to_string(),
                    cwd: repo_wt_sub.display().to_string(),
                    ..Default::default()
                },
                now + ChronoDuration::seconds(10),
                &notify,
            );
            let (_, ctx) = st.handle_hook(
                HookEventKind::Stop,
                HookPayload {
                    conversation_id: "conv-wt".to_string(),
                    cwd: repo_wt_sub.display().to_string(),
                    termination_reason: Some("checkpoint".to_string()),
                    ..Default::default()
                },
                now + ChronoDuration::seconds(15),
                &notify,
            );
            ctx
        };
        let wt_ctx = wt_ctx.expect("worktree should produce PostStopContext");
        assert_eq!(wt_ctx.repo_root, fs::canonicalize(&repo_wt).unwrap());

        // 3. Conversation in non-git dir -> skips PostStopContext cleanly (non-blocking).
        let scratch_ctx = {
            let mut st = state.lock().unwrap();
            let _ = st.handle_hook(
                HookEventKind::PreInvocation,
                HookPayload {
                    conversation_id: "conv-scratch".to_string(),
                    model_name: "gemini-4-neon-medium".to_string(),
                    cwd: scratch.display().to_string(),
                    ..Default::default()
                },
                now + ChronoDuration::seconds(20),
                &notify,
            );
            let (_, ctx) = st.handle_hook(
                HookEventKind::Stop,
                HookPayload {
                    conversation_id: "conv-scratch".to_string(),
                    cwd: scratch.display().to_string(),
                    termination_reason: Some("checkpoint".to_string()),
                    ..Default::default()
                },
                now + ChronoDuration::seconds(25),
                &notify,
            );
            ctx
        };
        assert!(
            scratch_ctx.is_none(),
            "non-git directory in global mode must skip handoff/git mutation"
        );
        assert!(!scratch.join(".quotanap").exists());

        let snap = rx.borrow().clone();
        assert!(snap.global_mode);
        assert_eq!(snap.active_repos_count, 2);
        assert!(
            snap.recent_events
                .iter()
                .any(|e| e.summary.starts_with("[repo-wt] "))
        );
    }
}
