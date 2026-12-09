//! The debug commands against the real guest servers (`propel-guest-init`'s testkit fake VM).

use propel_guest_init::testkit::{FakeVm, fake_vm};
use propel_proto::{ErrorBody, ErrorCode};
use serde_json::Value;
use std::time::Duration;

const REAL_LP_LINE: &str =
    include_str!("../../../propel-core/tests/golden/mc/luckperms-5.5.71-creategroup-term-linux.log");

struct Run {
    code: u8,
    out: String,
    err: String,
}

fn propel(args: &[&str]) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::run(
        std::iter::once("propel").chain(args.iter().copied()),
        &mut out,
        &mut err,
    );
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn vm(debug_exec: bool) -> (FakeVm, String) {
    let vm = fake_vm(0, 0, debug_exec, REAL_LP_LINE);
    let dir = vm.dir.path().display().to_string();
    (vm, dir)
}

fn code_of(r: &Run) -> ErrorCode {
    let b: ErrorBody = serde_json::from_str(r.err.trim()).unwrap_or_else(|e| panic!("{e}: {}", r.err));
    b.error.code
}

#[test]
fn step_moves_the_guest_wall_clock_by_the_offset() {
    // The fake guest starts an hour behind and lands its first step 200 ms late: two steps.
    let vm = fake_vm(200_000_000, 0, false, REAL_LP_LINE);
    let dir = vm.dir.path().display().to_string();
    let r = propel(&["debug", "step", "--instance", &dir, "--offset", "+24h", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["rc"], 0);
    assert_eq!(v["steps"], 2);
    assert_eq!(v["offset_ms"], 86_400_000);
    assert_eq!(v["rng_injected"], 32);
    let moved_h = v["guest_wall_moved_ms"].as_f64().unwrap() / 3.6e6;
    assert!((moved_h - 25.0).abs() < 0.01, "moved {moved_h} h");
    assert!(v["guest_wall_delta_ms"].as_f64().unwrap().abs() < 1000.0);

    let r = propel(&[
        "debug",
        "step",
        "--instance",
        &dir,
        "--offset",
        "-1h",
        "--no-inject",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    // From host+24h back to host-1h.
    let moved: f64 = r
        .out
        .split("moved ")
        .nth(1)
        .unwrap()
        .split(" s,")
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(r.out.starts_with("READY rc=0 steps=1 offset=-1h "), "{}", r.out);
    assert!((moved + 90_000.0).abs() < 1.0, "{}", r.out);
    assert!(r.out.contains(" 0 entropy bytes injected"), "{}", r.out);
}

#[test]
fn exec_expect_matches_the_real_luckperms_line_after_stripping_ansi() {
    let (_vm, dir) = vm(false);
    let r = propel(&[
        "debug",
        "exec",
        "--instance",
        &dir,
        "--expect",
        "ansicap was successfully created",
        "lp creategroup ansicap",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .trim_end()
            .ends_with("[LP] ansicap was successfully created."),
        "{:?}",
        r.out
    );
    assert!(!r.out.contains('\x1b'));

    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--idle",
        "100ms",
        "list",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["matched"], false);
    assert_eq!(v["lines"][0], "[12:00:01 INFO]: > list");

    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--expect",
        "never",
        "--timeout",
        "300ms",
        "quiet",
    ]);
    assert_eq!(code_of(&r), ErrorCode::ExpectNotMatched);
    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--expect",
        "(",
        "x",
    ]);
    assert_eq!(code_of(&r), ErrorCode::InvalidArgument);
}

#[test]
fn shell_exec_needs_debug_exec_and_reports_its_status() {
    let (_vm, dir) = vm(true);
    let r = propel(&[
        "debug",
        "exec",
        "--instance",
        &dir,
        "--shell",
        "--",
        "sh",
        "-c",
        "echo hi; echo oops >&2",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!((r.out.as_str(), r.err.as_str()), ("hi\n", "oops\n"));
    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--shell",
        "--",
        "sh",
        "-c",
        "exit 3",
    ]);
    assert_eq!(code_of(&r), ErrorCode::Internal);
    let first: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(first["status"], 3);

    let (_vm2, dir2) = vm(false);
    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir2,
        "--shell",
        "--",
        "true",
    ]);
    assert_ne!(r.code, 0);
    assert!(r.err.contains("debug_exec"), "{}", r.err);
}

#[test]
fn logs_print_from_an_offset_and_follow_until_the_log_ends() {
    let (_vm, dir) = vm(false);
    let r = propel(&["debug", "logs", "--instance", &dir]);
    assert_eq!(r.code, 0, "{}", r.err);
    let first = r.out.lines().next().unwrap().to_owned();
    assert!(first.contains("Done (1.0s)!"), "{}", r.out);
    let r = propel(&[
        "debug",
        "logs",
        "--instance",
        &dir,
        "--from",
        &(first.len() + 1).to_string(),
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.out.contains("Done ("), "{}", r.out);

    // `stop` ends the server, which closes the log: follow drains it and returns.
    assert_eq!(
        propel(&["debug", "exec", "--instance", &dir, "--idle", "100ms", "hello"]).code,
        0
    );
    assert_eq!(
        propel(&["debug", "exec", "--instance", &dir, "--idle", "300ms", "stop"]).code,
        0
    );
    let r = propel(&["debug", "logs", "--instance", &dir, "-f"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("> hello"), "{}", r.out);
}

#[test]
fn control_sends_one_raw_request() {
    let (_vm, dir) = vm(false);
    let r = propel(&["debug", "control", "--instance", &dir, r#"{"op":"health"}"#]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["java"]["state"], "running");
    for bad in [r#"{"op":"nope"}"#, "not json", r#"{"op":"logs.follow","from":0}"#] {
        let r = propel(&["--json", "debug", "control", "--instance", &dir, bad]);
        assert_eq!(code_of(&r), ErrorCode::InvalidArgument, "{bad}");
    }
    let r = propel(&[
        "--json",
        "debug",
        "control",
        "--instance",
        &dir,
        r#"{"op":"flush"}"#,
    ]);
    assert_ne!(r.code, 0);
    assert!(r.err.contains("unsupported"), "{}", r.err);
}

#[test]
fn a_missing_instance_is_not_found() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().display().to_string();
    for args in [
        vec!["--json", "debug", "step", "--instance", &dir],
        vec!["--json", "debug", "logs", "--instance", &dir],
        vec![
            "--json",
            "debug",
            "control",
            "--instance",
            &dir,
            r#"{"op":"health"}"#,
        ],
        vec!["--json", "debug", "exec", "--instance", &dir, "list"],
    ] {
        assert_eq!(code_of(&propel(&args)), ErrorCode::NotFound, "{args:?}");
    }
    assert_eq!(
        super::instances_root(),
        std::path::Path::new(propel_core::boot::INSTANCES_DIR)
    );
    assert_eq!(
        super::dur(propel_core::duration::HumanDuration::from_millis(0)),
        Duration::from_millis(1)
    );
}

#[test]
fn boot_refuses_without_linux_root_and_assets() {
    let d = tempfile::tempdir().unwrap();
    let r = propel(&["--json", "debug", "boot", &d.path().display().to_string()]);
    assert_eq!(code_of(&r), ErrorCode::EnvUnsupported, "{}", r.err);
    // The command is hidden from help but parses.
    assert!(!propel(&["--help"]).out.contains("\n  debug "));
    assert_eq!(propel(&["debug", "boot", "--help"]).code, 0);
}
