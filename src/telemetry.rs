use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::quota::{QuotaZone, UsageData};

pub const DEFAULT_BURN_WINDOW_SECS: i64 = 15 * 60;
pub const DEFAULT_MAX_SAMPLES: usize = 30;
pub const DEFAULT_MIN_SPAN_SECS: i64 = 10;
pub const RESET_JUMP_THRESHOLD: f64 = 0.02;
pub const MAX_EVENTS: usize = 500;
pub const FRACTION_DROP_EPSILON: f64 = 1e-9;
pub const PCT_COMPARE_EPSILON: f64 = 1e-9;

#[derive(Debug, Clone, Default)]
struct BucketWindow {
    samples: VecDeque<(DateTime<Utc>, f64)>,
    last_reset_time: Option<DateTime<Utc>>,
    last_fraction: Option<f64>,
    session_start_fraction: Option<f64>,
    last_drop_pct: Option<f64>,
}

/// Tracks per-`(group_name, bucket_id)` quota samples in a sliding window and computes
/// OLS linear regression burn rate (`%/min` and `%/hr`), session weekly delta, and
/// hybrid single-turn/poll drop deltas with automatic bucket-reset detection.
#[derive(Debug, Clone)]
pub struct BurnTracker {
    window: Duration,
    max_samples: usize,
    min_span: Duration,
    buckets: HashMap<(String, String), BucketWindow>,
    turn_active: bool,
    turn_pending_close: bool,
    last_pre_invocation_at: Option<DateTime<Utc>>,
    last_poll_at: Option<DateTime<Utc>>,
    turn_start_fractions: HashMap<(String, String), f64>,
    group_last_turn_delta_pct: HashMap<String, f64>,
}

impl Default for BurnTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl BurnTracker {
    pub fn new() -> Self {
        Self::with_config(
            Duration::seconds(DEFAULT_BURN_WINDOW_SECS),
            DEFAULT_MAX_SAMPLES,
            Duration::seconds(DEFAULT_MIN_SPAN_SECS),
        )
    }

    pub fn with_config(window: Duration, max_samples: usize, min_span: Duration) -> Self {
        Self {
            window: window.max(Duration::seconds(1)),
            max_samples: max_samples.max(2),
            min_span: min_span.max(Duration::seconds(1)),
            buckets: HashMap::new(),
            turn_active: false,
            turn_pending_close: false,
            last_pre_invocation_at: None,
            last_poll_at: None,
            turn_start_fractions: HashMap::new(),
            group_last_turn_delta_pct: HashMap::new(),
        }
    }

    /// Helper constructor with a configurable minimum sample span (useful in unit tests).
    pub fn with_min_span_secs(min_span_secs: i64) -> Self {
        let min_span = if min_span_secs <= 0 {
            Duration::seconds(1)
        } else {
            Duration::try_seconds(min_span_secs).unwrap_or(Duration::MAX)
        };
        Self::with_config(
            Duration::seconds(DEFAULT_BURN_WINDOW_SECS),
            DEFAULT_MAX_SAMPLES,
            min_span,
        )
    }

    fn key(group_name: &str, bucket_id: &str) -> (String, String) {
        (group_name.to_ascii_lowercase(), bucket_id.to_string())
    }

    fn record_sample_internal(
        &mut self,
        group_name: &str,
        bucket_id: &str,
        ts: DateTime<Utc>,
        remaining_fraction: f64,
        reset_time: Option<&str>,
    ) -> (bool, Option<f64>) {
        if !remaining_fraction.is_finite() {
            return (false, None);
        }
        let parsed_reset = reset_time.and_then(|raw| {
            DateTime::parse_from_rfc3339(raw)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });

        let key = Self::key(group_name, bucket_id);
        let group_key = key.0.clone();
        let entry = self.buckets.entry(key.clone()).or_default();

        let prev_fraction = entry.last_fraction;
        let fraction_jumped =
            prev_fraction.is_some_and(|prev| remaining_fraction > prev + RESET_JUMP_THRESHOLD);
        let reset_advanced = matches!(
            (entry.last_reset_time, parsed_reset),
            (Some(prev), Some(curr))
                if prev > DateTime::<Utc>::UNIX_EPOCH && curr > prev
        );
        let refreshed = fraction_jumped || reset_advanced;
        let mut drop_pct = None;

        if refreshed {
            entry.samples.clear();
            entry.session_start_fraction = Some(remaining_fraction);
            entry.last_drop_pct = None;
            self.turn_start_fractions.remove(&key);
            self.group_last_turn_delta_pct.remove(&group_key);
        } else {
            if entry.session_start_fraction.is_none() {
                entry.session_start_fraction = Some(remaining_fraction);
            }
            if let Some(prev) = prev_fraction
                && remaining_fraction < prev - FRACTION_DROP_EPSILON
            {
                let poll_drop_pct = (prev - remaining_fraction) * 100.0;
                let turn_drop_pct = self
                    .turn_start_fractions
                    .get(&key)
                    .map_or(0.0, |start| (start - remaining_fraction).max(0.0) * 100.0);
                let combined_drop = poll_drop_pct.max(turn_drop_pct);
                entry.last_drop_pct = Some(combined_drop);
                drop_pct = Some(combined_drop);
            }
        }

        if entry
            .samples
            .back()
            .is_some_and(|(last_ts, _)| ts < *last_ts)
        {
            entry.samples.clear();
        }

        let cutoff = ts - self.window;
        while entry
            .samples
            .front()
            .is_some_and(|(front_ts, _)| *front_ts < cutoff)
        {
            entry.samples.pop_front();
        }

        if let Some((last_ts, last_val)) = entry.samples.back_mut()
            && *last_ts == ts
        {
            *last_val = remaining_fraction;
        } else {
            entry.samples.push_back((ts, remaining_fraction));
        }

        while entry.samples.len() > self.max_samples {
            entry.samples.pop_front();
        }

        entry.last_fraction = Some(remaining_fraction);
        if parsed_reset.is_some() {
            entry.last_reset_time = parsed_reset;
        }

        (refreshed, drop_pct)
    }

    pub fn record_sample(
        &mut self,
        group_name: &str,
        bucket_id: &str,
        ts: DateTime<Utc>,
        remaining_fraction: f64,
        reset_time: Option<&str>,
    ) {
        let (_, drop_pct) =
            self.record_sample_internal(group_name, bucket_id, ts, remaining_fraction, reset_time);
        if let Some(drop) = drop_pct {
            self.group_last_turn_delta_pct
                .insert(group_name.to_ascii_lowercase(), drop);
        }
    }

    pub fn record_usage(&mut self, data: &UsageData, ts: DateTime<Utc>) {
        let mut max_drop_in_poll: HashMap<String, f64> = HashMap::new();
        let mut refreshed_groups: HashSet<String> = HashSet::new();

        for group in &data.groups {
            let gkey = group.name.to_ascii_lowercase();
            for bucket in &group.buckets {
                let (refreshed, drop_pct) = self.record_sample_internal(
                    &group.name,
                    &bucket.id,
                    ts,
                    bucket.remaining_fraction,
                    Some(&bucket.reset_time),
                );
                if refreshed {
                    refreshed_groups.insert(gkey.clone());
                }
                if let Some(drop) = drop_pct {
                    max_drop_in_poll
                        .entry(gkey.clone())
                        .and_modify(|m| {
                            if drop > *m {
                                *m = drop;
                            }
                        })
                        .or_insert(drop);
                }
            }
        }

        for g in refreshed_groups {
            if !max_drop_in_poll.contains_key(&g) {
                self.group_last_turn_delta_pct.remove(&g);
            }
        }
        for (g, max_drop) in max_drop_in_poll {
            self.group_last_turn_delta_pct.insert(g, max_drop);
        }

        self.last_poll_at = Some(ts);
        if self.turn_pending_close {
            self.turn_active = false;
            self.turn_pending_close = false;
            self.turn_start_fractions.clear();
        }
    }

    pub fn on_pre_invocation(&mut self, now: DateTime<Utc>) {
        self.last_pre_invocation_at = Some(now);
        if !self.turn_active || self.turn_pending_close {
            self.turn_active = true;
            self.turn_pending_close = false;
            self.turn_start_fractions = self
                .buckets
                .iter()
                .filter_map(|(k, b)| b.last_fraction.map(|f| (k.clone(), f)))
                .collect();
        }
    }

    pub fn on_post_invocation(&mut self, will_poll_shortly: bool) {
        if !self.turn_active {
            return;
        }
        let polled_during_turn = match (self.last_pre_invocation_at, self.last_poll_at) {
            (Some(pre), Some(poll)) => poll >= pre,
            _ => false,
        };
        if polled_during_turn && !will_poll_shortly {
            self.turn_active = false;
            self.turn_pending_close = false;
            self.turn_start_fractions.clear();
        } else {
            self.turn_pending_close = true;
        }
    }

    pub fn on_stop(&mut self) {
        self.turn_active = false;
        self.turn_pending_close = false;
        self.turn_start_fractions.clear();
    }

    pub fn sample_count(&self, group_name: &str, bucket_id: &str) -> usize {
        self.buckets
            .get(&Self::key(group_name, bucket_id))
            .map_or(0, |b| b.samples.len())
    }

    /// Computes OLS linear regression burn rate in `%/min` (clamped at `>= 0.0`),
    /// requiring at least `min_span` elapsed between the earliest and latest retained sample.
    pub fn burn_rate_pct_per_min_with_min_span(
        &self,
        group_name: &str,
        bucket_id: &str,
        min_span: Duration,
    ) -> Option<f64> {
        let bucket = self.buckets.get(&Self::key(group_name, bucket_id))?;
        if bucket.samples.len() < 2 {
            return None;
        }
        let first_ts = bucket.samples.front()?.0;
        let last_ts = bucket.samples.back()?.0;
        let required_span = min_span.max(Duration::seconds(1));
        if last_ts - first_ts < required_span {
            return None;
        }

        let n = bucket.samples.len() as f64;
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        for (ts, frac) in &bucket.samples {
            let x_min = (*ts - first_ts).num_milliseconds() as f64 / 60_000.0;
            sum_x += x_min;
            sum_y += *frac;
        }
        let x_mean = sum_x / n;
        let y_mean = sum_y / n;

        let mut num = 0.0;
        let mut den = 0.0;
        for (ts, frac) in &bucket.samples {
            let x_min = (*ts - first_ts).num_milliseconds() as f64 / 60_000.0;
            let dx = x_min - x_mean;
            let dy = *frac - y_mean;
            num += dx * dy;
            den += dx * dx;
        }

        if den <= 1e-12 {
            return None;
        }
        let slope_per_min = num / den;
        let burn = (-slope_per_min * 100.0).max(0.0);
        if burn.is_finite() { Some(burn) } else { None }
    }

    /// Computes OLS linear regression burn rate in `%/min` (clamped at `>= 0.0`).
    /// Returns `None` if fewer than 2 samples exist or the time span is below `min_span`.
    pub fn burn_rate_pct_per_min(&self, group_name: &str, bucket_id: &str) -> Option<f64> {
        self.burn_rate_pct_per_min_with_min_span(group_name, bucket_id, self.min_span)
    }

    pub fn burn_rate_pct_per_hr(&self, group_name: &str, bucket_id: &str) -> Option<f64> {
        self.burn_rate_pct_per_min(group_name, bucket_id)
            .map(|r| r * 60.0)
    }

    pub fn burn_rate_pct_per_hr_with_min_span(
        &self,
        group_name: &str,
        bucket_id: &str,
        min_span: Duration,
    ) -> Option<f64> {
        self.burn_rate_pct_per_min_with_min_span(group_name, bucket_id, min_span)
            .map(|r| r * 60.0)
    }

    pub fn max_group_burn_rate_pct_per_hr(
        &self,
        data: &UsageData,
        group_name: &str,
    ) -> Option<f64> {
        let group = data
            .groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(group_name))?;
        group
            .buckets
            .iter()
            .filter_map(|b| self.burn_rate_pct_per_hr(&group.name, &b.id))
            .fold(None, |acc, r| Some(acc.map_or(r, |m| m.max(r))))
    }

    pub fn max_group_burn_rate_pct_per_hr_with_min_span(
        &self,
        data: &UsageData,
        group_name: &str,
        min_span_secs: u64,
    ) -> Option<f64> {
        let min_span = i64::try_from(min_span_secs)
            .ok()
            .and_then(Duration::try_seconds)
            .unwrap_or(Duration::MAX);
        let group = data
            .groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(group_name))?;
        group
            .buckets
            .iter()
            .filter_map(|b| self.burn_rate_pct_per_hr_with_min_span(&group.name, &b.id, min_span))
            .fold(None, |acc, r| Some(acc.map_or(r, |m| m.max(r))))
    }

    pub fn session_delta_pct(&self, group_name: &str, bucket_id: &str) -> Option<f64> {
        let bucket = self.buckets.get(&Self::key(group_name, bucket_id))?;
        let start = bucket.session_start_fraction?;
        let current = bucket.last_fraction?;
        Some(((start - current).max(0.0)) * 100.0)
    }

    pub fn session_weekly_delta_pct(&self, data: &UsageData, group_name: &str) -> Option<f64> {
        let group = data
            .groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(group_name))?;
        group
            .buckets
            .iter()
            .filter(|b| b.window.eq_ignore_ascii_case("weekly"))
            .filter_map(|b| self.session_delta_pct(&group.name, &b.id))
            .fold(None, |acc, d| Some(acc.map_or(d, |m| m.max(d))))
    }

    pub fn group_last_turn_delta_pct(&self, group_name: &str) -> Option<f64> {
        self.group_last_turn_delta_pct
            .get(&group_name.to_ascii_lowercase())
            .copied()
    }
}

/// Estimates seconds remaining until `remaining_fraction` crosses below `red_threshold`
/// given the current burn rate in `%/min`.
pub fn eta_to_red_secs(
    remaining_fraction: f64,
    red_threshold: f64,
    burn_pct_per_min: Option<f64>,
) -> Option<u64> {
    if !remaining_fraction.is_finite() || !red_threshold.is_finite() {
        return None;
    }
    if remaining_fraction < red_threshold {
        return Some(0);
    }
    let rate = burn_pct_per_min?;
    if !rate.is_finite() || rate <= 0.001 {
        return None;
    }
    let pct_above_red = (remaining_fraction - red_threshold) * 100.0;
    let secs = (pct_above_red / rate) * 60.0;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    if secs >= u64::MAX as f64 {
        Some(u64::MAX)
    } else {
        Some(secs.round() as u64)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryEventKind {
    WatcherStarted,
    WatcherDetached,
    PreInvocation,
    PreToolUse,
    PostToolUse,
    PostInvocation,
    Stop,
    QuotaPoll,
    QuotaError,
    InjectYellow,
    InjectRed,
    Terminate,
    ManualCheckpoint,
    HandoffSynthesized,
    NotifySent,
    TimerScheduled,
    CacheHeartbeat,
    CompactAdvisory,
    ModelSwitch,
}

impl fmt::Display for TelemetryEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::WatcherStarted => "START",
            Self::WatcherDetached => "DETACH",
            Self::PreInvocation => "PRE",
            Self::PreToolUse => "PRE_TOOL",
            Self::PostToolUse => "TOOL",
            Self::PostInvocation => "POST",
            Self::Stop => "STOP",
            Self::QuotaPoll => "POLL",
            Self::QuotaError => "POLL_ERR",
            Self::InjectYellow => "YELLOW",
            Self::InjectRed => "RED",
            Self::Terminate => "TERM",
            Self::ManualCheckpoint => "CKPT",
            Self::HandoffSynthesized => "HANDOFF",
            Self::NotifySent => "NOTIFY",
            Self::TimerScheduled => "TIMER",
            Self::CacheHeartbeat => "CACHE",
            Self::CompactAdvisory => "COMPACT",
            Self::ModelSwitch => "MODEL",
        };
        f.write_str(label)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelemetryEvent {
    pub seq: u64,
    pub timestamp: DateTime<Utc>,
    pub kind: TelemetryEventKind,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct EventRingBuffer {
    capacity: usize,
    next_seq: u64,
    events: VecDeque<TelemetryEvent>,
}

impl Default for EventRingBuffer {
    fn default() -> Self {
        Self::new(MAX_EVENTS)
    }
}

impl EventRingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            next_seq: 1,
            events: VecDeque::with_capacity(capacity.min(MAX_EVENTS)),
        }
    }

    pub fn push(
        &mut self,
        timestamp: DateTime<Utc>,
        kind: TelemetryEventKind,
        summary: impl Into<String>,
    ) -> &TelemetryEvent {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.events.len() >= self.capacity {
            self.events.pop_front();
        }
        self.events.push_back(TelemetryEvent {
            seq,
            timestamp,
            kind,
            summary: summary.into(),
        });
        self.events.back().expect("just pushed")
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn snapshot(&self) -> Vec<TelemetryEvent> {
        self.events.iter().cloned().collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BucketSnapshot {
    pub id: String,
    pub name: String,
    pub window: String,
    pub remaining_fraction: f64,
    pub reset_time: String,
    pub parsed_reset_time: Option<DateTime<Utc>>,
    pub burn_pct_per_min: Option<f64>,
    pub eta_to_red_secs: Option<u64>,
}

fn default_burn_rate_cap_pct_per_hr() -> f64 {
    crate::config::DEFAULT_MAX_BURN_RATE_PCT_PER_HR
}

fn default_dynamic_red_pct() -> f64 {
    8.0
}

fn default_max_session_weekly_pct() -> f64 {
    crate::config::DEFAULT_MAX_SESSION_WEEKLY_PCT
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatcherSnapshot {
    pub repo_root: PathBuf,
    pub active_conversation_id: Option<String>,
    pub active_model: String,
    pub active_group: String,
    pub zone: Option<QuotaZone>,
    pub bucket_5h: Option<BucketSnapshot>,
    pub bucket_weekly: Option<BucketSnapshot>,
    pub buckets: Vec<BucketSnapshot>,
    pub manual_checkpoint_armed: bool,
    pub last_poll_at: Option<DateTime<Utc>>,
    pub last_poll_error: Option<String>,
    #[serde(default)]
    pub poll_secs: u64,
    #[serde(default)]
    pub consecutive_poll_errors: u32,
    #[serde(default)]
    pub is_stale: bool,
    #[serde(default)]
    pub burn_rate_pct_per_hr: Option<f64>,
    #[serde(default)]
    pub burn_history_x10: Vec<u64>,
    #[serde(default = "default_burn_rate_cap_pct_per_hr")]
    pub burn_rate_cap_pct_per_hr: f64,
    #[serde(default = "default_dynamic_red_pct")]
    pub dynamic_red_pct: f64,
    #[serde(default)]
    pub last_turn_delta_pct: Option<f64>,
    #[serde(default)]
    pub session_weekly_delta_pct: Option<f64>,
    #[serde(default = "default_max_session_weekly_pct")]
    pub max_session_weekly_pct: f64,
    #[serde(default)]
    pub breaker_reason: Option<String>,
    #[serde(default)]
    pub pace_summary: Option<String>,
    pub recent_events: Vec<TelemetryEvent>,
    pub state_summary: String,
    pub yellow_threshold: f64,
    pub red_threshold: f64,
    pub red_grace_turns: u32,
    pub active_red_hits: u32,
    pub awaiting_handoff_stop: bool,
    pub terminated: bool,
    #[serde(default)]
    pub cache_warm_remaining_secs: Option<i64>,
    #[serde(default)]
    pub transcript_bytes: Option<u64>,
    #[serde(default)]
    pub global_mode: bool,
    #[serde(default)]
    pub active_repos_count: usize,
}

impl WatcherSnapshot {
    pub fn initial(
        repo_root: PathBuf,
        active_model: String,
        active_group: String,
        yellow_threshold: f64,
        red_threshold: f64,
        red_grace_turns: u32,
    ) -> Self {
        let burn_rate_cap_pct_per_hr = if active_model.to_ascii_lowercase().contains("carbon") {
            crate::config::DEFAULT_CARBON_BURN_RATE_PCT_PER_HR
        } else {
            crate::config::DEFAULT_MAX_BURN_RATE_PCT_PER_HR
        };
        let dynamic_red_pct = (red_threshold * 100.0).max(0.0);
        Self {
            repo_root,
            active_conversation_id: None,
            active_model,
            active_group,
            zone: None,
            bucket_5h: None,
            bucket_weekly: None,
            buckets: Vec::new(),
            manual_checkpoint_armed: false,
            last_poll_at: None,
            last_poll_error: None,
            poll_secs: 30,
            consecutive_poll_errors: 0,
            is_stale: false,
            burn_rate_pct_per_hr: None,
            burn_history_x10: Vec::new(),
            burn_rate_cap_pct_per_hr,
            dynamic_red_pct,
            last_turn_delta_pct: None,
            session_weekly_delta_pct: None,
            max_session_weekly_pct: crate::config::DEFAULT_MAX_SESSION_WEEKLY_PCT,
            breaker_reason: None,
            pace_summary: None,
            recent_events: Vec::new(),
            state_summary: "initializing (awaiting first quota poll)".to_string(),
            yellow_threshold,
            red_threshold,
            red_grace_turns,
            active_red_hits: 0,
            awaiting_handoff_stop: false,
            terminated: false,
            cache_warm_remaining_secs: None,
            transcript_bytes: None,
            global_mode: false,
            active_repos_count: 0,
        }
    }

    pub fn effective_burn_rate_pct_per_hr(&self) -> Option<f64> {
        self.burn_rate_pct_per_hr.or_else(|| {
            self.bucket_5h
                .as_ref()
                .or(self.bucket_weekly.as_ref())
                .and_then(|b| b.burn_pct_per_min)
                .map(|m| m * 60.0)
        })
    }

    pub fn effective_dynamic_red_pct(&self) -> f64 {
        let static_red_pct = if self.red_threshold.is_finite() {
            (self.red_threshold * 100.0).max(0.0)
        } else {
            0.0
        };
        let dyn_red = if self.dynamic_red_pct.is_finite() {
            self.dynamic_red_pct.max(0.0)
        } else {
            0.0
        };
        static_red_pct.max(dyn_red)
    }

    pub fn stale_threshold_secs(&self) -> u64 {
        self.poll_secs.max(1).saturating_mul(3)
    }

    pub fn is_stale_at(&self, now: DateTime<Utc>) -> bool {
        if self.is_stale {
            return true;
        }
        let Some(polled) = self.last_poll_at else {
            return false;
        };
        if self.last_poll_error.is_some() {
            return true;
        }
        let age_secs = (now - polled).num_seconds().max(0) as u64;
        age_secs > self.stale_threshold_secs()
    }
}

pub fn build_bucket_snapshots(
    data: &UsageData,
    group_name: &str,
    tracker: &BurnTracker,
    red_threshold: f64,
) -> (
    Option<BucketSnapshot>,
    Option<BucketSnapshot>,
    Vec<BucketSnapshot>,
) {
    let Some(group) = data
        .groups
        .iter()
        .find(|g| g.name.eq_ignore_ascii_case(group_name))
    else {
        return (None, None, Vec::new());
    };

    let mut bucket_5h = None;
    let mut bucket_weekly = None;
    let mut all = Vec::with_capacity(group.buckets.len());

    for b in &group.buckets {
        let parsed_reset = DateTime::parse_from_rfc3339(&b.reset_time)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
            .filter(|dt| *dt > DateTime::<Utc>::UNIX_EPOCH);
        let burn = tracker.burn_rate_pct_per_min(&group.name, &b.id);
        let eta = eta_to_red_secs(b.remaining_fraction, red_threshold, burn);
        let snap = BucketSnapshot {
            id: b.id.clone(),
            name: b.name.clone(),
            window: b.window.clone(),
            remaining_fraction: b.remaining_fraction,
            reset_time: b.reset_time.clone(),
            parsed_reset_time: parsed_reset,
            burn_pct_per_min: burn,
            eta_to_red_secs: eta,
        };
        if snap.window.eq_ignore_ascii_case("5h") && bucket_5h.is_none() {
            bucket_5h = Some(snap.clone());
        } else if snap.window.eq_ignore_ascii_case("weekly") && bucket_weekly.is_none() {
            bucket_weekly = Some(snap.clone());
        }
        all.push(snap);
    }

    (bucket_5h, bucket_weekly, all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_offset(base: DateTime<Utc>, secs: i64) -> DateTime<Utc> {
        base + Duration::seconds(secs)
    }

    #[test]
    fn burn_tracker_computes_ols_burn_rate_and_eta() {
        let base = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut tracker = BurnTracker::new();

        // Single sample -> None
        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            base,
            0.80,
            Some("2026-12-05T17:00:00Z"),
        );
        assert_eq!(
            tracker.burn_rate_pct_per_min("Gemini Models", "gemini-5h"),
            None
        );

        // Two samples spanning < 10s -> None
        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            ts_offset(base, 5),
            0.79,
            Some("2026-12-05T17:00:00Z"),
        );
        assert_eq!(
            tracker.burn_rate_pct_per_min("Gemini Models", "gemini-5h"),
            None
        );

        // Add steady linear drop of 1% per minute over 10 minutes: 0.80 -> 0.70
        let mut t2 = BurnTracker::new();
        for min in 0..=10 {
            t2.record_sample(
                "Gemini Models",
                "gemini-5h",
                ts_offset(base, min * 60),
                0.80 - (min as f64) * 0.01,
                Some("2026-12-05T17:00:00Z"),
            );
        }
        let rate = t2
            .burn_rate_pct_per_min("Gemini Models", "gemini-5h")
            .unwrap();
        assert!((rate - 1.0).abs() < 1e-6, "expected 1.0 %/min, got {rate}");

        // Remaining 0.28, red 0.08 -> 20% to go at 1%/min = 1200s
        let eta = eta_to_red_secs(0.28, 0.08, Some(rate));
        assert_eq!(eta, Some(1200));

        // Already in red -> 0s
        assert_eq!(eta_to_red_secs(0.05, 0.08, Some(rate)), Some(0));

        // Zero burn -> None
        assert_eq!(eta_to_red_secs(0.50, 0.08, Some(0.0)), None);
    }

    #[test]
    fn burn_tracker_resets_window_on_fraction_jump_or_reset_time_advance() {
        let base = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut tracker = BurnTracker::new();

        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            base,
            0.30,
            Some("2026-12-05T14:00:00Z"),
        );
        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            ts_offset(base, 120),
            0.20,
            Some("2026-12-05T14:00:00Z"),
        );
        assert_eq!(tracker.sample_count("Gemini Models", "gemini-5h"), 2);

        // Fraction jump (> +0.02) clears prior samples
        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            ts_offset(base, 180),
            1.00,
            Some("2026-12-05T14:00:00Z"),
        );
        assert_eq!(tracker.sample_count("Gemini Models", "gemini-5h"), 1);
        assert_eq!(
            tracker.burn_rate_pct_per_min("Gemini Models", "gemini-5h"),
            None
        );

        // Drop slightly, then advance reset_time -> also clears prior samples
        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            ts_offset(base, 240),
            0.99,
            Some("2026-12-05T14:00:00Z"),
        );
        assert_eq!(tracker.sample_count("Gemini Models", "gemini-5h"), 2);

        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            ts_offset(base, 300),
            0.99,
            Some("2026-12-05T19:00:00Z"),
        );
        assert_eq!(tracker.sample_count("Gemini Models", "gemini-5h"), 1);
    }

    #[test]
    fn burn_tracker_enforces_15_min_window_and_30_sample_cap() {
        let base = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut tracker = BurnTracker::new();

        // Insert 40 samples spaced by 15s (spans 10 min, exceeds 30-sample cap)
        for i in 0..40 {
            tracker.record_sample(
                "Gemini Models",
                "gemini-5h",
                ts_offset(base, i * 15),
                0.90 - (i as f64) * 0.001,
                Some("2026-12-05T17:00:00Z"),
            );
        }
        assert_eq!(tracker.sample_count("Gemini Models", "gemini-5h"), 30);

        // Sample 20 minutes later prunes all samples older than 15 minutes
        tracker.record_sample(
            "Gemini Models",
            "gemini-5h",
            ts_offset(base, 40 * 15 + 20 * 60),
            0.80,
            Some("2026-12-05T17:00:00Z"),
        );
        assert_eq!(tracker.sample_count("Gemini Models", "gemini-5h"), 1);
    }

    #[test]
    fn event_ring_buffer_bounds_at_max_events_and_increments_seq() {
        let base = Utc::now();
        let mut ring = EventRingBuffer::new(MAX_EVENTS);
        for i in 0..550 {
            ring.push(base, TelemetryEventKind::PostToolUse, format!("ev-{i}"));
        }
        assert_eq!(ring.len(), MAX_EVENTS);
        let snap = ring.snapshot();
        assert_eq!(snap.first().unwrap().summary, "ev-50");
        assert_eq!(snap.first().unwrap().seq, 51);
        assert_eq!(snap.last().unwrap().summary, "ev-549");
        assert_eq!(snap.last().unwrap().seq, 550);
    }

    #[test]
    fn burn_tracker_tracks_weekly_session_delta_and_reanchors_on_refresh() {
        let base = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut tracker = BurnTracker::new();
        let make_usage = |wk: f64, wk_reset: &str, h5: f64, h5_reset: &str| UsageData {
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
        };

        tracker.record_usage(
            &make_usage(0.90, "2099-01-10T00:00:00Z", 0.85, "2099-01-01T05:00:00Z"),
            base,
        );
        assert!(
            (tracker
                .session_weekly_delta_pct(
                    &make_usage(0.90, "2099-01-10T00:00:00Z", 0.85, "2099-01-01T05:00:00Z"),
                    "Gemini Models"
                )
                .unwrap()
                - 0.0)
                .abs()
                < 1e-9
        );

        let u2 = make_usage(0.74, "2099-01-10T00:00:00Z", 0.85, "2099-01-01T05:00:00Z");
        tracker.record_usage(&u2, ts_offset(base, 15));
        let delta = tracker
            .session_weekly_delta_pct(&u2, "Gemini Models")
            .unwrap();
        assert!((delta - 16.0).abs() < 1e-6, "expected 16%, got {delta}");

        // Weekly refresh re-anchors session baseline to 1.00
        let u3 = make_usage(1.00, "2099-01-17T00:00:00Z", 0.95, "2099-01-01T10:00:00Z");
        tracker.record_usage(&u3, ts_offset(base, 30));
        assert!(
            (tracker
                .session_weekly_delta_pct(&u3, "Gemini Models")
                .unwrap()
                - 0.0)
                .abs()
                < 1e-9
        );

        let u4 = make_usage(0.90, "2099-01-17T00:00:00Z", 0.90, "2099-01-01T10:00:00Z");
        tracker.record_usage(&u4, ts_offset(base, 45));
        let delta2 = tracker
            .session_weekly_delta_pct(&u4, "Gemini Models")
            .unwrap();
        assert!((delta2 - 10.0).abs() < 1e-6, "expected 10%, got {delta2}");
    }

    #[test]
    fn burn_tracker_hybrid_turn_and_poll_drops_preserve_across_unchanged_polls_and_reset() {
        let base = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut tracker = BurnTracker::new();
        let make_usage = |h5: f64, reset: &str| UsageData {
            groups: vec![crate::quota::ModelGroup {
                name: "Gemini Models".to_string(),
                description: String::new(),
                buckets: vec![
                    crate::quota::QuotaBucket {
                        id: "gemini-weekly".to_string(),
                        name: "Weekly".to_string(),
                        window: "weekly".to_string(),
                        remaining_fraction: 0.95,
                        reset_time: "2099-01-10T00:00:00Z".to_string(),
                    },
                    crate::quota::QuotaBucket {
                        id: "gemini-5h".to_string(),
                        name: "5h".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: h5,
                        reset_time: reset.to_string(),
                    },
                ],
            }],
        };

        tracker.record_usage(&make_usage(0.22, "2099-01-01T05:00:00Z"), base);
        tracker.on_pre_invocation(ts_offset(base, 1));
        // Mid-turn poll 0.22 -> 0.19 (3%), then post-turn poll 0.19 -> 0.15 (4%) => total turn drop 7%
        tracker.record_usage(
            &make_usage(0.19, "2099-01-01T05:00:00Z"),
            ts_offset(base, 12),
        );
        assert!((tracker.group_last_turn_delta_pct("Gemini Models").unwrap() - 3.0).abs() < 1e-6);
        tracker.on_post_invocation(true);
        tracker.record_usage(
            &make_usage(0.15, "2099-01-01T05:00:00Z"),
            ts_offset(base, 15),
        );
        assert!((tracker.group_last_turn_delta_pct("Gemini Models").unwrap() - 7.0).abs() < 1e-6);

        // Unchanged poll does not wipe out last_turn_delta_pct
        tracker.record_usage(
            &make_usage(0.15, "2099-01-01T05:00:00Z"),
            ts_offset(base, 30),
        );
        assert!((tracker.group_last_turn_delta_pct("Gemini Models").unwrap() - 7.0).abs() < 1e-6);

        // Quota refresh clears both velocity and last_turn_delta_pct
        tracker.record_usage(
            &make_usage(0.25, "2099-01-01T10:00:00Z"),
            ts_offset(base, 40),
        );
        assert_eq!(tracker.group_last_turn_delta_pct("Gemini Models"), None);
        assert_eq!(
            tracker.burn_rate_pct_per_hr("Gemini Models", "gemini-5h"),
            None
        );

        // Poll during turn + immediate PostInvocation(!will_poll) closes turn so next drop isn't summed
        tracker.on_pre_invocation(ts_offset(base, 41));
        tracker.record_usage(
            &make_usage(0.20, "2099-01-01T10:00:00Z"),
            ts_offset(base, 42),
        );
        tracker.on_post_invocation(false);
        tracker.record_usage(
            &make_usage(0.16, "2099-01-01T10:00:00Z"),
            ts_offset(base, 43),
        );
        assert!((tracker.group_last_turn_delta_pct("Gemini Models").unwrap() - 4.0).abs() < 1e-6);
    }

    #[test]
    fn watcher_snapshot_deserializes_legacy_json_with_r2_defaults() {
        let mut snap = WatcherSnapshot::initial(
            PathBuf::from("/tmp/repo"),
            "gemini-4-neon-medium".to_string(),
            "Gemini Models".to_string(),
            0.20,
            0.08,
            2,
        );
        let mut val = serde_json::to_value(&snap).unwrap();
        let obj = val.as_object_mut().unwrap();
        for key in [
            "burn_rate_pct_per_hr",
            "burn_rate_cap_pct_per_hr",
            "dynamic_red_pct",
            "last_turn_delta_pct",
            "session_weekly_delta_pct",
            "max_session_weekly_pct",
            "breaker_reason",
        ] {
            obj.remove(key);
        }
        let decoded: WatcherSnapshot = serde_json::from_value(val).unwrap();
        snap.burn_rate_cap_pct_per_hr = 75.0;
        snap.dynamic_red_pct = 8.0;
        snap.max_session_weekly_pct = 15.0;
        assert_eq!(decoded, snap);
    }

    #[test]
    fn burn_tracker_separates_10s_telemetry_from_120s_breaker_window() {
        let base = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut tracker = BurnTracker::new();
        let make_usage = |h5: f64| UsageData {
            groups: vec![crate::quota::ModelGroup {
                name: "Gemini Models".to_string(),
                description: String::new(),
                buckets: vec![crate::quota::QuotaBucket {
                    id: "gemini-5h".to_string(),
                    name: "5h".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: h5,
                    reset_time: "2099-01-01T05:00:00Z".to_string(),
                }],
            }],
        };

        let u0 = make_usage(0.80);
        tracker.record_usage(&u0, base);

        // 1% drop over 15s => 4.0%/min (240%/hr)
        let u15 = make_usage(0.79);
        tracker.record_usage(&u15, ts_offset(base, 15));
        let rate_10s = tracker
            .burn_rate_pct_per_min("Gemini Models", "gemini-5h")
            .unwrap();
        assert!((rate_10s - 4.0).abs() < 1e-6);
        assert_eq!(
            tracker.max_group_burn_rate_pct_per_hr_with_min_span(&u15, "Gemini Models", 120),
            None
        );
        assert!(
            tracker
                .max_group_burn_rate_pct_per_hr_with_min_span(&u15, "Gemini Models", 10)
                .is_some_and(|r| (r - 240.0).abs() < 1e-4)
        );

        // Sample at 120s with 0.77 (linear 1.5%/min = 90%/hr) satisfies 120s breaker window
        let u120 = make_usage(0.77);
        tracker.record_usage(&u120, ts_offset(base, 120));
        let rate_120s = tracker
            .max_group_burn_rate_pct_per_hr_with_min_span(&u120, "Gemini Models", 120)
            .unwrap();
        assert!(rate_120s > 75.0);
    }

    #[test]
    fn burn_tracker_handles_extreme_min_span_secs_without_panicking() {
        let base = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let make_usage = |h5: f64| UsageData {
            groups: vec![crate::quota::ModelGroup {
                name: "Gemini Models".to_string(),
                description: String::new(),
                buckets: vec![crate::quota::QuotaBucket {
                    id: "gemini-5h".to_string(),
                    name: "5h".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: h5,
                    reset_time: "2099-01-01T05:00:00Z".to_string(),
                }],
            }],
        };

        let mut tracker = BurnTracker::new();
        tracker.record_usage(&make_usage(0.80), base);
        let u2 = make_usage(0.78);
        tracker.record_usage(&u2, ts_offset(base, 120));

        let max_delta_secs = (i64::MAX / 1_000) as u64;
        for extreme_u64 in [
            max_delta_secs,
            max_delta_secs + 1,
            i64::MAX as u64,
            u64::MAX,
        ] {
            assert_eq!(
                tracker.max_group_burn_rate_pct_per_hr_with_min_span(
                    &u2,
                    "Gemini Models",
                    extreme_u64
                ),
                None
            );
        }

        for extreme_i64 in [
            i64::MIN,
            0,
            i64::MAX / 1_000,
            (i64::MAX / 1_000) + 1,
            i64::MAX,
        ] {
            let mut t = BurnTracker::with_min_span_secs(extreme_i64);
            t.record_usage(&make_usage(0.80), base);
            t.record_usage(&u2, ts_offset(base, 120));
            let rate = t.burn_rate_pct_per_hr("Gemini Models", "gemini-5h");
            if extreme_i64 <= 120 {
                assert!(rate.is_some());
            } else {
                assert_eq!(rate, None);
            }
        }
    }
}
