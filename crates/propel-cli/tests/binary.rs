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
fn no_daemon_is_exit_3_with_a_json_body_on_stderr() {
    Command::cargo_bin("propel")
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
    Command::cargo_bin("propel")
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
    let out = Command::cargo_bin("propel")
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

    Command::cargo_bin("propel")
        .unwrap()
        .env("PROPEL_FAKE_PROBE", &probe)
        .args(["serve", "--memory-backing", "file-4k"])
        .assert()
        .code(8)
        .stderr(predicate::str::contains("file-4k is refused on hyperv-nested"));

    Command::cargo_bin("propel")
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
    let out = Command::cargo_bin("propel")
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
/// socket-activated `propel serve` hung. The daemon's own lines no longer take the lock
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
    Command::cargo_bin("propel")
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

/// Plugins (`propel NAME` → `propel-NAME`), run for real: the plugin takes the process's place.
#[cfg(unix)]
mod plugins {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::Stdio;

    /// Writes the executable `path` from a child process: written here, its open write fd would
    /// be inherited by whatever another test thread forks meanwhile, and running it before that
    /// child execs fails with ETXTBSY ("Text file busy").
    fn write_exe(path: &Path, body: &str) {
        let mut c = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        assert!(c.wait().unwrap().success());
    }

    fn propel(path: &Path) -> Command {
        let mut c = Command::cargo_bin("propel").unwrap();
        c.env("PATH", format!("{}:/usr/bin:/bin", path.display()))
            .env_remove("PROPEL_HOST");
        c
    }

    const REPORT: &str = r#"#!/bin/sh
for a in "$@"; do echo "arg=$a"; done
echo "bin=$PROPEL_BIN host=${PROPEL_HOST-unset} json=${PROPEL_JSON-unset} v=${PROPEL_VERBOSE-unset}"
read -r line; echo "stdin=$line"
echo "to stderr" >&2
exit 42
"#;

    #[test]
    fn a_plugin_gets_argv_env_and_stdio_and_its_exit_code_is_propels() {
        let d = tempfile::tempdir().unwrap();
        write_exe(&d.path().join("propel-dev"), REPORT);
        let out = propel(d.path())
            .env("PROPEL_JSON", "stale")
            .args(["--host", "http://127.0.0.1:7171", "-v", "new"])
            .args(["my plugin", "--help", "--json", "", "$HOME"])
            .write_stdin("hello\n")
            .output()
            .unwrap();
        let bin = assert_cmd::cargo::cargo_bin("propel");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!(
                "arg=create\narg=my plugin\narg=--help\narg=--json\narg=\narg=$HOME\n\
                 bin={} host=http://127.0.0.1:7171 json=unset v=1\nstdin=hello\n",
                bin.display()
            )
        );
        assert_eq!(String::from_utf8(out.stderr).unwrap(), "to stderr\n");
        assert_eq!(out.status.code(), Some(42));
    }

    #[test]
    fn a_plugin_killed_by_a_signal_dies_of_it() {
        let d = tempfile::tempdir().unwrap();
        write_exe(&d.path().join("propel-foo"), "#!/bin/sh\nkill -TERM $$\n");
        let out = propel(d.path()).arg("foo").output().unwrap();
        assert_eq!((out.status.signal(), out.status.code()), (Some(15), None));
    }

    /// Ctrl-C and a supervisor's signals reach the plugin alone, with no `propel` in between to
    /// die first: it is the process that was started.
    #[test]
    fn a_plugin_runs_in_propels_own_process() {
        let d = tempfile::tempdir().unwrap();
        write_exe(&d.path().join("propel-foo"), "#!/bin/sh\necho $$\n");
        let c = std::process::Command::new(assert_cmd::cargo::cargo_bin("propel"))
            .env("PATH", d.path())
            .arg("foo")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = c.id();
        let out = c.wait_with_output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), pid.to_string());
    }

    #[test]
    fn a_plugin_beside_propel_runs_before_one_on_path() {
        let d = tempfile::tempdir().unwrap();
        let (bin, path) = (d.path().join("bin"), d.path().join("path"));
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(&path).unwrap();
        // Copied by a child process too, for the same ETXTBSY.
        let copied = std::process::Command::new("cp")
            .arg(assert_cmd::cargo::cargo_bin("propel"))
            .arg(&bin)
            .status()
            .unwrap();
        assert!(copied.success());
        write_exe(&path.join("propel-dev"), "#!/bin/sh\necho path $1\n");
        let dev = || {
            let mut c = Command::new(bin.join("propel"));
            c.env("PATH", &path).arg("dev");
            c
        };
        dev().assert().success().stdout("path dev\n");
        write_exe(&bin.join("propel-dev"), "#!/bin/sh\necho beside $1\n");
        dev().assert().success().stdout("beside dev\n");
    }

    #[test]
    fn a_plugin_that_cannot_start_is_propels_error() {
        let d = tempfile::tempdir().unwrap();
        write_exe(&d.path().join("propel-foo"), "#!/nonexistent/interpreter\n");
        propel(d.path())
            .arg("foo")
            .assert()
            .code(8)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::starts_with("error[env_unsupported]: can't run "))
            .stderr(predicate::str::contains("propel-foo: "));
    }
}

/// A batch file is a plugin on Windows, and its exit code passes through whole.
#[cfg(windows)]
#[test]
fn a_batch_plugin_gets_argv_and_env_and_its_exit_code_is_propels() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("propel-dev.cmd"),
        "@echo off\r\necho %1 %2 %PROPEL_HOST%\r\nexit 4242\r\n",
    )
    .unwrap();
    let mut path = vec![d.path().to_path_buf()];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    Command::cargo_bin("propel")
        .unwrap()
        .env("PATH", std::env::join_paths(path).unwrap())
        .args(["--host", "http://127.0.0.1:7171", "new", "my-plugin"])
        .assert()
        .code(4242)
        .stdout(predicate::str::contains("create my-plugin http://127.0.0.1:7171"));
}

#[cfg(windows)]
#[test]
fn a_plugin_that_cannot_start_is_propels_error_on_windows() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("propel-foo.exe"), "not a valid PE image").unwrap();
    Command::cargo_bin("propel")
        .unwrap()
        .env("PATH", d.path())
        .arg("foo")
        .assert()
        .code(8)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::starts_with("error[env_unsupported]: can't run "))
        .stderr(predicate::str::contains("propel-foo.exe: "));
}
