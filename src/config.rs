use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::quota::QuotaThresholds;

pub const DEFAULT_MAX_SESSION_WEEKLY_PCT: f64 = 15.0;
pub const DEFAULT_MAX_BURN_RATE_PCT_PER_HR: f64 = 75.0;
pub const DEFAULT_MIN_BURN_WINDOW_SECS: u64 = 120;
pub const MAX_MIN_BURN_WINDOW_SECS: u64 = (i64::MAX / 1_000) as u64;
pub const DEFAULT_CARBON_BURN_RATE_PCT_PER_HR: f64 = 45.0;
pub const DEFAULT_MAX_TURN_PCT: f64 = 8.0;
pub const DEFAULT_SPIKE_RUNWAY_MULTIPLIER: f64 = 2.5;
pub const DEFAULT_DANGEROUSLY_SKIP_PERMISSIONS: bool = true;
pub const DEFAULT_RUNNER_MODE: &str = "accept-edits";
pub const DEFAULT_PLANNED_SPRINTS_PER_WEEK: u32 = crate::planner::DEFAULT_PLANNED_SPRINTS_PER_WEEK;
pub const MAX_PLANNED_SPRINTS_PER_WEEK: u32 = 28;
pub const DEFAULT_AUTO_PACE_WEEKLY: bool = false;
pub const DEFAULT_KEEP_CACHE_WARM: bool = false;
pub const DEFAULT_COMPACT_WARN_BYTES: u64 = 512_000;
pub const DEFAULT_AUTO_DAEMON: bool = false;

pub fn default_secret_denylist() -> Vec<String> {
    crate::git::DEFAULT_SECRET_DENYLIST
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_planned_sprints_per_week() -> u32 {
    DEFAULT_PLANNED_SPRINTS_PER_WEEK
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerPolicyConfig {
    pub dangerously_skip_permissions: bool,
    pub mode: String,
}

impl Default for RunnerPolicyConfig {
    fn default() -> Self {
        Self {
            dangerously_skip_permissions: DEFAULT_DANGEROUSLY_SKIP_PERMISSIONS,
            mode: DEFAULT_RUNNER_MODE.to_string(),
        }
    }
}

impl RunnerPolicyConfig {
    pub fn validate(&self) -> Result<()> {
        if self.mode.trim().is_empty() {
            bail!("runner mode must not be empty");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BurnPolicyConfig {
    pub max_session_weekly_pct: f64,
    pub max_burn_rate_pct_per_hr: f64,
    pub min_burn_window_secs: u64,
    pub model_burn_rate_overrides: BTreeMap<String, f64>,
    pub max_turn_pct: f64,
    pub spike_runway_multiplier: f64,
    #[serde(default = "default_planned_sprints_per_week")]
    pub planned_sprints_per_week: u32,
    #[serde(default)]
    pub auto_pace_weekly: bool,
}

impl Default for BurnPolicyConfig {
    fn default() -> Self {
        let mut model_burn_rate_overrides = BTreeMap::new();
        model_burn_rate_overrides.insert("carbon".to_string(), DEFAULT_CARBON_BURN_RATE_PCT_PER_HR);
        Self {
            max_session_weekly_pct: DEFAULT_MAX_SESSION_WEEKLY_PCT,
            max_burn_rate_pct_per_hr: DEFAULT_MAX_BURN_RATE_PCT_PER_HR,
            min_burn_window_secs: DEFAULT_MIN_BURN_WINDOW_SECS,
            model_burn_rate_overrides,
            max_turn_pct: DEFAULT_MAX_TURN_PCT,
            spike_runway_multiplier: DEFAULT_SPIKE_RUNWAY_MULTIPLIER,
            planned_sprints_per_week: DEFAULT_PLANNED_SPRINTS_PER_WEEK,
            auto_pace_weekly: DEFAULT_AUTO_PACE_WEEKLY,
        }
    }
}

impl BurnPolicyConfig {
    /// Resolves the effective burn-rate cap (`%/hr`) for `active_model`.
    /// When `cli_max_burn_rate` is `Some(v)`, the explicit CLI override wins over
    /// both config file ceilings and per-model overrides. Otherwise, per-model
    /// overrides are matched case-insensitively (exact match, then longest
    /// substring match) before falling back to `max_burn_rate_pct_per_hr`.
    pub fn effective_burn_rate_cap(
        &self,
        active_model: &str,
        cli_max_burn_rate: Option<f64>,
    ) -> f64 {
        if let Some(cli_cap) = cli_max_burn_rate {
            return cli_cap;
        }
        let model_lower = active_model.trim().to_ascii_lowercase();
        if !model_lower.is_empty() {
            if let Some((_, &cap)) = self
                .model_burn_rate_overrides
                .iter()
                .find(|(k, _)| k.trim().eq_ignore_ascii_case(&model_lower))
            {
                return cap;
            }
            if let Some((_, &cap)) = self
                .model_burn_rate_overrides
                .iter()
                .filter(|(k, _)| {
                    let key_lower = k.trim().to_ascii_lowercase();
                    !key_lower.is_empty() && model_lower.contains(&key_lower)
                })
                .max_by_key(|(k, _)| k.trim().len())
            {
                return cap;
            }
        }
        self.max_burn_rate_pct_per_hr
    }

    pub fn validate(&self) -> Result<()> {
        if !self.max_session_weekly_pct.is_finite()
            || self.max_session_weekly_pct <= 0.0
            || self.max_session_weekly_pct > 100.0
        {
            bail!(
                "max_session_weekly_pct must be finite and within (0.0, 100.0] (got {})",
                self.max_session_weekly_pct
            );
        }
        if !self.max_burn_rate_pct_per_hr.is_finite() || self.max_burn_rate_pct_per_hr <= 0.0 {
            bail!(
                "max_burn_rate_pct_per_hr must be finite and > 0.0 (got {})",
                self.max_burn_rate_pct_per_hr
            );
        }
        if self.min_burn_window_secs == 0 || self.min_burn_window_secs > MAX_MIN_BURN_WINDOW_SECS {
            bail!(
                "min_burn_window_secs must be between 1 and {} (got {})",
                MAX_MIN_BURN_WINDOW_SECS,
                self.min_burn_window_secs
            );
        }
        if !self.max_turn_pct.is_finite() || self.max_turn_pct <= 0.0 || self.max_turn_pct > 100.0 {
            bail!(
                "max_turn_pct must be finite and within (0.0, 100.0] (got {})",
                self.max_turn_pct
            );
        }
        if !self.spike_runway_multiplier.is_finite() || self.spike_runway_multiplier <= 0.0 {
            bail!(
                "spike_runway_multiplier must be finite and > 0.0 (got {})",
                self.spike_runway_multiplier
            );
        }
        if self.planned_sprints_per_week == 0
            || self.planned_sprints_per_week > MAX_PLANNED_SPRINTS_PER_WEEK
        {
            bail!(
                "planned_sprints_per_week must be between 1 and {} (got {})",
                MAX_PLANNED_SPRINTS_PER_WEEK,
                self.planned_sprints_per_week
            );
        }
        for (model_key, &cap) in &self.model_burn_rate_overrides {
            if model_key.trim().is_empty() {
                bail!("model_burn_rate_overrides cannot contain an empty model key");
            }
            if !cap.is_finite() || cap <= 0.0 {
                bail!(
                    "model_burn_rate_overrides['{}'] must be finite and > 0.0 (got {})",
                    model_key,
                    cap
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotanapConfig {
    pub burn: BurnPolicyConfig,
    pub thresholds: QuotaThresholds,
    pub runner: RunnerPolicyConfig,
    pub on_checkpoint_cmd: Option<String>,
    pub keep_cache_warm: bool,
    pub compact_warn_bytes: u64,
    pub secret_denylist: Vec<String>,
    pub auto_daemon: bool,
}

impl Default for QuotanapConfig {
    fn default() -> Self {
        Self {
            burn: BurnPolicyConfig::default(),
            thresholds: QuotaThresholds::default(),
            runner: RunnerPolicyConfig::default(),
            on_checkpoint_cmd: None,
            keep_cache_warm: DEFAULT_KEEP_CACHE_WARM,
            compact_warn_bytes: DEFAULT_COMPACT_WARN_BYTES,
            secret_denylist: default_secret_denylist(),
            auto_daemon: DEFAULT_AUTO_DAEMON,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CliOverrides {
    pub max_session_weekly_pct: Option<f64>,
    pub max_burn_rate: Option<f64>,
    pub min_burn_window_secs: Option<u64>,
    pub max_turn_pct: Option<f64>,
    pub spike_runway_multiplier: Option<f64>,
    pub yellow: Option<f64>,
    pub red: Option<f64>,
    pub resume_buffer_secs: Option<i64>,
    pub dangerously_skip_permissions: Option<bool>,
    pub mode: Option<String>,
    pub sprints_per_week: Option<u32>,
    pub pace: Option<bool>,
    pub keep_cache_warm: Option<bool>,
    pub compact_warn_bytes: Option<u64>,
    pub secret_denylist: Option<Vec<String>>,
    pub auto_daemon: Option<bool>,
}

impl QuotanapConfig {
    pub fn apply_cli_overrides(&mut self, cli: &CliOverrides) {
        if let Some(v) = cli.max_session_weekly_pct {
            self.burn.max_session_weekly_pct = v;
        }
        if let Some(v) = cli.max_burn_rate {
            self.burn.max_burn_rate_pct_per_hr = v;
        }
        if let Some(v) = cli.min_burn_window_secs {
            self.burn.min_burn_window_secs = v;
        }
        if let Some(v) = cli.max_turn_pct {
            self.burn.max_turn_pct = v;
        }
        if let Some(v) = cli.spike_runway_multiplier {
            self.burn.spike_runway_multiplier = v;
        }
        if let Some(v) = cli.yellow {
            self.thresholds.yellow = v;
        }
        if let Some(v) = cli.red {
            self.thresholds.red = v;
        }
        if let Some(v) = cli.resume_buffer_secs {
            self.thresholds.resume_buffer_secs = v;
        }
        if let Some(v) = cli.dangerously_skip_permissions {
            self.runner.dangerously_skip_permissions = v;
        }
        if let Some(ref m) = cli.mode {
            self.runner.mode = m.clone();
        }
        if let Some(v) = cli.sprints_per_week {
            self.burn.planned_sprints_per_week = v;
        }
        if let Some(v) = cli.pace {
            self.burn.auto_pace_weekly = v;
        }
        if let Some(v) = cli.keep_cache_warm {
            self.keep_cache_warm = v;
        }
        if let Some(v) = cli.compact_warn_bytes {
            self.compact_warn_bytes = v;
        }
        if let Some(ref list) = cli.secret_denylist {
            self.secret_denylist = list.clone();
        }
        if let Some(v) = cli.auto_daemon {
            self.auto_daemon = v;
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.thresholds.validate()?;
        self.burn.validate()?;
        self.runner.validate()?;
        Ok(())
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawBurnSection {
    max_session_weekly_pct: Option<f64>,
    max_burn_rate_pct_per_hr: Option<f64>,
    min_burn_window_secs: Option<u64>,
    model_burn_rate_overrides: Option<BTreeMap<String, f64>>,
    max_turn_pct: Option<f64>,
    spike_runway_multiplier: Option<f64>,
    #[serde(default)]
    planned_sprints_per_week: Option<u32>,
    #[serde(default)]
    auto_pace_weekly: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawThresholdsSection {
    yellow: Option<f64>,
    red: Option<f64>,
    resume_buffer_secs: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRunnerSection {
    dangerously_skip_permissions: Option<bool>,
    mode: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawConfigFile {
    max_session_weekly_pct: Option<f64>,
    max_burn_rate_pct_per_hr: Option<f64>,
    min_burn_window_secs: Option<u64>,
    model_burn_rate_overrides: Option<BTreeMap<String, f64>>,
    max_turn_pct: Option<f64>,
    spike_runway_multiplier: Option<f64>,
    #[serde(default)]
    planned_sprints_per_week: Option<u32>,
    #[serde(default)]
    auto_pace_weekly: Option<bool>,
    yellow: Option<f64>,
    red: Option<f64>,
    resume_buffer_secs: Option<i64>,
    dangerously_skip_permissions: Option<bool>,
    #[serde(default)]
    on_checkpoint_cmd: Option<String>,
    #[serde(default)]
    keep_cache_warm: Option<bool>,
    #[serde(default)]
    compact_warn_bytes: Option<u64>,
    #[serde(default)]
    secret_denylist: Option<Vec<String>>,
    #[serde(default)]
    auto_daemon: Option<bool>,
    burn: Option<RawBurnSection>,
    thresholds: Option<RawThresholdsSection>,
    runner: Option<RawRunnerSection>,
}

fn merge_overrides(
    target: &mut BTreeMap<String, f64>,
    incoming: BTreeMap<String, f64>,
) -> Result<()> {
    for (raw_key, val) in incoming {
        let normalized = raw_key.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            bail!("model_burn_rate_overrides cannot contain an empty model key");
        }
        target.insert(normalized, val);
    }
    Ok(())
}

impl QuotanapConfig {
    fn apply_raw_layer(&mut self, raw: RawConfigFile) -> Result<()> {
        if let Some(burn) = raw.burn {
            if let Some(v) = burn.max_session_weekly_pct {
                self.burn.max_session_weekly_pct = v;
            }
            if let Some(v) = burn.max_burn_rate_pct_per_hr {
                self.burn.max_burn_rate_pct_per_hr = v;
            }
            if let Some(v) = burn.min_burn_window_secs {
                self.burn.min_burn_window_secs = v;
            }
            if let Some(overrides) = burn.model_burn_rate_overrides {
                merge_overrides(&mut self.burn.model_burn_rate_overrides, overrides)?;
            }
            if let Some(v) = burn.max_turn_pct {
                self.burn.max_turn_pct = v;
            }
            if let Some(v) = burn.spike_runway_multiplier {
                self.burn.spike_runway_multiplier = v;
            }
            if let Some(v) = burn.planned_sprints_per_week {
                self.burn.planned_sprints_per_week = v;
            }
            if let Some(v) = burn.auto_pace_weekly {
                self.burn.auto_pace_weekly = v;
            }
        }

        if let Some(v) = raw.max_session_weekly_pct {
            self.burn.max_session_weekly_pct = v;
        }
        if let Some(v) = raw.max_burn_rate_pct_per_hr {
            self.burn.max_burn_rate_pct_per_hr = v;
        }
        if let Some(v) = raw.min_burn_window_secs {
            self.burn.min_burn_window_secs = v;
        }
        if let Some(overrides) = raw.model_burn_rate_overrides {
            merge_overrides(&mut self.burn.model_burn_rate_overrides, overrides)?;
        }
        if let Some(v) = raw.max_turn_pct {
            self.burn.max_turn_pct = v;
        }
        if let Some(v) = raw.spike_runway_multiplier {
            self.burn.spike_runway_multiplier = v;
        }
        if let Some(v) = raw.planned_sprints_per_week {
            self.burn.planned_sprints_per_week = v;
        }
        if let Some(v) = raw.auto_pace_weekly {
            self.burn.auto_pace_weekly = v;
        }

        if let Some(thresh) = raw.thresholds {
            if let Some(v) = thresh.yellow {
                self.thresholds.yellow = v;
            }
            if let Some(v) = thresh.red {
                self.thresholds.red = v;
            }
            if let Some(v) = thresh.resume_buffer_secs {
                self.thresholds.resume_buffer_secs = v;
            }
        }

        if let Some(v) = raw.yellow {
            self.thresholds.yellow = v;
        }
        if let Some(v) = raw.red {
            self.thresholds.red = v;
        }
        if let Some(v) = raw.resume_buffer_secs {
            self.thresholds.resume_buffer_secs = v;
        }

        if let Some(runner) = raw.runner {
            if let Some(v) = runner.dangerously_skip_permissions {
                self.runner.dangerously_skip_permissions = v;
            }
            if let Some(m) = runner.mode {
                self.runner.mode = m;
            }
        }
        if let Some(v) = raw.dangerously_skip_permissions {
            self.runner.dangerously_skip_permissions = v;
        }
        if let Some(cmd) = raw.on_checkpoint_cmd {
            let trimmed = cmd.trim();
            self.on_checkpoint_cmd = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(v) = raw.keep_cache_warm {
            self.keep_cache_warm = v;
        }
        if let Some(v) = raw.compact_warn_bytes {
            self.compact_warn_bytes = v;
        }
        if let Some(list) = raw.secret_denylist {
            self.secret_denylist = list;
        }
        if let Some(v) = raw.auto_daemon {
            self.auto_daemon = v;
        }

        Ok(())
    }
}

pub fn global_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("quotanap").join("config.toml"));
    }

    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.trim().is_empty()
    {
        let candidate = PathBuf::from(appdata).join("quotanap").join("config.toml");
        if candidate.exists() {
            return Some(candidate);
        }
    }

    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("quotanap")
                .join("config.toml"),
        );
    }

    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return Some(
            PathBuf::from(profile)
                .join(".config")
                .join("quotanap")
                .join("config.toml"),
        );
    }

    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.trim().is_empty()
    {
        return Some(PathBuf::from(appdata).join("quotanap").join("config.toml"));
    }

    None
}

pub fn repo_config_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".quotanap").join("config.toml")
}

fn load_optional_layer(path: &Path) -> Result<Option<RawConfigFile>> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read config {}", path.display()));
        }
    };
    let parsed: RawConfigFile = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
    Ok(Some(parsed))
}

pub fn load_config(repo_root: &Path) -> Result<QuotanapConfig> {
    let global = global_config_path();
    load_config_with_global_override(repo_root, global.as_deref())
}

pub fn load_config_with_global_override(
    repo_root: &Path,
    global_path: Option<&Path>,
) -> Result<QuotanapConfig> {
    let mut cfg = QuotanapConfig::default();

    if let Some(gpath) = global_path
        && let Some(layer) = load_optional_layer(gpath)?
    {
        cfg.apply_raw_layer(layer)?;
    }

    let rpath = repo_config_path(repo_root);
    if let Some(layer) = load_optional_layer(&rpath)? {
        cfg.apply_raw_layer(layer)?;
    }

    cfg.validate()?;
    Ok(cfg)
}

pub fn default_config_toml() -> &'static str {
    "# quotanap configuration\n\
     # Precedence: defaults < ~/.config/quotanap/config.toml < .quotanap/config.toml < CLI flags\n\n\
     max_session_weekly_pct = 15.0\n\
     max_burn_rate_pct_per_hr = 75.0\n\
     min_burn_window_secs = 120\n\
     max_turn_pct = 8.0\n\
     spike_runway_multiplier = 2.5\n\
     dangerously_skip_permissions = true\n\
     keep_cache_warm = false\n\
     compact_warn_bytes = 512000\n\
     auto_daemon = false\n\n\
     [model_burn_rate_overrides]\n\
     carbon = 45.0\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn default_config_toml_roundtrips_to_default_burn_policy() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".quotanap")).unwrap();
        fs::write(repo_config_path(&repo), default_config_toml()).unwrap();

        let loaded = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(loaded.burn, BurnPolicyConfig::default());
        assert_eq!(loaded.thresholds, QuotaThresholds::default());
        assert_eq!(loaded.runner, RunnerPolicyConfig::default());
    }

    #[test]
    fn config_precedence_defaults_global_repo_and_cli() {
        let tmp = TempDir::new().unwrap();
        let global_path = tmp.path().join("global").join("config.toml");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(global_path.parent().unwrap()).unwrap();
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        fs::write(
            &global_path,
            r#"
max_session_weekly_pct = 12.0
max_turn_pct = 10.0
max_burn_rate_pct_per_hr = 90.0

[model_burn_rate_overrides]
opus = 30.0
"#,
        )
        .unwrap();

        fs::write(
            repo_config_path(&repo),
            r#"
max_turn_pct = 5.0

[burn]
spike_runway_multiplier = 3.0

[thresholds]
yellow = 0.25
red = 0.10
"#,
        )
        .unwrap();

        let mut cfg = load_config_with_global_override(&repo, Some(&global_path)).unwrap();
        assert!((cfg.burn.max_session_weekly_pct - 12.0).abs() < 1e-9);
        assert!((cfg.burn.max_burn_rate_pct_per_hr - 90.0).abs() < 1e-9);
        assert!((cfg.burn.max_turn_pct - 5.0).abs() < 1e-9);
        assert!((cfg.burn.spike_runway_multiplier - 3.0).abs() < 1e-9);
        // Map-merge retains built-in "carbon = 45.0" alongside global "opus = 30.0".
        assert!(
            (cfg.burn
                .effective_burn_rate_cap("gemini-4-carbon-high", None)
                - 45.0)
                .abs()
                < 1e-9
        );
        assert!((cfg.burn.effective_burn_rate_cap("claude-opus-4", None) - 30.0).abs() < 1e-9);
        assert!(
            (cfg.burn
                .effective_burn_rate_cap("gemini-4-neon-medium", None)
                - 90.0)
                .abs()
                < 1e-9
        );
        assert!((cfg.thresholds.yellow - 0.25).abs() < 1e-9);
        assert!((cfg.thresholds.red - 0.10).abs() < 1e-9);

        // CLI overrides win over everything, including model overrides when max_burn_rate is Some.
        let cli = CliOverrides {
            max_session_weekly_pct: Some(20.0),
            max_burn_rate: Some(10000.0),
            max_turn_pct: Some(15.0),
            ..Default::default()
        };
        cfg.apply_cli_overrides(&cli);
        cfg.validate().unwrap();
        assert!((cfg.burn.max_session_weekly_pct - 20.0).abs() < 1e-9);
        assert!((cfg.burn.max_turn_pct - 15.0).abs() < 1e-9);
        assert!(
            (cfg.burn
                .effective_burn_rate_cap("gemini-4-carbon-high", cli.max_burn_rate)
                - 10000.0)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn model_burn_rate_overrides_merge_case_insensitively() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".quotanap")).unwrap();
        fs::write(
            repo_config_path(&repo),
            r#"
[model_burn_rate_overrides]
"CARBON" = 35.0
"#,
        )
        .unwrap();

        let cfg = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(cfg.burn.model_burn_rate_overrides.len(), 1);
        assert!(
            (cfg.burn
                .effective_burn_rate_cap("GEMINI-4-CARBON-HIGH", None)
                - 35.0)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn malformed_and_invalid_configs_return_errors_without_panicking() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        fs::write(repo_config_path(&repo), "this = [unterminated\n").unwrap();
        let err = load_config_with_global_override(&repo, None).unwrap_err();
        assert!(err.to_string().contains("failed to parse TOML config"));

        // Unknown field rejected
        fs::write(repo_config_path(&repo), "unknown_knob = 42.0\n").unwrap();
        assert!(load_config_with_global_override(&repo, None).is_err());

        // Invalid ranges rejected, while 10000.0 burn rate is permitted
        for bad in [
            "max_session_weekly_pct = -5.0\n",
            "max_session_weekly_pct = 0.0\n",
            "max_session_weekly_pct = 101.0\n",
            "max_turn_pct = 0.0\n",
            "max_turn_pct = 120.0\n",
            "max_burn_rate_pct_per_hr = 0.0\n",
            "spike_runway_multiplier = 0.0\n",
            "[model_burn_rate_overrides]\n\"   \" = 10.0\n",
            "[runner]\nmode = \"   \"\n",
            "[runner]\nunknown_runner_key = true\n",
        ] {
            fs::write(repo_config_path(&repo), bad).unwrap();
            assert!(
                load_config_with_global_override(&repo, None).is_err(),
                "expected validation error for:\n{bad}"
            );
        }

        // NaN / Inf rejected via validate()
        let nan_cfg = BurnPolicyConfig {
            max_session_weekly_pct: f64::NAN,
            ..Default::default()
        };
        assert!(nan_cfg.validate().is_err());

        let inf_cfg = BurnPolicyConfig {
            max_burn_rate_pct_per_hr: f64::INFINITY,
            ..Default::default()
        };
        assert!(inf_cfg.validate().is_err());

        // 10000.0 burn rate is valid
        fs::write(
            repo_config_path(&repo),
            "max_burn_rate_pct_per_hr = 10000.0\nmax_turn_pct = 100.0\n",
        )
        .unwrap();
        assert!(load_config_with_global_override(&repo, None).is_ok());
    }

    #[test]
    fn runner_policy_defaults_toml_sections_and_cli_precedence() {
        let tmp = TempDir::new().unwrap();
        let global_path = tmp.path().join("global").join("config.toml");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(global_path.parent().unwrap()).unwrap();
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        // Built-in default is dangerously_skip_permissions = true, mode = "accept-edits"
        let defaults = load_config_with_global_override(&repo, None).unwrap();
        assert!(defaults.runner.dangerously_skip_permissions);
        assert_eq!(defaults.runner.mode, "accept-edits");

        // Global [runner] sets false & auto; repo top-level dangerously_skip_permissions overrides [runner]
        fs::write(
            &global_path,
            "[runner]\ndangerously_skip_permissions = false\nmode = \"auto\"\n",
        )
        .unwrap();
        fs::write(
            repo_config_path(&repo),
            "dangerously_skip_permissions = false\n[runner]\ndangerously_skip_permissions = true\n",
        )
        .unwrap();

        // Top-level dangerously_skip_permissions in the same file wins over [runner]
        let mut cfg = load_config_with_global_override(&repo, Some(&global_path)).unwrap();
        assert!(!cfg.runner.dangerously_skip_permissions);
        assert_eq!(cfg.runner.mode, "auto");

        // CLI overrides win over config layers
        cfg.apply_cli_overrides(&CliOverrides {
            dangerously_skip_permissions: Some(true),
            mode: Some("plan".to_string()),
            ..Default::default()
        });
        cfg.validate().unwrap();
        assert!(cfg.runner.dangerously_skip_permissions);
        assert_eq!(cfg.runner.mode, "plan");
    }

    #[test]
    fn min_burn_window_secs_defaults_loads_and_validates() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        let defaults = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(defaults.burn.min_burn_window_secs, 120);

        fs::write(
            repo_config_path(&repo),
            "[burn]\nmin_burn_window_secs = 45\n",
        )
        .unwrap();
        let mut cfg = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(cfg.burn.min_burn_window_secs, 45);

        fs::write(
            repo_config_path(&repo),
            "min_burn_window_secs = 20\n[burn]\nmin_burn_window_secs = 90\n",
        )
        .unwrap();
        cfg = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(cfg.burn.min_burn_window_secs, 20);

        cfg.apply_cli_overrides(&CliOverrides {
            min_burn_window_secs: Some(10),
            ..Default::default()
        });
        cfg.validate().unwrap();
        assert_eq!(cfg.burn.min_burn_window_secs, 10);

        fs::write(repo_config_path(&repo), "min_burn_window_secs = 0\n").unwrap();
        assert!(load_config_with_global_override(&repo, None).is_err());
    }

    #[test]
    fn min_burn_window_secs_enforces_chrono_duration_upper_bound() {
        let valid_max = BurnPolicyConfig {
            min_burn_window_secs: MAX_MIN_BURN_WINDOW_SECS,
            ..Default::default()
        };
        assert!(valid_max.validate().is_ok());

        for bad_val in [MAX_MIN_BURN_WINDOW_SECS + 1, i64::MAX as u64, u64::MAX] {
            let invalid = BurnPolicyConfig {
                min_burn_window_secs: bad_val,
                ..Default::default()
            };
            let err = invalid
                .validate()
                .expect_err("values above MAX_MIN_BURN_WINDOW_SECS must fail validation");
            assert!(
                err.to_string().contains("min_burn_window_secs"),
                "unexpected error for {bad_val}: {err}"
            );
        }
    }

    #[test]
    fn on_checkpoint_cmd_defaults_none_and_supports_layer_overrides() {
        let tmp = TempDir::new().unwrap();
        let global_path = tmp.path().join("global").join("config.toml");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(global_path.parent().unwrap()).unwrap();
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        let defaults = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(defaults.on_checkpoint_cmd, None);

        fs::write(&global_path, "on_checkpoint_cmd = \"echo global\"\n").unwrap();
        let from_global = load_config_with_global_override(&repo, Some(&global_path)).unwrap();
        assert_eq!(
            from_global.on_checkpoint_cmd.as_deref(),
            Some("echo global")
        );

        fs::write(
            repo_config_path(&repo),
            "on_checkpoint_cmd = \"  curl -fsS https://example.invalid/hook  \"\n",
        )
        .unwrap();
        let from_repo = load_config_with_global_override(&repo, Some(&global_path)).unwrap();
        assert_eq!(
            from_repo.on_checkpoint_cmd.as_deref(),
            Some("curl -fsS https://example.invalid/hook")
        );

        // Blank repo override clears inherited global command
        fs::write(repo_config_path(&repo), "on_checkpoint_cmd = \"   \"\n").unwrap();
        let cleared = load_config_with_global_override(&repo, Some(&global_path)).unwrap();
        assert_eq!(cleared.on_checkpoint_cmd, None);
    }

    #[test]
    fn planner_fields_default_on_legacy_toml_and_apply_overrides() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        // Legacy TOML without planned_sprints_per_week or auto_pace_weekly
        fs::write(
            repo_config_path(&repo),
            "max_session_weekly_pct = 15.0\n[burn]\nmax_turn_pct = 8.0\n",
        )
        .unwrap();
        let legacy = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(legacy.burn.planned_sprints_per_week, 4);
        assert!(!legacy.burn.auto_pace_weekly);

        // Section + top-level TOML overrides
        fs::write(
            repo_config_path(&repo),
            "planned_sprints_per_week = 7\n[burn]\nplanned_sprints_per_week = 5\nauto_pace_weekly = true\n",
        )
        .unwrap();
        let mut cfg = load_config_with_global_override(&repo, None).unwrap();
        assert_eq!(cfg.burn.planned_sprints_per_week, 7);
        assert!(cfg.burn.auto_pace_weekly);

        // CLI overrides win
        cfg.apply_cli_overrides(&CliOverrides {
            sprints_per_week: Some(10),
            pace: Some(false),
            ..Default::default()
        });
        cfg.validate().unwrap();
        assert_eq!(cfg.burn.planned_sprints_per_week, 10);
        assert!(!cfg.burn.auto_pace_weekly);

        // Bounds validation (1..=28)
        for bad in [
            "planned_sprints_per_week = 0\n",
            "planned_sprints_per_week = 29\n",
        ] {
            fs::write(repo_config_path(&repo), bad).unwrap();
            assert!(load_config_with_global_override(&repo, None).is_err());
        }
    }

    #[test]
    fn keep_cache_warm_and_compact_warn_bytes_backwards_compatible() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        // Legacy TOML without v0.3.0 fields defaults cleanly
        fs::write(repo_config_path(&repo), "max_session_weekly_pct = 15.0\n").unwrap();
        let legacy = load_config_with_global_override(&repo, None).unwrap();
        assert!(!legacy.keep_cache_warm);
        assert_eq!(legacy.compact_warn_bytes, DEFAULT_COMPACT_WARN_BYTES);

        // Explicit TOML fields deserialize properly
        fs::write(
            repo_config_path(&repo),
            "keep_cache_warm = true\ncompact_warn_bytes = 256000\n",
        )
        .unwrap();
        let mut cfg = load_config_with_global_override(&repo, None).unwrap();
        assert!(cfg.keep_cache_warm);
        assert_eq!(cfg.compact_warn_bytes, 256_000);

        // CLI overrides win
        cfg.apply_cli_overrides(&CliOverrides {
            keep_cache_warm: Some(false),
            compact_warn_bytes: Some(1_024_000),
            ..Default::default()
        });
        assert!(!cfg.keep_cache_warm);
        assert_eq!(cfg.compact_warn_bytes, 1_024_000);
    }

    #[test]
    fn secret_denylist_and_auto_daemon_backwards_compatible() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".quotanap")).unwrap();

        // Legacy TOML without v0.4.0 fields defaults cleanly
        fs::write(repo_config_path(&repo), "max_session_weekly_pct = 15.0\n").unwrap();
        let legacy = load_config_with_global_override(&repo, None).unwrap();
        assert!(!legacy.auto_daemon);
        assert_eq!(legacy.secret_denylist, default_secret_denylist());

        // Explicit TOML fields deserialize properly
        fs::write(
            repo_config_path(&repo),
            "auto_daemon = true\nsecret_denylist = [\".env*\", \"*.secret\"]\n",
        )
        .unwrap();
        let mut cfg = load_config_with_global_override(&repo, None).unwrap();
        assert!(cfg.auto_daemon);
        assert_eq!(
            cfg.secret_denylist,
            vec![".env*".to_string(), "*.secret".to_string()]
        );

        // CLI overrides win
        cfg.apply_cli_overrides(&CliOverrides {
            auto_daemon: Some(false),
            secret_denylist: Some(vec!["*.key".to_string()]),
            ..Default::default()
        });
        assert!(!cfg.auto_daemon);
        assert_eq!(cfg.secret_denylist, vec!["*.key".to_string()]);
    }
}
