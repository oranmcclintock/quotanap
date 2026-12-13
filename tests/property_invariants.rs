use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, FixedOffset, Utc};
use proptest::prelude::*;
use serde_json::json;
use tempfile::TempDir;

use quotanap::git::{current_branch, ensure_safe_branch, sanitize_slug};
#[cfg(unix)]
use quotanap::quota::fetch_usage;
use quotanap::quota::{
    ModelGroup, QuotaBucket, QuotaThresholds, QuotaZone, UsageData, compute_resume_at,
    merge_conservative, parse_usage_json,
};
use quotanap::runner::{build_prompt, inspect_stream_event};
use quotanap::schema::{HandoffState, UsageSummary};
use quotanap::wake::{
    ResumeCmdSpec, build_resume_cmd, cleanup_systemd_in_dir, escape_xml, parse_windows_cmd_tokens,
    render_launchd_plist_with_offset, render_unit_files, render_windows_task_xml, unescape_xml,
    windows_escape_arg,
};

fn zone_rank(z: QuotaZone) -> u8 {
    match z {
        QuotaZone::Red => 0,
        QuotaZone::Yellow => 1,
        QuotaZone::Green => 2,
    }
}

fn has_unescaped_percent(s: &str) -> bool {
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '%' && chars.next() != Some('%') {
            return true;
        }
    }
    false
}

fn flag_value<'a>(cmd: &'a [String], flag: &str) -> Option<&'a str> {
    cmd.windows(2).find(|w| w[0] == flag).map(|w| w[1].as_str())
}

fn collect_buckets(data: &UsageData) -> BTreeMap<(String, String), (f64, String)> {
    let mut map = BTreeMap::new();
    for g in &data.groups {
        for b in &g.buckets {
            map.insert(
                (g.name.to_ascii_lowercase(), b.id.clone()),
                (b.remaining_fraction, b.reset_time.clone()),
            );
        }
    }
    map
}

type BucketSpec = (usize, f64, usize);
type GroupSpec = (usize, Vec<BucketSpec>);

fn build_usage_data(spec: Vec<GroupSpec>, tag: &str) -> UsageData {
    let mut seen_groups = BTreeSet::new();
    let mut seen_buckets = BTreeSet::new();
    let mut groups = Vec::new();

    for (g_idx, bucket_specs) in spec {
        if !seen_groups.insert(g_idx) {
            continue;
        }
        let mut buckets = Vec::new();
        for (b_idx, frac, hour) in bucket_specs {
            if !seen_buckets.insert(b_idx) {
                continue;
            }
            let day = if tag == "a" { 1 } else { 2 };
            buckets.push(QuotaBucket {
                id: format!("bucket-{b_idx}"),
                name: format!("Bucket {b_idx}"),
                window: if b_idx % 2 == 0 {
                    "weekly".to_string()
                } else {
                    "5h".to_string()
                },
                remaining_fraction: frac,
                reset_time: format!("2099-01-{day:02}T{:02}:00:00Z", hour % 24),
            });
        }
        groups.push(ModelGroup {
            name: format!("Group-{g_idx}"),
            description: format!("Desc {g_idx}"),
            buckets,
        });
    }

    UsageData { groups }
}

proptest! {
    #[test]
    fn sanitize_slug_invariants(input in any::<String>()) {
        let out = sanitize_slug(&input);
        prop_assert!(!out.is_empty(), "slug must not be empty");
        prop_assert!(out.len() <= 48, "slug length {} exceeds 48", out.len());
        prop_assert!(
            out.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'),
            "invalid char in slug: {out}"
        );
        prop_assert!(!out.starts_with('-') && !out.ends_with('-'), "leading/trailing dash in {out}");
        prop_assert!(!out.contains("--"), "double dash in {out}");
        prop_assert_eq!(sanitize_slug(&out), out, "sanitize_slug must be idempotent");
    }

    #[test]
    fn compute_resume_at_always_strictly_after_now(
        raw in any::<String>(),
        window in prop_oneof![Just("weekly".to_string()), Just("5h".to_string()), any::<String>()],
        now_ts in 1_700_000_000i64..=1_900_000_000i64,
        buffer_secs in 0i64..=86_400i64,
    ) {
        let now = DateTime::<Utc>::from_timestamp(now_ts, 0).unwrap();
        let resumed = compute_resume_at(&raw, &window, now, buffer_secs);
        prop_assert!(resumed > now, "resume_at ({resumed}) must be strictly > now ({now})");
    }

    #[test]
    fn compute_resume_at_exact_for_future_rfc3339(
        now_ts in 1_700_000_000i64..=1_900_000_000i64,
        delta_secs in 1i64..=1_000_000i64,
        buffer_secs in 0i64..=86_400i64,
        window in prop_oneof![Just("weekly".to_string()), Just("5h".to_string())],
    ) {
        let now = DateTime::<Utc>::from_timestamp(now_ts, 0).unwrap();
        let reset = now + Duration::seconds(delta_secs);
        let raw = reset.to_rfc3339();
        let resumed = compute_resume_at(&raw, &window, now, buffer_secs);
        prop_assert_eq!(resumed, reset + Duration::seconds(buffer_secs));
    }

    #[test]
    fn compute_resume_at_fallback_for_epoch_past_and_invalid(
        now_ts in 1_700_000_000i64..=1_900_000_000i64,
        past_delta in 1i64..=1_000_000i64,
        buffer_secs in 0i64..=86_400i64,
        is_weekly in any::<bool>(),
        kind in 0u8..3u8,
    ) {
        let now = DateTime::<Utc>::from_timestamp(now_ts, 0).unwrap();
        let window = if is_weekly { "weekly" } else { "5h" };
        let expected_fallback_hours = if is_weekly { 24 } else { 5 };
        let expected = now + Duration::hours(expected_fallback_hours) + Duration::seconds(buffer_secs);

        let raw = match kind {
            0 => "1970-01-01T00:00:00Z".to_string(),
            1 => (now - Duration::seconds(past_delta)).to_rfc3339(),
            _ => "not-a-valid-rfc3339-timestamp".to_string(),
        };

        let resumed = compute_resume_at(&raw, window, now, buffer_secs);
        prop_assert_eq!(resumed, expected);
    }

    #[test]
    fn quota_thresholds_validate_monotonic_and_boundaries(
        a in 0.0f64..=1.0f64,
        b in 0.0f64..=1.0f64,
        buffer_secs in 0i64..=86_400i64,
        f1_raw in 0.0f64..=1.0f64,
        f2_raw in 0.0f64..=1.0f64,
    ) {
        let red = a.min(b);
        let yellow = a.max(b);
        let thresholds = QuotaThresholds {
            yellow,
            red,
            resume_buffer_secs: buffer_secs,
        };
        prop_assert!(thresholds.validate().is_ok());

        let f1 = f1_raw.min(f2_raw);
        let f2 = f1_raw.max(f2_raw);
        let z1 = thresholds.classify(f1);
        let z2 = thresholds.classify(f2);
        prop_assert!(zone_rank(z1) <= zone_rank(z2), "classify must be monotonic");

        for f in [f1, f2, red, yellow] {
            let expected = if f < red {
                QuotaZone::Red
            } else if f <= yellow {
                QuotaZone::Yellow
            } else {
                QuotaZone::Green
            };
            prop_assert_eq!(thresholds.classify(f), expected);
        }
    }

    #[test]
    fn merge_conservative_preserves_all_buckets_and_takes_min_with_paired_reset(
        spec_a in prop::collection::vec((0usize..4, prop::collection::vec((0usize..6, 0.0f64..=1.0f64, 0usize..24), 0..4)), 0..4),
        spec_b in prop::collection::vec((0usize..4, prop::collection::vec((0usize..6, 0.0f64..=1.0f64, 0usize..24), 0..4)), 0..4),
    ) {
        let data_a = build_usage_data(spec_a, "a");
        let data_b = build_usage_data(spec_b, "b");
        let map_a = collect_buckets(&data_a);
        let map_b = collect_buckets(&data_b);

        let merged = merge_conservative(data_a, data_b);
        let map_m = collect_buckets(&merged);

        let all_ids: BTreeSet<&(String, String)> = map_a.keys().chain(map_b.keys()).collect();
        prop_assert_eq!(map_m.len(), all_ids.len());

        for id in all_ids {
            let (m_frac, m_reset) = map_m.get(id).expect("bucket must be present in merged output");
            match (map_a.get(id), map_b.get(id)) {
                (Some((af, ar)), Some((bf, br))) => {
                    prop_assert_eq!(*m_frac, af.min(*bf));
                    if af < bf {
                        prop_assert_eq!(m_reset, ar);
                    } else if bf < af {
                        prop_assert_eq!(m_reset, br);
                    } else {
                        prop_assert!(m_reset == ar || m_reset == br);
                    }
                }
                (Some((af, ar)), None) => {
                    prop_assert_eq!(*m_frac, *af);
                    prop_assert_eq!(m_reset, ar);
                }
                (None, Some((bf, br))) => {
                    prop_assert_eq!(*m_frac, *bf);
                    prop_assert_eq!(m_reset, br);
                }
                (None, None) => unreachable!(),
            }
        }
    }

    #[test]
    fn handoff_state_save_atomic_roundtrip_and_no_stray_tmp(
        task_id in "[a-zA-Z0-9_-]{1,20}",
        goal in "[a-zA-Z0-9_-][a-zA-Z0-9 _-]{0,39}",
        current_phase in "[a-zA-Z0-9_-]{1,20}",
        next_action in "[a-zA-Z0-9_-][a-zA-Z0-9 _-]{0,39}",
        completed_steps in prop::collection::vec("[a-zA-Z0-9 _-]{1,20}", 0..4),
        working_set in prop::collection::vec("[a-zA-Z0-9._/-]{1,20}", 0..4),
        blockers in prop::collection::vec("[a-zA-Z0-9 _-]{1,20}", 0..3),
        conversation_id in prop::option::of("[a-zA-Z0-9_-]{1,20}"),
        last_commit_sha in prop::option::of("[0-9a-f]{7,40}"),
        completed in any::<bool>(),
        filename in prop_oneof![Just("state.json"), Just("state.custom"), Just("noext")],
    ) {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(filename);

        let mut state = HandoffState::new(
            task_id.clone(),
            goal.clone(),
            current_phase.clone(),
            next_action.clone(),
            working_set.clone(),
        );
        state.completed_steps = completed_steps.clone();
        state.blockers = blockers.clone();
        state.conversation_id = conversation_id.clone();
        state.last_commit_sha = last_commit_sha.clone();
        state.completed = completed;

        state.save_atomic(&path).unwrap();
        let loaded = HandoffState::load(&path).unwrap();

        prop_assert_eq!(loaded.version, state.version);
        prop_assert_eq!(loaded.task_id, task_id);
        prop_assert_eq!(loaded.goal, goal);
        prop_assert_eq!(loaded.current_phase, current_phase);
        prop_assert_eq!(loaded.completed_steps, completed_steps);
        prop_assert_eq!(loaded.working_set, working_set);
        prop_assert_eq!(loaded.next_action, next_action);
        prop_assert_eq!(loaded.blockers, blockers);
        prop_assert_eq!(loaded.conversation_id, conversation_id);
        prop_assert_eq!(loaded.last_commit_sha, last_commit_sha);
        prop_assert_eq!(loaded.completed, completed);
        prop_assert_eq!(loaded.updated_at, state.updated_at);

        let entries: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        prop_assert_eq!(entries, vec![filename.to_string()]);
    }

    #[test]
    fn render_unit_files_escapes_specifiers_and_blocks_line_injection(
        task_suffix in "[a-zA-Z0-9 %\"'\\\\\n\r]{0,20}",
        arg_middle in "[a-zA-Z0-9 %\"'\\\\\n\r]{0,25}",
    ) {
        let task_id = format!("task-%u-%h-{task_suffix}\nINJECTED_TASK=evil");
        let resume_at = DateTime::<Utc>::from_timestamp(1_900_000_000, 0).unwrap();
        let resume_cmd = vec![
            "/usr/local/bin/quotanap".to_string(),
            "run".to_string(),
            "--handoff".to_string(),
            format!("/tmp/%u/%h/{arg_middle}\nExecStartPre=/bin/evil"),
            "".to_string(),
            "arg with spaces \"quotes\" \\backslash\\ %i".to_string(),
        ];

        let (service, timer) = render_unit_files(&task_id, resume_at, &resume_cmd);

        let svc_desc_lines: Vec<&str> = service
            .lines()
            .filter(|l| l.starts_with("Description="))
            .collect();
        let svc_exec_lines: Vec<&str> = service
            .lines()
            .filter(|l| l.starts_with("ExecStart="))
            .collect();
        let tmr_desc_lines: Vec<&str> = timer
            .lines()
            .filter(|l| l.starts_with("Description="))
            .collect();

        prop_assert_eq!(svc_desc_lines.len(), 1);
        prop_assert_eq!(svc_exec_lines.len(), 1);
        prop_assert_eq!(tmr_desc_lines.len(), 1);

        prop_assert!(!has_unescaped_percent(svc_desc_lines[0]), "unescaped % in service Description: {}", svc_desc_lines[0]);
        prop_assert!(!has_unescaped_percent(svc_exec_lines[0]), "unescaped % in service ExecStart: {}", svc_exec_lines[0]);
        prop_assert!(!has_unescaped_percent(tmr_desc_lines[0]), "unescaped % in timer Description: {}", tmr_desc_lines[0]);

        for line in service.lines().chain(timer.lines()) {
            prop_assert!(!line.starts_with("INJECTED_TASK="), "line injection via task_id: {line}");
            prop_assert!(!line.starts_with("ExecStartPre="), "line injection via arg: {line}");
            prop_assert!(!line.contains('\r'), "carriage return leaked into unit line: {line:?}");
        }
    }

    #[test]
    fn build_resume_cmd_preserves_all_spec_fields(
        exe in "[a-zA-Z0-9/_.-]{1,30}",
        handoff in "[a-zA-Z0-9/_.-]{1,30}",
        repo in "[a-zA-Z0-9/_.-]{1,30}",
        model in "[a-zA-Z0-9._-]{1,20}",
        fallback_model in prop::option::of("[a-zA-Z0-9._-]{1,20}"),
        mode in "[a-zA-Z0-9_-]{1,15}",
        yellow in 0.2f64..=0.9f64,
        red in 0.01f64..=0.19f64,
        resume_buffer_secs in 0i64..=3600i64,
        double_check in any::<bool>(),
        max_consecutive_errors in 1u32..=20u32,
        max_turn_tokens in prop::option::of(100u64..=500_000u64),
        turn_timeout_secs in 1u64..=3600u64,
        allow_main in any::<bool>(),
        loop_mode in any::<bool>(),
        max_slices in 1u32..=100u32,
        cooldown_secs in 0u64..=300u64,
        agy_bin in "[a-zA-Z0-9/_.-]{1,30}",
    ) {
        let spec = ResumeCmdSpec {
            handoff: PathBuf::from(&handoff),
            repo: PathBuf::from(&repo),
            model: model.clone(),
            fallback_model: fallback_model.clone(),
            mode: mode.clone(),
            yellow,
            red,
            resume_buffer_secs,
            double_check,
            max_consecutive_errors,
            max_turn_tokens,
            turn_timeout_secs,
            allow_main,
            loop_mode,
            max_slices,
            cooldown_secs,
            agy_bin: agy_bin.clone(),
        };

        let cmd = build_resume_cmd(&exe, &spec);
        prop_assert_eq!(cmd.first().map(String::as_str), Some(exe.as_str()));
        prop_assert_eq!(cmd.get(1).map(String::as_str), Some("run"));
        prop_assert_eq!(flag_value(&cmd, "--handoff"), Some(handoff.as_str()));
        prop_assert_eq!(flag_value(&cmd, "--repo"), Some(repo.as_str()));
        prop_assert_eq!(flag_value(&cmd, "--model"), Some(model.as_str()));
        prop_assert_eq!(flag_value(&cmd, "--fallback-model"), fallback_model.as_deref());
        prop_assert_eq!(flag_value(&cmd, "--mode"), Some(mode.as_str()));

        let parsed_yellow: f64 = flag_value(&cmd, "--yellow").unwrap().parse().unwrap();
        let parsed_red: f64 = flag_value(&cmd, "--red").unwrap().parse().unwrap();
        prop_assert!((parsed_yellow - yellow).abs() < 1e-12);
        prop_assert!((parsed_red - red).abs() < 1e-12);

        prop_assert_eq!(
            flag_value(&cmd, "--resume-buffer-secs").map(str::to_string),
            Some(resume_buffer_secs.to_string())
        );
        prop_assert_eq!(cmd.iter().any(|a| a == "--double-check"), double_check);
        prop_assert_eq!(
            flag_value(&cmd, "--max-consecutive-errors").map(str::to_string),
            Some(max_consecutive_errors.to_string())
        );
        prop_assert_eq!(
            flag_value(&cmd, "--max-turn-tokens").map(str::to_string),
            max_turn_tokens.map(|v| v.to_string())
        );
        prop_assert_eq!(
            flag_value(&cmd, "--turn-timeout-secs").map(str::to_string),
            Some(turn_timeout_secs.to_string())
        );
        prop_assert_eq!(cmd.iter().any(|a| a == "--allow-main"), allow_main);
        prop_assert_eq!(cmd.iter().any(|a| a == "--loop"), loop_mode);
        prop_assert_eq!(
            flag_value(&cmd, "--max-slices").map(str::to_string),
            if loop_mode {
                Some(max_slices.to_string())
            } else {
                None
            }
        );
        prop_assert_eq!(
            flag_value(&cmd, "--cooldown-secs").map(str::to_string),
            Some(cooldown_secs.to_string())
        );
        prop_assert_eq!(flag_value(&cmd, "--agy-bin"), Some(agy_bin.as_str()));
    }

    #[test]
    fn windows_escape_arg_and_xml_roundtrip(
        args in prop::collection::vec("[a-zA-Z0-9 _./:\\\\&<>'\"\t\n\r-]{0,30}", 1..8)
    ) {
        let normalized: Vec<String> = args
            .iter()
            .map(|a| a.replace(['\r', '\n'], " "))
            .collect();
        let joined = normalized
            .iter()
            .map(|a| windows_escape_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        let xml_roundtrip = unescape_xml(&escape_xml(&joined));
        let parsed = parse_windows_cmd_tokens(&xml_roundtrip);
        prop_assert_eq!(parsed, normalized);
    }

    #[test]
    fn launchd_plist_and_windows_task_xml_block_tag_injection(
        task_suffix in "[a-zA-Z0-9 &<>\"'\\\\/\n\r-]{0,20}",
        arg_middle in "[a-zA-Z0-9 &<>\"'\\\\/\n\r-]{0,25}",
    ) {
        let task_id = format!("task-{task_suffix}--<EvilTag/>");
        let utc_dt = DateTime::<Utc>::from_timestamp(1_900_000_000, 0).unwrap();
        let fixed_dt = utc_dt.with_timezone(&FixedOffset::west_opt(5 * 3600).unwrap());
        let cmd = vec![
            r"C:\bin\quotanap.exe".to_string(),
            "run".to_string(),
            "--handoff".to_string(),
            format!("/tmp/{arg_middle}/</string><Evil/>"),
            "--repo".to_string(),
            format!("/tmp/repo-{arg_middle}"),
        ];

        let plist = render_launchd_plist_with_offset(&task_id, fixed_dt, &cmd);
        prop_assert_eq!(plist.matches("<plist ").count(), 1);
        prop_assert_eq!(plist.matches("</plist>").count(), 1);
        prop_assert!(!plist.contains("<EvilTag"));
        prop_assert!(!plist.contains("<Evil/>"));
        prop_assert!(plist.contains("<key>StartCalendarInterval</key>"));
        prop_assert!(!plist.contains("<key>Year</key>"));
        prop_assert!(!plist.contains("<key>Second</key>"));

        let win_xml = render_windows_task_xml(&task_id, utc_dt, &cmd);
        prop_assert_eq!(win_xml.matches("<Task ").count(), 1);
        prop_assert_eq!(win_xml.matches("</Task>").count(), 1);
        prop_assert!(!win_xml.contains("<EvilTag"));
        prop_assert!(!win_xml.contains("<Evil/>"));
        prop_assert!(win_xml.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
    }
}

#[test]
fn quota_thresholds_validate_rejects_invalid_configs() {
    let invalid_cases = [
        QuotaThresholds {
            yellow: 0.20,
            red: 0.30,
            resume_buffer_secs: 60,
        },
        QuotaThresholds {
            yellow: f64::NAN,
            red: 0.10,
            resume_buffer_secs: 60,
        },
        QuotaThresholds {
            yellow: 0.20,
            red: f64::NAN,
            resume_buffer_secs: 60,
        },
        QuotaThresholds {
            yellow: 0.20,
            red: -0.1,
            resume_buffer_secs: 60,
        },
        QuotaThresholds {
            yellow: 1.5,
            red: 0.10,
            resume_buffer_secs: 60,
        },
        QuotaThresholds {
            yellow: 0.20,
            red: 0.10,
            resume_buffer_secs: -1,
        },
    ];

    for cfg in invalid_cases {
        assert!(
            cfg.validate().is_err(),
            "expected invalid QuotaThresholds to fail validation: {cfg:?}"
        );
    }
}

#[test]
fn parse_usage_json_rejects_out_of_range_remaining_fraction() {
    let over_one = r#"{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":1.5,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}"#;
    let negative = r#"{"conversation_id":"","status":"SUCCESS","usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":-0.1,"reset_time":"2099-01-01T05:00:00Z"}]}]}}}"#;

    assert!(parse_usage_json(over_one).is_err());
    assert!(parse_usage_json(negative).is_err());
}

#[test]
fn save_atomic_validation_failure_leaves_no_tmp_files() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.custom");
    let invalid = HandoffState::new(
        "".to_string(),
        "goal".to_string(),
        "phase".to_string(),
        "next".to_string(),
        vec![],
    );
    assert!(invalid.save_atomic(&path).is_err());
    let entries: Vec<_> = fs::read_dir(tmp.path()).unwrap().collect();
    assert!(
        entries.is_empty(),
        "expected zero files after failed save_atomic"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fetch_usage_times_out_and_kills_hung_child() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let script = tmp.path().join("hung-agy.sh");
    let tmp_script = tmp
        .path()
        .join(format!(".hung-agy.{}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp_script).unwrap();
        f.write_all(b"#!/usr/bin/env bash\nsleep 30\n").unwrap();
        f.sync_all().unwrap();
    }
    let mut perms = fs::metadata(&tmp_script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tmp_script, perms).unwrap();
    fs::rename(&tmp_script, &script).unwrap();
    tokio::time::sleep(StdDuration::from_millis(5)).await;

    let start = Instant::now();
    let res = fetch_usage(script.to_str().unwrap(), 1, false).await;
    let elapsed = start.elapsed();

    assert!(res.is_err(), "hung fetch_usage must return Err");
    assert!(
        elapsed < StdDuration::from_secs(4),
        "fetch_usage took too long to time out: {elapsed:?}"
    );
}

#[tokio::test]
async fn git_current_branch_and_ensure_safe_branch_on_unborn_head() {
    let tmp = TempDir::new().unwrap();
    let status = Command::new("git")
        .current_dir(tmp.path())
        .args(["init", "-b", "main"])
        .status()
        .expect("git init failed");
    assert!(status.success());

    let initial = current_branch(tmp.path()).await.unwrap();
    assert_eq!(initial, "main");

    let safe = ensure_safe_branch(tmp.path(), "unborn-task", false)
        .await
        .unwrap();
    assert_eq!(safe, "wip/quotanap-unborn-task");

    let after = current_branch(tmp.path()).await.unwrap();
    assert_eq!(after, "wip/quotanap-unborn-task");
}

#[tokio::test]
async fn cleanup_systemd_in_dir_removes_units_and_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let resume_at = DateTime::<Utc>::from_timestamp(1_900_000_000, 0).unwrap();
    let cmd = vec!["quotanap".to_string(), "run".to_string()];
    let (service, timer) = render_unit_files("cleanup-demo", resume_at, &cmd);

    let svc_path = tmp.path().join("quotanap-resume-cleanup-demo.service");
    let tmr_path = tmp.path().join("quotanap-resume-cleanup-demo.timer");
    fs::write(&svc_path, service).unwrap();
    fs::write(&tmr_path, timer).unwrap();

    let removed_first = cleanup_systemd_in_dir("cleanup-demo", Some(tmp.path()))
        .await
        .unwrap();
    assert!(removed_first);
    assert!(!svc_path.exists());
    assert!(!tmr_path.exists());

    let removed_second = cleanup_systemd_in_dir("cleanup-demo", Some(tmp.path()))
        .await
        .unwrap();
    assert!(!removed_second);
}

#[test]
fn inspect_stream_event_resets_consecutive_errors_on_tool_success() {
    let mut consecutive_errors = 0u32;
    let mut usage = UsageSummary {
        input_tokens: 0,
        output_tokens: 0,
        thinking_tokens: 0,
        cache_read_tokens: 0,
        total_tokens: 0,
        num_turns: 0,
    };
    let mut conversation_id = None;

    let err_ev = json!({"event": "tool_result", "is_error": true});
    let ok_ev = json!({"event": "tool_result", "is_error": false});

    inspect_stream_event(
        &err_ev,
        &mut consecutive_errors,
        &mut usage,
        &mut conversation_id,
    );
    inspect_stream_event(
        &err_ev,
        &mut consecutive_errors,
        &mut usage,
        &mut conversation_id,
    );
    assert_eq!(consecutive_errors, 2);

    inspect_stream_event(
        &ok_ev,
        &mut consecutive_errors,
        &mut usage,
        &mut conversation_id,
    );
    assert_eq!(consecutive_errors, 0);

    inspect_stream_event(
        &err_ev,
        &mut consecutive_errors,
        &mut usage,
        &mut conversation_id,
    );
    inspect_stream_event(
        &err_ev,
        &mut consecutive_errors,
        &mut usage,
        &mut conversation_id,
    );
    assert_eq!(consecutive_errors, 2);
}

#[test]
fn build_prompt_includes_yellow_zone_only_for_yellow() {
    let handoff = HandoffState::new(
        "prompt-1".to_string(),
        "Ship feature".to_string(),
        "phase-1".to_string(),
        "Implement parser".to_string(),
        vec!["src/lib.rs".to_string()],
    );

    let yellow_prompt = build_prompt(&handoff, Path::new("/tmp/handoff.json"), QuotaZone::Yellow);
    let green_prompt = build_prompt(&handoff, Path::new("/tmp/handoff.json"), QuotaZone::Green);

    assert!(yellow_prompt.contains("YELLOW ZONE"));
    assert!(!green_prompt.contains("YELLOW ZONE"));
}
