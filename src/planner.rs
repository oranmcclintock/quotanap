use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PLANNED_SPRINTS_PER_WEEK: u32 = 4;
pub const MIN_RECORDED_WEEKLY_PCT: f64 = 0.5;

const HOURS_PER_WEEK: f64 = 168.0;
const PACE_ON_TRACK_BAND_PCT: f64 = 5.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SprintRecord {
    pub timestamp: DateTime<Utc>,
    pub repo_name: String,
    pub model_group: String,
    pub model: String,
    pub duration_secs: u64,
    pub five_hour_used_pct: f64,
    pub weekly_used_pct: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PaceStatus {
    Ahead,
    OnTrack,
    OverBudget,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WeeklyPacePlan {
    pub group: String,
    pub weekly_remaining_pct: f64,
    pub five_hour_remaining_pct: Option<f64>,
    pub hours_until_weekly_reset: f64,
    pub expected_remaining_pct: f64,
    pub pace_delta_pct: f64,
    pub pace_status: PaceStatus,
    pub planned_sprints_per_week: u32,
    pub history_sample_count: usize,
    pub avg_weekly_pct_per_sprint: f64,
    pub estimated_sprints_remaining: f64,
    pub daily_budget_pct: f64,
    pub recommended_session_weekly_pct: f64,
}

pub fn default_history_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("quotanap").join("history.jsonl");
    }

    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("quotanap")
            .join("history.jsonl");
    }

    #[cfg(windows)]
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.trim().is_empty()
    {
        return PathBuf::from(local_app_data)
            .join("quotanap")
            .join("history.jsonl");
    }

    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("quotanap")
            .join("history.jsonl");
    }

    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return PathBuf::from(profile)
            .join(".local")
            .join("share")
            .join("quotanap")
            .join("history.jsonl");
    }

    PathBuf::from("quotanap").join("history.jsonl")
}

pub fn append_sprint_record(path: &Path, record: &SprintRecord) -> Result<bool> {
    if !record.weekly_used_pct.is_finite() || record.weekly_used_pct < MIN_RECORDED_WEEKLY_PCT {
        return Ok(false);
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create sprint history directory {}",
                parent.display()
            )
        })?;
    }

    let line = serde_json::to_string(record).context("failed to serialize SprintRecord")?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open sprint history {}", path.display()))?;
    writeln!(file, "{line}")
        .with_context(|| format!("failed to append sprint record to {}", path.display()))?;
    Ok(true)
}

pub fn load_sprint_history(path: &Path) -> Vec<SprintRecord> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };

    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<SprintRecord>(trimmed).ok()
        })
        .collect()
}

pub fn compute_weekly_plan(
    group: &str,
    weekly_remaining_pct: f64,
    weekly_reset_time: &str,
    five_hour_remaining_pct: Option<f64>,
    now: DateTime<Utc>,
    planned_sprints_per_week: u32,
    history: &[SprintRecord],
) -> WeeklyPacePlan {
    let sprints = planned_sprints_per_week.max(1);
    let remaining = if weekly_remaining_pct.is_finite() {
        weekly_remaining_pct.clamp(0.0, 100.0)
    } else {
        0.0
    };

    let hours_until_weekly_reset = DateTime::parse_from_rfc3339(weekly_reset_time)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .filter(|utc| utc.timestamp() > 0 && *utc > now)
        .map(|utc| {
            let secs = (utc - now).num_seconds().max(0) as f64;
            (secs / 3600.0).clamp(0.0, HOURS_PER_WEEK)
        })
        .unwrap_or(HOURS_PER_WEEK);

    let expected_remaining_pct = (hours_until_weekly_reset / HOURS_PER_WEEK) * 100.0;
    let pace_delta_pct = remaining - expected_remaining_pct;
    let pace_status = if pace_delta_pct > PACE_ON_TRACK_BAND_PCT {
        PaceStatus::Ahead
    } else if pace_delta_pct < -PACE_ON_TRACK_BAND_PCT {
        PaceStatus::OverBudget
    } else {
        PaceStatus::OnTrack
    };

    let matching_costs: Vec<f64> = history
        .iter()
        .filter(|r| {
            r.model_group.eq_ignore_ascii_case(group)
                && r.weekly_used_pct.is_finite()
                && r.weekly_used_pct >= MIN_RECORDED_WEEKLY_PCT
        })
        .map(|r| r.weekly_used_pct)
        .collect();

    let history_sample_count = matching_costs.len();
    let avg_weekly_pct_per_sprint = if history_sample_count > 0 {
        matching_costs.iter().sum::<f64>() / history_sample_count as f64
    } else {
        100.0 / f64::from(sprints)
    };

    let estimated_sprints_remaining = if avg_weekly_pct_per_sprint > 0.0 {
        remaining / avg_weekly_pct_per_sprint
    } else {
        0.0
    };

    let days_remaining = (hours_until_weekly_reset / 24.0).max(1.0);
    let daily_budget_pct = remaining / days_remaining;

    let remaining_planned_sprints =
        (f64::from(sprints) * (hours_until_weekly_reset / HOURS_PER_WEEK)).max(1.0);
    let recommended_session_weekly_pct = (remaining / remaining_planned_sprints).min(remaining);

    WeeklyPacePlan {
        group: group.to_string(),
        weekly_remaining_pct: remaining,
        five_hour_remaining_pct,
        hours_until_weekly_reset,
        expected_remaining_pct,
        pace_delta_pct,
        pace_status,
        planned_sprints_per_week: sprints,
        history_sample_count,
        avg_weekly_pct_per_sprint,
        estimated_sprints_remaining,
        daily_budget_pct,
        recommended_session_weekly_pct,
    }
}

pub fn format_pace_badge(plan: &WeeklyPacePlan) -> String {
    let rounded_delta = plan.pace_delta_pct.round() as i64;
    format!(
        "pace:{rounded_delta:+}% ~{:.1}spr",
        plan.estimated_sprints_remaining
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use tempfile::TempDir;

    fn sample_record(group: &str, weekly_used_pct: f64) -> SprintRecord {
        SprintRecord {
            timestamp: DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            repo_name: "quotanap".to_string(),
            model_group: group.to_string(),
            model: "gemini-4-neon-low".to_string(),
            duration_secs: 1800,
            five_hour_used_pct: 40.0,
            weekly_used_pct,
        }
    }

    #[test]
    fn compute_weekly_plan_classifies_ahead_on_track_and_over_budget() {
        let now = DateTime::parse_from_rfc3339("2026-12-21T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // Halfway through the week -> 84h remaining -> expected_remaining_pct = 50.0%
        let reset = (now + ChronoDuration::hours(84)).to_rfc3339();

        let ahead = compute_weekly_plan("Gemini Models", 62.0, &reset, Some(80.0), now, 4, &[]);
        assert_eq!(ahead.pace_status, PaceStatus::Ahead);
        assert!((ahead.expected_remaining_pct - 50.0).abs() < 1e-6);
        assert!((ahead.pace_delta_pct - 12.0).abs() < 1e-6);

        let on_track = compute_weekly_plan("Gemini Models", 52.0, &reset, Some(80.0), now, 4, &[]);
        assert_eq!(on_track.pace_status, PaceStatus::OnTrack);
        assert!((on_track.pace_delta_pct - 2.0).abs() < 1e-6);

        let over_budget =
            compute_weekly_plan("Gemini Models", 40.0, &reset, Some(15.0), now, 4, &[]);
        assert_eq!(over_budget.pace_status, PaceStatus::OverBudget);
        assert!((over_budget.pace_delta_pct - (-10.0)).abs() < 1e-6);
    }

    #[test]
    fn compute_weekly_plan_handles_epoch_sentinel_reset_time() {
        let now = DateTime::parse_from_rfc3339("2026-12-21T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let plan = compute_weekly_plan(
            "Claude and GPT models",
            100.0,
            "1970-01-01T00:00:00Z",
            Some(100.0),
            now,
            4,
            &[],
        );

        assert!((plan.hours_until_weekly_reset - 168.0).abs() < 1e-6);
        assert!((plan.expected_remaining_pct - 100.0).abs() < 1e-6);
        assert!((plan.pace_delta_pct - 0.0).abs() < 1e-6);
        assert_eq!(plan.pace_status, PaceStatus::OnTrack);
        assert!((plan.avg_weekly_pct_per_sprint - 25.0).abs() < 1e-6);
        assert!((plan.estimated_sprints_remaining - 4.0).abs() < 1e-6);
        assert!((plan.daily_budget_pct - (100.0 / 7.0)).abs() < 1e-6);
        assert!((plan.recommended_session_weekly_pct - 25.0).abs() < 1e-6);
    }

    #[test]
    fn compute_weekly_plan_learns_per_group_sprint_cost_vs_fallback() {
        let now = DateTime::parse_from_rfc3339("2026-12-21T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset = (now + ChronoDuration::hours(84)).to_rfc3339();
        let history = vec![
            sample_record("Gemini Models", 10.0),
            sample_record("gemini models", 20.0),
            sample_record("Claude and GPT models", 40.0),
            sample_record("Gemini Models", 0.2), // below MIN_RECORDED_WEEKLY_PCT noise threshold
        ];

        let gemini = compute_weekly_plan("Gemini Models", 45.0, &reset, None, now, 5, &history);
        assert_eq!(gemini.history_sample_count, 2);
        assert!((gemini.avg_weekly_pct_per_sprint - 15.0).abs() < 1e-6);
        assert!((gemini.estimated_sprints_remaining - 3.0).abs() < 1e-6);

        // Unseen group falls back to 100.0 / planned_sprints_per_week
        let other = compute_weekly_plan("Other Group", 60.0, &reset, None, now, 5, &history);
        assert_eq!(other.history_sample_count, 0);
        assert!((other.avg_weekly_pct_per_sprint - 20.0).abs() < 1e-6);
        assert!((other.estimated_sprints_remaining - 3.0).abs() < 1e-6);
    }

    #[test]
    fn history_jsonl_roundtrip_skips_malformed_lines_and_filters_noise() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("nested").join("history.jsonl");

        // Missing file loads cleanly as empty
        assert!(load_sprint_history(&path).is_empty());

        // Below MIN_RECORDED_WEEKLY_PCT is ignored and does not create file
        let noise = sample_record("Gemini Models", 0.49);
        assert!(!append_sprint_record(&path, &noise).unwrap());
        assert!(!path.exists());

        // Valid records are persisted
        let r1 = sample_record("Gemini Models", 12.5);
        let r2 = sample_record("Claude and GPT models", 8.0);
        assert!(append_sprint_record(&path, &r1).unwrap());
        assert!(append_sprint_record(&path, &r2).unwrap());

        // Inject a malformed line and a blank line
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{{not valid json").unwrap();
        writeln!(f, "   ").unwrap();

        let loaded = load_sprint_history(&path);
        assert_eq!(loaded, vec![r1, r2]);
    }

    #[test]
    fn format_pace_badge_formats_positive_and_negative_deltas() {
        let now = DateTime::parse_from_rfc3339("2026-12-21T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset = (now + ChronoDuration::hours(84)).to_rfc3339();

        let ahead = compute_weekly_plan("Gemini Models", 56.0, &reset, None, now, 5, &[]);
        assert_eq!(format_pace_badge(&ahead), "pace:+6% ~2.8spr");

        let behind = compute_weekly_plan("Gemini Models", 42.0, &reset, None, now, 4, &[]);
        assert_eq!(format_pace_badge(&behind), "pace:-8% ~1.7spr");
    }
}
