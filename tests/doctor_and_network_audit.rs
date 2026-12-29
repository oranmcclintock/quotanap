use std::fs;
use std::path::Path;
use std::process::Command;

use quotanap::doctor::{
    CheckStatus, DoctorOptions, DoctorReport, format_doctor_report, run_doctor,
};
use quotanap::hook::install_ide_in_dir;
use quotanap::ipc;
use tempfile::TempDir;

const FORBIDDEN_HTTP_CRATES: &[&str] = &[
    "reqwest",
    "ureq",
    "hyper",
    "surf",
    "isahc",
    "curl",
    "attohttpc",
    "minreq",
    "awc",
];

#[test]
fn zero_network_no_http_crates_in_cargo_manifest_or_lockfile() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    // 1. Parse Cargo.toml
    let manifest_raw =
        fs::read_to_string(manifest_dir.join("Cargo.toml")).expect("read Cargo.toml");
    let manifest: toml::Value = toml::from_str(&manifest_raw).expect("parse Cargo.toml");

    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(table) = manifest.get(section).and_then(toml::Value::as_table) {
            for dep in table.keys() {
                assert!(
                    !FORBIDDEN_HTTP_CRATES.contains(&dep.as_str()),
                    "forbidden HTTP crate '{dep}' found in Cargo.toml [{section}]"
                );
            }
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (target_name, target_val) in targets {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(table) = target_val.get(section).and_then(toml::Value::as_table) {
                    for dep in table.keys() {
                        assert!(
                            !FORBIDDEN_HTTP_CRATES.contains(&dep.as_str()),
                            "forbidden HTTP crate '{dep}' found in Cargo.toml [target.{target_name}.{section}]"
                        );
                    }
                }
            }
        }
    }

    // 2. Parse Cargo.lock
    let lock_raw = fs::read_to_string(manifest_dir.join("Cargo.lock")).expect("read Cargo.lock");
    let lock: toml::Value = toml::from_str(&lock_raw).expect("parse Cargo.lock");
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .expect("Cargo.lock [[package]] array");

    for pkg in packages {
        if let Some(name) = pkg.get("name").and_then(toml::Value::as_str) {
            assert!(
                !FORBIDDEN_HTTP_CRATES.contains(&name),
                "forbidden HTTP crate '{name}' found in Cargo.lock"
            );
        }
    }
}

#[test]
fn zero_network_no_raw_tcp_or_udp_sockets_in_src() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let forbidden_tokens = [
        "TcpStream",
        "TcpListener",
        "UdpSocket",
        "reqwest::",
        "ureq::",
    ];

    for entry in fs::read_dir(&src_dir).expect("read src/") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let raw = fs::read_to_string(&path).expect("read src file");
        // Exclude inline `#[cfg(test)]` modules at the bottom of source files.
        let non_test_code = raw.split("#[cfg(test)]").next().unwrap_or(&raw);
        for token in forbidden_tokens {
            assert!(
                !non_test_code.contains(token),
                "forbidden network token '{token}' found in {}",
                path.display()
            );
        }
    }
}

#[test]
fn doctor_healthy_setup_passes_and_emits_valid_json() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let gemini_dir = tmp.path().join("gemini");
    let runtime_dir = tmp.path().join("runtime");
    let skill_src = tmp.path().join("skill-src");
    fs::create_dir_all(repo_dir.join(".quotanap")).unwrap();
    fs::create_dir_all(&gemini_dir).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&skill_src).unwrap();

    // Mock agy binary
    let fake_agy = tmp.path().join("agy");
    fs::write(&fake_agy, "#!/bin/sh\nexit 0\n").unwrap();

    // Mock SKILL.md source
    fs::write(skill_src.join("SKILL.md"), "# quotanap skill\n").unwrap();

    // Valid .quotanap/config.toml with keep_cache_warm = true
    fs::write(
        repo_dir.join(".quotanap").join("config.toml"),
        "keep_cache_warm = true\n",
    )
    .unwrap();

    // Install IDE hooks + skill pointing at an existing binary (the test exe itself)
    let current_exe = std::env::current_exe().unwrap();
    install_ide_in_dir(
        &gemini_dir,
        Some(&skill_src),
        &current_exe.to_string_lossy(),
        true,
        2,
        30,
        true,
    )
    .expect("install_ide_in_dir");

    // Create a 0600 socket file in runtime_dir
    let sock_path = ipc::global_watch_socket_path(&runtime_dir);
    fs::write(&sock_path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let report = run_doctor(&DoctorOptions {
        dir: repo_dir.clone(),
        global: true,
        runtime_dir: Some(runtime_dir.clone()),
        gemini_dir: Some(gemini_dir.clone()),
        agy_bin_override: Some(fake_agy),
    });

    assert!(
        report.ok,
        "expected healthy doctor report to pass, got:\n{}",
        format_doctor_report(&report)
    );
    assert_eq!(report.checks.len(), 6);
    for expected in [
        "agy_cli",
        "config",
        "ide_hooks",
        "skill",
        "daemon_socket",
        "hook_smoke",
    ] {
        let check = report
            .checks
            .iter()
            .find(|c| c.name == expected)
            .unwrap_or_else(|| panic!("missing check '{expected}'"));
        assert_eq!(
            check.status,
            CheckStatus::Pass,
            "check '{expected}' was not Pass: {check:?}"
        );
    }

    // Verify `quotanap doctor --json` CLI emits valid DoctorReport JSON
    let bin = env!("CARGO_BIN_EXE_quotanap");
    let output = Command::new(bin)
        .arg("doctor")
        .arg("--json")
        .arg("--global")
        .arg("-d")
        .arg(&repo_dir)
        .arg("--runtime-dir")
        .arg(&runtime_dir)
        .arg("--gemini-dir")
        .arg(&gemini_dir)
        .output()
        .expect("run quotanap doctor --json");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: DoctorReport =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("invalid JSON ({e}): {stdout}"));
    assert_eq!(parsed.checks.len(), 6);
}

#[test]
fn doctor_missing_hooks_and_invalid_config_reports_fail_with_hints() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let gemini_dir = tmp.path().join("empty-gemini");
    let runtime_dir = tmp.path().join("empty-runtime");
    fs::create_dir_all(repo_dir.join(".quotanap")).unwrap();
    fs::create_dir_all(&gemini_dir).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();

    // Malformed .quotanap/config.toml
    fs::write(
        repo_dir.join(".quotanap").join("config.toml"),
        "this is not valid toml = = =\n",
    )
    .unwrap();

    let report = run_doctor(&DoctorOptions {
        dir: repo_dir,
        global: false,
        runtime_dir: Some(runtime_dir),
        gemini_dir: Some(gemini_dir),
        agy_bin_override: Some(tmp.path().join("missing-agy")),
    });

    assert!(!report.ok, "expected doctor report to fail");

    let config_check = report
        .checks
        .iter()
        .find(|c| c.name == "config")
        .expect("config check");
    assert_eq!(config_check.status, CheckStatus::Fail);
    assert!(
        config_check
            .hint
            .as_deref()
            .is_some_and(|h| !h.trim().is_empty()),
        "expected non-empty hint for config check"
    );

    let hooks_check = report
        .checks
        .iter()
        .find(|c| c.name == "ide_hooks")
        .expect("ide_hooks check");
    assert_eq!(hooks_check.status, CheckStatus::Fail);
    assert!(
        hooks_check
            .hint
            .as_deref()
            .is_some_and(|h| !h.trim().is_empty()),
        "expected non-empty hint for ide_hooks check"
    );
}
