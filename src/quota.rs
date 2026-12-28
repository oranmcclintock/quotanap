#[cfg(test)]
use std::ffi::OsStr;
use std::future::Future;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

pub const GEMINI_GROUP: &str = "Gemini Models";
pub const THIRD_PARTY_GROUP: &str = "Claude and GPT models";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaThresholds {
    pub yellow: f64,
    pub red: f64,
    pub resume_buffer_secs: i64,
}

impl Default for QuotaThresholds {
    fn default() -> Self {
        Self {
            yellow: 0.20,
            red: 0.08,
            resume_buffer_secs: 120,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QuotaZone {
    Green,
    Yellow,
    Red,
}

impl QuotaThresholds {
    pub fn validate(&self) -> Result<()> {
        if !self.red.is_finite() || !self.yellow.is_finite() {
            bail!(
                "quota thresholds must be finite (red={}, yellow={})",
                self.red,
                self.yellow
            );
        }
        if !(0.0..=1.0).contains(&self.red) || !(0.0..=1.0).contains(&self.yellow) {
            bail!(
                "quota thresholds must be within [0.0, 1.0] (red={}, yellow={})",
                self.red,
                self.yellow
            );
        }
        if self.red > self.yellow {
            bail!(
                "quota red threshold ({}) must not exceed yellow threshold ({})",
                self.red,
                self.yellow
            );
        }
        if self.resume_buffer_secs < 0 {
            bail!(
                "quota resume_buffer_secs must be non-negative (got {})",
                self.resume_buffer_secs
            );
        }
        Ok(())
    }

    pub fn classify(&self, remaining_fraction: f64) -> QuotaZone {
        if remaining_fraction < self.red {
            QuotaZone::Red
        } else if remaining_fraction <= self.yellow {
            QuotaZone::Yellow
        } else {
            QuotaZone::Green
        }
    }
}

pub fn validate_fraction(bucket_id: &str, f: f64) -> Result<()> {
    if !f.is_finite() || !(0.0..=1.0).contains(&f) {
        bail!(
            "invalid remaining_fraction for bucket '{bucket_id}': {f} (expected finite value in [0.0, 1.0])"
        );
    }
    Ok(())
}

#[derive(Debug, Deserialize, Clone)]
pub struct UsageCliOutput {
    pub status: String,
    pub command: Option<UsageCommand>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct UsageCommand {
    pub name: String,
    pub data: UsageData,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UsageData {
    pub groups: Vec<ModelGroup>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ModelGroup {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub buckets: Vec<QuotaBucket>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct QuotaBucket {
    pub id: String,
    pub name: String,
    pub window: String,
    pub remaining_fraction: f64,
    #[serde(default)]
    pub reset_time: String,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct GroupEvaluation {
    pub group: String,
    pub constraining_bucket: String,
    pub constraining_window: String,
    pub remaining_fraction: f64,
    pub zone: QuotaZone,
    pub resume_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(tag = "action", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QuotaDecision {
    Proceed {
        model: String,
        evaluation: GroupEvaluation,
    },
    Failover {
        from_model: String,
        to_model: String,
        primary_evaluation: GroupEvaluation,
        fallback_evaluation: GroupEvaluation,
    },
    Exhausted {
        model: String,
        evaluation: GroupEvaluation,
    },
}

/// Maps an Antigravity model ID to the quota group name reported by `/usage`.
pub fn model_to_group_name(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("claude")
        || lower.starts_with("gpt")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
    {
        THIRD_PARTY_GROUP
    } else {
        GEMINI_GROUP
    }
}

/// Parses a bucket's `reset_time` RFC3339 string, guarding against the
/// `1970-01-01T00:00:00Z` sentinel that `agy` emits for untouched (100%) buckets.
pub fn compute_resume_at(
    raw_reset_time: &str,
    window: &str,
    now: DateTime<Utc>,
    buffer_secs: i64,
) -> DateTime<Utc> {
    let buffer = ChronoDuration::seconds(buffer_secs.max(0));
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw_reset_time) {
        let utc = parsed.with_timezone(&Utc);
        if utc.timestamp() > 0 && utc > now {
            return utc + buffer;
        }
    }
    let fallback_hours = if window == "weekly" { 24 } else { 5 };
    now + ChronoDuration::hours(fallback_hours) + buffer
}

pub fn evaluate_group(
    data: &UsageData,
    group_name: &str,
    thresholds: QuotaThresholds,
    now: DateTime<Utc>,
) -> Result<GroupEvaluation> {
    thresholds.validate()?;

    let group = data
        .groups
        .iter()
        .find(|g| g.name.eq_ignore_ascii_case(group_name))
        .ok_or_else(|| anyhow!("quota group '{group_name}' not found in /usage output"))?;

    for bucket in &group.buckets {
        validate_fraction(&bucket.id, bucket.remaining_fraction)?;
    }

    let constraining = group
        .buckets
        .iter()
        .min_by(|a, b| a.remaining_fraction.total_cmp(&b.remaining_fraction))
        .ok_or_else(|| anyhow!("quota group '{group_name}' contained no buckets"))?;

    let zone = thresholds.classify(constraining.remaining_fraction);
    let resume_at = compute_resume_at(
        &constraining.reset_time,
        &constraining.window,
        now,
        thresholds.resume_buffer_secs,
    );

    Ok(GroupEvaluation {
        group: group.name.clone(),
        constraining_bucket: constraining.id.clone(),
        constraining_window: constraining.window.clone(),
        remaining_fraction: constraining.remaining_fraction,
        zone,
        resume_at,
    })
}

pub fn decide_quota(
    data: &UsageData,
    primary_model: &str,
    fallback_model: Option<&str>,
    thresholds: QuotaThresholds,
    now: DateTime<Utc>,
) -> Result<QuotaDecision> {
    thresholds.validate()?;

    let primary_group = model_to_group_name(primary_model);
    let primary_eval = evaluate_group(data, primary_group, thresholds, now)?;

    if primary_eval.zone != QuotaZone::Red {
        return Ok(QuotaDecision::Proceed {
            model: primary_model.to_string(),
            evaluation: primary_eval,
        });
    }

    if let Some(fb_model) = fallback_model {
        let fb_group = model_to_group_name(fb_model);
        if fb_group != primary_group
            && let Ok(fb_eval) = evaluate_group(data, fb_group, thresholds, now)
            && fb_eval.zone != QuotaZone::Red
        {
            return Ok(QuotaDecision::Failover {
                from_model: primary_model.to_string(),
                to_model: fb_model.to_string(),
                primary_evaluation: primary_eval,
                fallback_evaluation: fb_eval,
            });
        }
    }

    Ok(QuotaDecision::Exhausted {
        model: primary_model.to_string(),
        evaluation: primary_eval,
    })
}

/// Dyn-compatible provider trait for fetching quota usage data.
pub trait QuotaProvider: Send + Sync {
    fn fetch_usage(
        &self,
        timeout_secs: u64,
        double_check: bool,
    ) -> Pin<Box<dyn Future<Output = Result<UsageData>> + Send + '_>>;
}

/// Default `QuotaProvider` backed by the `agy` CLI binary.
#[derive(Debug, Clone)]
pub struct AgyQuotaProvider {
    pub agy_bin: String,
}

impl QuotaProvider for AgyQuotaProvider {
    fn fetch_usage(
        &self,
        timeout_secs: u64,
        double_check: bool,
    ) -> Pin<Box<dyn Future<Output = Result<UsageData>> + Send + '_>> {
        Box::pin(fetch_usage(&self.agy_bin, timeout_secs, double_check))
    }
}

/// Polls `fetch_usage(agy_bin, 10, false)` with bounded exponential backoff until
/// it succeeds or `max_wait` elapses (useful after wake-from-sleep before Wi-Fi reconnects).
pub async fn wait_for_network_ready(
    agy_bin: &str,
    max_wait: Duration,
    initial_backoff: Duration,
) -> Result<UsageData> {
    let start = tokio::time::Instant::now();
    let max_backoff = Duration::from_secs(30).max(initial_backoff);
    let mut attempt: u32 = 0;

    loop {
        attempt = attempt.saturating_add(1);
        match fetch_usage(agy_bin, 10, false).await {
            Ok(data) => return Ok(data),
            Err(err) => {
                let elapsed = start.elapsed();
                if elapsed >= max_wait {
                    return Err(err.context(format!(
                        "agy /usage not ready after {:?} ({attempt} attempt(s))",
                        max_wait
                    )));
                }
                let remaining = max_wait.saturating_sub(elapsed);
                let delay =
                    compute_retry_backoff(initial_backoff, attempt, max_backoff).min(remaining);
                eprintln!(
                    "[quotanap] waiting for network/agy readiness (attempt {attempt} failed: {err:#}); retrying in {}ms",
                    delay.as_millis()
                );
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

/// Invokes `agy -p "/usage" --output-format json` (0 tokens) and parses the quota groups.
/// When `double_check` is true, polls twice 1s apart and keeps the conservative minimum per bucket.
pub async fn fetch_usage(
    agy_bin: &str,
    timeout_secs: u64,
    double_check: bool,
) -> Result<UsageData> {
    let first = poll_once(agy_bin, timeout_secs).await?;
    if !double_check {
        return Ok(first);
    }

    tokio::time::sleep(Duration::from_secs(1)).await;
    let second = poll_once(agy_bin, timeout_secs).await?;
    Ok(merge_conservative(first, second))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageRetryPolicy {
    /// Total attempts including the initial try (clamped to >= 1).
    pub max_attempts: u32,
    /// Initial backoff delay after the 1st failed attempt (doubles each retry).
    pub base_backoff: Duration,
    /// Upper bound for backoff sleep between retries.
    pub max_backoff: Duration,
}

impl Default for UsageRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30),
        }
    }
}

/// Computes exponential backoff `base_delay * 2^(failed_attempt - 1)` capped at `max_delay`.
pub fn compute_retry_backoff(
    base_delay: Duration,
    failed_attempt: u32,
    max_delay: Duration,
) -> Duration {
    if failed_attempt == 0 || base_delay.is_zero() {
        return Duration::ZERO;
    }
    let shift = failed_attempt.saturating_sub(1).min(20);
    let mult = 1u128 << shift;
    let delay_ms = base_delay
        .as_millis()
        .saturating_mul(mult)
        .min(max_delay.as_millis());
    Duration::from_millis(delay_ms.min(u64::MAX as u128) as u64)
}

pub async fn retry_with_backoff<F, Fut>(policy: UsageRetryPolicy, mut op: F) -> Result<UsageData>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<UsageData>>,
{
    let total_attempts = policy.max_attempts.max(1);
    for attempt in 1..=total_attempts {
        match op(attempt).await {
            Ok(data) => return Ok(data),
            Err(err) if attempt < total_attempts => {
                let delay = compute_retry_backoff(policy.base_backoff, attempt, policy.max_backoff);
                eprintln!(
                    "[quotanap] /usage poll attempt {attempt}/{total_attempts} failed ({err:#}); retrying in {}ms",
                    delay.as_millis()
                );
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
            Err(err) => {
                return Err(err.context(format!(
                    "agy /usage poll failed after {total_attempts} attempt(s)"
                )));
            }
        }
    }
    unreachable!("total_attempts >= 1 guarantees return inside loop")
}

pub async fn fetch_usage_with_retry(
    agy_bin: &str,
    timeout_secs: u64,
    double_check: bool,
    policy: UsageRetryPolicy,
) -> Result<UsageData> {
    retry_with_backoff(policy, |_| fetch_usage(agy_bin, timeout_secs, double_check)).await
}

pub fn build_usage_poll_args(timeout_secs: u64) -> Vec<String> {
    let effective_timeout = timeout_secs.max(1);
    vec![
        "-p".to_string(),
        "/usage".to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--print-timeout".to_string(),
        format!("{effective_timeout}s"),
    ]
}

pub fn resolve_binary(bin: &str) -> PathBuf {
    let trimmed = bin.trim();
    if trimmed.is_empty() {
        return PathBuf::new();
    }
    which::which(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed))
}

#[cfg(test)]
pub(crate) fn resolve_binary_in(bin: &str, path_env: Option<&OsStr>, cwd: &Path) -> PathBuf {
    let trimmed = bin.trim();
    if trimmed.is_empty() {
        return PathBuf::new();
    }
    which::which_in(trimmed, path_env, cwd).unwrap_or_else(|_| PathBuf::from(trimmed))
}

async fn poll_once(agy_bin: &str, timeout_secs: u64) -> Result<UsageData> {
    let effective_timeout = timeout_secs.max(1);
    let resolved_bin = resolve_binary(agy_bin);
    let args = build_usage_poll_args(effective_timeout);
    let child = Command::new(&resolved_bin)
        .env("QUOTANAP_MANAGED", "1")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to execute '{agy_bin}' for /usage poll"))?;

    let output = tokio::time::timeout(
        Duration::from_secs(effective_timeout),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| anyhow!("agy /usage poll timed out after {effective_timeout}s"))?
    .with_context(|| format!("failed waiting for '{agy_bin}' /usage poll"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "agy /usage poll exited with {}: {}",
            output.status,
            stderr.trim()
        );
    }

    let stdout =
        String::from_utf8(output.stdout).context("agy /usage output was not valid UTF-8")?;
    parse_usage_json(&stdout)
}

pub fn parse_usage_json(raw: &str) -> Result<UsageData> {
    let parsed: UsageCliOutput =
        serde_json::from_str(raw.trim()).context("failed to parse agy /usage JSON payload")?;
    if !parsed.status.eq_ignore_ascii_case("SUCCESS") {
        bail!("agy /usage returned non-success status: {}", parsed.status);
    }
    let cmd = parsed
        .command
        .ok_or_else(|| anyhow!("agy /usage payload missing 'command' field"))?;
    if cmd.name != "usage" {
        bail!("unexpected command name '{}' in /usage payload", cmd.name);
    }
    for group in &cmd.data.groups {
        for bucket in &group.buckets {
            validate_fraction(&bucket.id, bucket.remaining_fraction)?;
        }
    }
    Ok(cmd.data)
}

fn parses_after_unix_epoch(raw: &str) -> bool {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc) > DateTime::<Utc>::UNIX_EPOCH)
        .unwrap_or(false)
}

pub fn merge_conservative(mut a: UsageData, b: UsageData) -> UsageData {
    for b_group in b.groups {
        if let Some(a_group) = a
            .groups
            .iter_mut()
            .find(|g| g.name.eq_ignore_ascii_case(&b_group.name))
        {
            for b_bucket in &b_group.buckets {
                if let Some(a_bucket) = a_group.buckets.iter_mut().find(|x| x.id == b_bucket.id) {
                    if b_bucket.remaining_fraction < a_bucket.remaining_fraction {
                        *a_bucket = b_bucket.clone();
                    } else if (b_bucket.remaining_fraction - a_bucket.remaining_fraction).abs()
                        == 0.0
                        && !parses_after_unix_epoch(&a_bucket.reset_time)
                        && parses_after_unix_epoch(&b_bucket.reset_time)
                    {
                        a_bucket.reset_time = b_bucket.reset_time.clone();
                    }
                } else {
                    a_group.buckets.push(b_bucket.clone());
                }
            }
        } else {
            a.groups.push(b_group.clone());
        }
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_USAGE_JSON: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "usage": {"total_tokens": 0},
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {"id": "gemini-weekly", "name": "Weekly", "window": "weekly", "remaining_fraction": 0.66, "reset_time": "2026-12-08T13:29:05Z"},
                            {"id": "gemini-5h", "name": "5h", "window": "5h", "remaining_fraction": 0.05, "reset_time": "2026-12-05T04:03:54Z"}
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            {"id": "3p-weekly", "name": "Weekly", "window": "weekly", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z"},
                            {"id": "3p-5h", "name": "5h", "window": "5h", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z"}
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parses_real_usage_and_selects_constraining_bucket() {
        let data = parse_usage_json(SAMPLE_USAGE_JSON).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-05T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let decision = decide_quota(
            &data,
            "gemini-4-neon-medium",
            None,
            QuotaThresholds::default(),
            now,
        )
        .unwrap();

        match decision {
            QuotaDecision::Exhausted { evaluation, .. } => {
                assert_eq!(evaluation.constraining_bucket, "gemini-5h");
                assert_eq!(evaluation.zone, QuotaZone::Red);
                assert_eq!(
                    evaluation.resume_at.to_rfc3339(),
                    "2026-12-05T04:05:54+00:00"
                );
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
    }

    #[test]
    fn cross_group_failover_triggers_when_fallback_is_healthy() {
        let data = parse_usage_json(SAMPLE_USAGE_JSON).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-05T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let decision = decide_quota(
            &data,
            "gemini-4-neon-medium",
            Some("claude-sonnet-5-5-medium"),
            QuotaThresholds::default(),
            now,
        )
        .unwrap();

        match decision {
            QuotaDecision::Failover {
                to_model,
                fallback_evaluation,
                ..
            } => {
                assert_eq!(to_model, "claude-sonnet-5-5-medium");
                assert_eq!(fallback_evaluation.group, THIRD_PARTY_GROUP);
                assert_eq!(fallback_evaluation.zone, QuotaZone::Green);
            }
            other => panic!("expected Failover, got {other:?}"),
        }
    }

    #[test]
    fn epoch_sentinel_reset_time_falls_back_cleanly() {
        let now = DateTime::parse_from_rfc3339("2026-12-05T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let resume = compute_resume_at("1970-01-01T00:00:00Z", "5h", now, 120);
        assert_eq!(resume.to_rfc3339(), "2026-12-05T07:02:00+00:00");
    }

    #[test]
    fn build_usage_poll_args_never_passes_agent_or_system_prompt_append() {
        let args = build_usage_poll_args(20);
        assert_eq!(
            args,
            vec![
                "-p",
                "/usage",
                "--output-format",
                "json",
                "--print-timeout",
                "20s"
            ]
        );
        assert!(
            !args
                .iter()
                .any(|a| a == "--agent" || a.starts_with("--agent="))
        );
        assert!(!args.iter().any(|a| a.contains("systemPrompt")));
    }

    #[test]
    fn compute_retry_backoff_doubles_caps_and_handles_zero() {
        let base = Duration::from_secs(2);
        let cap = Duration::from_secs(30);
        assert_eq!(compute_retry_backoff(base, 0, cap), Duration::ZERO);
        assert_eq!(compute_retry_backoff(base, 1, cap), Duration::from_secs(2));
        assert_eq!(compute_retry_backoff(base, 2, cap), Duration::from_secs(4));
        assert_eq!(compute_retry_backoff(base, 3, cap), Duration::from_secs(8));
        assert_eq!(compute_retry_backoff(base, 4, cap), Duration::from_secs(16));
        assert_eq!(compute_retry_backoff(base, 5, cap), Duration::from_secs(30));
        assert_eq!(
            compute_retry_backoff(base, 25, cap),
            Duration::from_secs(30)
        );
        assert_eq!(
            compute_retry_backoff(Duration::ZERO, 2, cap),
            Duration::ZERO
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_recovers_after_transient_failures() {
        let mut attempts = Vec::new();
        let start = tokio::time::Instant::now();
        let policy = UsageRetryPolicy::default();
        let sample: UsageData = parse_usage_json(SAMPLE_USAGE_JSON).unwrap();

        let result = retry_with_backoff(policy, |attempt| {
            attempts.push((attempt, start.elapsed()));
            let ok_data = sample.clone();
            async move {
                if attempt < 3 {
                    anyhow::bail!("transient timeout on attempt {attempt}");
                }
                Ok(ok_data)
            }
        })
        .await
        .unwrap();

        assert_eq!(result.groups.len(), 2);
        assert_eq!(
            attempts,
            vec![
                (1, Duration::from_secs(0)),
                (2, Duration::from_secs(2)),
                (3, Duration::from_secs(6)),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_fails_after_exhausting_attempts() {
        let mut attempts = Vec::new();
        let start = tokio::time::Instant::now();
        let policy = UsageRetryPolicy {
            max_attempts: 3,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30),
        };

        let err = retry_with_backoff(policy, |attempt| {
            attempts.push((attempt, start.elapsed()));
            async move { anyhow::bail!("poll timeout") }
        })
        .await
        .unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.contains("agy /usage poll failed after 3 attempt(s)"),
            "{msg}"
        );
        assert!(msg.contains("poll timeout"), "{msg}");
        assert_eq!(
            attempts,
            vec![
                (1, Duration::from_secs(0)),
                (2, Duration::from_secs(2)),
                (3, Duration::from_secs(6)),
            ]
        );
    }

    #[test]
    fn resolve_binary_resolves_path_executable_and_falls_back_on_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        #[cfg(unix)]
        let expected = {
            use std::os::unix::fs::PermissionsExt;
            let p = bin_dir.join("mock-agy");
            std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };

        #[cfg(windows)]
        let expected = {
            let p = bin_dir.join("mock-agy.cmd");
            std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
            p
        };

        let path_val = std::env::join_paths([&bin_dir]).unwrap();
        let resolved = resolve_binary_in("mock-agy", Some(path_val.as_os_str()), tmp.path());
        assert_eq!(resolved, expected);

        let fallback = resolve_binary_in(
            "/nonexistent/quotanap-missing-agy",
            Some(path_val.as_os_str()),
            tmp.path(),
        );
        assert_eq!(fallback, PathBuf::from("/nonexistent/quotanap-missing-agy"));
        assert_eq!(resolve_binary("   "), PathBuf::new());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_quota_provider_fetches_via_trait_object() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let script = tmp.path().join("mock-agy-ok.sh");
        let tmp_script = tmp.path().join(".mock-agy-ok.tmp");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp_script).unwrap();
            f.write_all(format!("#!/bin/sh\ncat <<'EOF'\n{SAMPLE_USAGE_JSON}\nEOF\n").as_bytes())
                .unwrap();
            f.sync_all().unwrap();
        }
        let mut perms = std::fs::metadata(&tmp_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&tmp_script, perms).unwrap();
        std::fs::rename(&tmp_script, &script).unwrap();

        let provider: Box<dyn QuotaProvider> = Box::new(AgyQuotaProvider {
            agy_bin: script.to_string_lossy().into_owned(),
        });
        let data = provider.fetch_usage(5, false).await.unwrap();
        assert_eq!(data.groups.len(), 2);
        assert_eq!(data.groups[0].name, GEMINI_GROUP);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wait_for_network_ready_recovers_after_initial_failure() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("attempt1.done");
        let script = tmp.path().join("mock-agy-flaky.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ ! -f \"{}\" ]; then\n  touch \"{}\"\n  echo \"network unreachable\" >&2\n  exit 1\nfi\ncat <<'EOF'\n{SAMPLE_USAGE_JSON}\nEOF\n",
                marker.display(),
                marker.display(),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let data = wait_for_network_ready(
            &script.to_string_lossy(),
            Duration::from_secs(5),
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        assert!(marker.exists());
        assert_eq!(data.groups.len(), 2);
    }
}
