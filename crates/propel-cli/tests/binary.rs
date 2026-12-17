//! End-to-end checks against the built `propel-engine` binary (process exit codes, stdout/stderr
//! split).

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
    let out = Command::cargo_bin("propel-engine")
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
    Command::cargo_bin("propel-engine")
        .unwrap()
        .arg("init")
        .arg(dir.path())
        .assert()
        .success();
    Command::cargo_bin("propel-engine")
        .unwrap()
        .arg("build")
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("server.eula: must be true"));
}

#[test]
fn no_daemon_is_exit_3_with_a_json_body_on_stderr() {
    Command::cargo_bin("propel-engine")
        .unwrap()
        .args(["--json", "--host", "unix:/nonexistent.sock", "ls"])
        .assert()
        .code(3)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::starts_with(
            "{\"error\":{\"code\":\"daemon_unreachable\"",
        ));
}

#[test]
fn usage_error_is_exit_2() {
    Command::cargo_bin("propel-engine")
        .unwrap()
        .arg("frobnicate")
        .assert()
        .code(2);
}

const FAKE_PROBE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../propel-core/tests/golden/fake-probe"
);

/// `PROPEL_FAKE_PROBE` (spec §7.2 IT-12) reaches the real binary: an Azure runner without assets.
#[test]
fn fake_probe_drives_doctor_and_the_file_4k_refusal() {
    let home = tempfile::tempdir().unwrap();
    let probe = format!("{FAKE_PROBE}/azure-hyperv-nested.json");
    let out = Command::cargo_bin("propel-engine")
        .unwrap()
        .env("PROPEL_FAKE_PROBE", &probe)
        .env("PROPEL_HOME", home.path())
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["host"]["env"], "hyperv-nested");
    // A dev build can't install assets (a warning); a `cargo xtask dist` build lacks them (a failure).
    let want = if v["assets"]["state"] == "dev-build" { 0 } else { 8 };
    assert_eq!(
        v["assets"]["state"],
        if want == 0 { "dev-build" } else { "missing" }
    );
    assert_eq!(out.status.code(), Some(want));

    Command::cargo_bin("propel-engine")
        .unwrap()
        .env("PROPEL_FAKE_PROBE", &probe)
        .args(["serve", "--memory-backing", "file-4k"])
        .assert()
        .code(8)
        .stderr(predicate::str::contains("file-4k is refused on hyperv-nested"));

    Command::cargo_bin("propel-engine")
        .unwrap()
        .env("PROPEL_FAKE_PROBE", home.path().join("absent.json"))
        .arg("doctor")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("PROPEL_FAKE_PROBE="));
}

/// The real probe of whatever machine runs the tests: always a well-formed report.
#[test]
fn doctor_probes_the_real_host() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::cargo_bin("propel-engine")
        .unwrap()
        .env_remove("PROPEL_FAKE_PROBE")
        .env("PROPEL_HOME", home.path())
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let code = out.status.code().unwrap();
    assert!(
        code == 0 || code == 8,
        "exit {code}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["schema"], "propel.doctor/v1");
    assert_eq!(v["ok"], code == 0);
    assert_eq!(v["host"]["os"], std::env::consts::OS);
}

/// `main` once held `stdout().lock()` / `stderr().lock()` for the whole run, and the daemon's
/// first log line from an API worker thread blocked forever on the lock: every request to a
/// socket-activated `propel-engine serve` hung. The daemon's own lines no longer take the lock
/// (`propel_core::log`), but any other thread's `print!` would still hang behind a held one.
#[test]
fn main_never_holds_the_stdio_locks() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs")).unwrap();
    let code: String = src
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !code.contains(".lock()"),
        "main.rs must not lock stdout/stderr:\n{code}"
    );
}

/// The daemon's disk-tier helper is this binary run with exactly this argv
/// (`propel_core::daemon::disk::helper`): renaming a flag here would break it.
#[test]
fn debug_compress_takes_the_daemons_helper_argv() {
    let d = tempfile::tempdir().unwrap();
    let (mem, out, index) = (d.path().join("mem"), d.path().join("out"), d.path().join("ix"));
    let mut body = vec![0u8; 4 << 20];
    body[0] = 7;
    body[(4 << 20) - 1] = 9;
    std::fs::write(&mem, &body).unwrap();
    Command::cargo_bin("propel-engine")
        .unwrap()
        .args(["debug", "compress", "--src"])
        .arg(&mem)
        .arg("--out")
        .arg(&out)
        .arg("--index")
        .arg(&index)
        .assert()
        .success();
    let ix = propel_core::chunks::ChunkIndex::from_json(&std::fs::read(&index).unwrap()).unwrap();
    assert_eq!(ix.total_bytes, 4 << 20);
    assert_eq!(std::fs::metadata(&out).unwrap().len(), ix.stored_bytes());
}

/// An unknown subcommand is clap's usage error: nothing named `propel-engine-NAME` or
/// `propel-NAME` on PATH runs in its place (the front door `propel` owns modules).
#[cfg(unix)]
#[test]
fn an_unknown_subcommand_is_a_usage_error_and_runs_nothing() {
    use std::io::Write as _;
    use std::process::Stdio;
    let d = tempfile::tempdir().unwrap();
    let marker = d.path().join("ran");
    for name in ["propel-foo", "propel-engine-foo", "propel-dev"] {
        // Written by a child process: an open write fd here could be inherited by another test
        // thread's fork and make the script ETXTBSY.
        let mut c = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(d.path().join(name))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let body = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        assert!(c.wait().unwrap().success());
    }
    // `new` and `create` were Propel Dev's aliases (dispatched to `propel-dev`, here on PATH).
    for sub in ["foo", "dev", "new", "create"] {
        Command::cargo_bin("propel-engine")
            .unwrap()
            .env("PATH", format!("{}:/usr/bin:/bin", d.path().display()))
            .arg(sub)
            .assert()
            .code(2)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(format!(
                "unrecognized subcommand '{sub}'"
            )));
    }
    assert!(!marker.exists(), "a plugin ran");
}

#[test]
fn an_unknown_subcommand_with_json_is_a_json_usage_error() {
    let out = Command::cargo_bin("propel-engine")
        .unwrap()
        .args(["--json", "frobnicate"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .get_output()
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(v["error"]["code"], "invalid_argument");
}
