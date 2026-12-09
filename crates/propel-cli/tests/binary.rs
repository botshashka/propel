//! End-to-end checks against the built `propel` binary (process exit codes, stdout/stderr split).

use assert_cmd::Command;
use predicates::prelude::*;

fn pinned_agent_sha() -> String {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/agent/SHA256");
    std::fs::read_to_string(p)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn version_json_matches_guest_agent_sha256() {
    let out = Command::cargo_bin("propel")
        .unwrap()
        .args(["version", "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(out.stderr.is_empty());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["agent_sha256"], serde_json::Value::from(pinned_agent_sha()));
    assert_eq!(v["api"], 1);
}

#[test]
fn init_then_build_reports_the_eula_with_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("propel")
        .unwrap()
        .arg("init")
        .arg(dir.path())
        .assert()
        .success();
    Command::cargo_bin("propel")
        .unwrap()
        .arg("build")
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("server.eula: must be true"));
}

#[test]
fn not_implemented_is_exit_8_with_a_json_body_on_stderr() {
    Command::cargo_bin("propel")
        .unwrap()
        .args(["--json", "spawn", "lp-demo"])
        .assert()
        .code(8)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::starts_with(
            "{\"error\":{\"code\":\"not_implemented\"",
        ));
}

#[test]
fn usage_error_is_exit_2() {
    Command::cargo_bin("propel")
        .unwrap()
        .arg("frobnicate")
        .assert()
        .code(2);
}
