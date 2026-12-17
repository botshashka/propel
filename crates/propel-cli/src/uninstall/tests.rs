//! `propel uninstall`: on Linux against a temp sysroot, a scripted systemd and the fake daemon on
//! its socket; on macOS against a fake `limactl` whose VM runs the fake daemon.

use crate::ctx::Ctx;
use crate::testkit::{Daemon, FakeLima, Run, bridge, lima_socket, run_ctx};
use propel_core::Result;
use propel_core::setup::{LIB_DIR, Runner, SERVICE_PATH, SOCKET_PATH, SystemPaths, UDEV_RULE_PATH};
use propel_proto::ErrorCode;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A systemd whose `propel.service` is `active` or not, recording every command.
#[derive(Clone, Default)]
struct Systemd {
    active: bool,
    log: Arc<Mutex<Vec<String>>>,
}

impl Systemd {
    fn lines(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl Runner for Systemd {
    fn run(&self, argv: &[&str]) -> Result<()> {
        let line = argv.join(" ");
        self.log.lock().unwrap().push(line.clone());
        if line.contains("is-active") && !self.active {
            return Err(propel_core::PropelError::Internal(format!("{line} failed")));
        }
        Ok(())
    }
}

/// What a CI setup from a user's binary leaves in `sys`: the units, the udev rule and the
/// root-owned copy the unit runs.
fn install(sys: &SystemPaths, home: &Path) {
    let exe = home.join("bin/propel");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, "propel").unwrap();
    std::fs::create_dir_all(sys.path("etc")).unwrap();
    std::fs::write(sys.path("etc/group"), "propel:x:990:\n").unwrap();
    propel_core::setup::integrate(
        sys,
        &Systemd::default(),
        &propel_core::setup::IntegrateOptions {
            ci: true,
            exe,
            member: None,
            force_gvisor: false,
        },
    )
    .unwrap();
}

/// Root on a Linux host with propel set up, its daemon `d` (`active` or not).
fn root_ctx(d: &Daemon, sd: &Systemd) -> Ctx {
    let ctx = Ctx {
        is_root: true,
        runner: Box::new(sd.clone()),
        ..d.ctx()
    };
    if !ctx.system.path(SERVICE_PATH).exists() {
        install(&ctx.system, d.path());
    }
    ctx
}

fn uninstall(ctx: impl FnOnce() -> Result<Ctx>, args: &[&str]) -> Run {
    let mut a = vec!["uninstall"];
    a.extend_from_slice(args);
    run_ctx(ctx, &a)
}

#[test]
fn linux_needs_root() {
    let dir = tempfile::tempdir().unwrap();
    let r = uninstall(
        || Ok(Ctx::for_tests(dir.path())),
        &["--json", "--force", "--purge"],
    );
    assert_eq!(r.code, 8, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::EnvUnsupported);
    assert_eq!(
        e.details.unwrap()["remedy"],
        "sudo propel uninstall --force --purge"
    );
    let r = uninstall(|| Ok(Ctx::for_tests(dir.path())), &[]);
    assert!(r.err.contains("sudo propel uninstall\n"), "{}", r.err);
}

#[test]
fn linux_removes_the_units_and_files_and_keeps_the_data() {
    let d = Daemon::start();
    let sd = Systemd::default();
    let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["schema"], "propel.uninstall/v1");
    assert_eq!(v["vm"], Value::Null);
    assert_eq!(v["units"], json!(["propel.socket", "propel.service"]));
    assert_eq!(v["purged"], json!([]));
    let removed: Vec<&str> = v["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    for want in [
        "/etc/systemd/system/propel.service",
        "/etc/systemd/system/propel.socket",
        "/etc/udev/rules.d/99-propel-kvm.rules",
        "/usr/local/lib/propel/propel",
    ] {
        assert!(removed.contains(&want), "{want}: {removed:?}");
    }
    let ctx = d.ctx();
    for rel in [SERVICE_PATH, SOCKET_PATH, UDEV_RULE_PATH, LIB_DIR] {
        assert!(!ctx.system.path(rel).exists(), "{rel}");
    }
    assert!(ctx.propel_home.exists() && ctx.run_dir.exists(), "no --purge");
    // The inactive service was never woken to ask whether it is busy.
    assert!(d.calls().is_empty(), "{:?}", d.calls());
    assert_eq!(
        sd.lines()[..2],
        [
            "systemctl is-active --quiet propel.service",
            "systemctl disable --now propel.socket propel.service"
        ]
    );

    // Again: nothing left to remove.
    let r = uninstall(|| Ok(root_ctx_bare(&d, &sd)), &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "Nothing to remove: propel isn't set up here.\n\
         Kept the daemon's data (snapshots, images, volumes): `propel uninstall --purge` removes it.\n"
    );
}

/// Root on host `d` without installing anything.
fn root_ctx_bare(d: &Daemon, sd: &Systemd) -> Ctx {
    Ctx {
        is_root: true,
        runner: Box::new(sd.clone()),
        ..d.ctx()
    }
}

#[test]
fn linux_refuses_a_busy_daemon_unless_forced() {
    let d = Daemon::start();
    d.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let sd = Systemd {
        active: true,
        ..Systemd::default()
    };
    let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::InUse);
    assert!(
        e.message
            .contains("runs 1 instance(s) and 0 build(s) (ins_01JQ8000000000000000000001)"),
        "{}",
        e.message
    );
    assert_eq!(e.details.unwrap()["hint"], "sudo propel uninstall --force");
    assert!(d.ctx().system.path(SERVICE_PATH).exists(), "nothing removed");
    assert!(!sd.lines().iter().any(|l| l.contains("disable")));

    // Forced: not even asked.
    let n = d.calls().len();
    let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(d.calls().len(), n);
    assert!(
        r.out
            .starts_with("Stopped and disabled propel.socket, propel.service.\n  removed /etc/systemd/system/propel.service\n"),
        "{}",
        r.out
    );
    assert!(!d.ctx().system.path(SERVICE_PATH).exists());
}

#[test]
fn linux_an_idle_running_daemon_is_uninstalled_and_purge_removes_its_data() {
    let d = Daemon::start();
    let sd = Systemd {
        active: true,
        ..Systemd::default()
    };
    let ctx = d.ctx();
    std::fs::create_dir_all(ctx.propel_home.join("snapshots")).unwrap();
    let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json()["purged"],
        json!([ctx.propel_home.to_str().unwrap(), ctx.run_dir.to_str().unwrap()])
    );
    assert!(!ctx.propel_home.exists() && !ctx.run_dir.exists());
    let r = uninstall(|| Ok(root_ctx_bare(&d, &sd)), &["--purge", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "Nothing to remove: propel isn't set up here.\n");
}

#[test]
fn linux_a_daemon_that_cant_be_asked_is_reported() {
    // No unit, no session daemon to start, no socket: the probe's own error, before anything
    // is removed; `--force` doesn't ask.
    let dir = tempfile::tempdir().unwrap();
    let ctx = || {
        Ok(Ctx {
            is_root: true,
            runner: Box::new(Systemd::default()),
            ..Ctx::for_tests(dir.path())
        })
    };
    let r = uninstall(ctx, &["--json"]);
    assert_eq!(r.code, 3, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::DaemonUnreachable);
    assert_eq!(uninstall(ctx, &["--json", "--force"]).code, 0);
}

// ---- macOS: the Lima bridge ----

struct Mac {
    dir: tempfile::TempDir,
    lima: Arc<FakeLima>,
    b: crate::lima::Bridge,
}

impl Mac {
    fn new(lima: impl FnOnce(&Path) -> Arc<FakeLima>) -> Mac {
        let dir = tempfile::tempdir().unwrap();
        let lima = lima(&lima_socket(dir.path()));
        let b = bridge(dir.path(), lima.clone(), "b1");
        // What setup left: the mirrored token, the bridge's lock and Lima's own state.
        std::fs::write(dir.path().join("api-token"), "t\n").unwrap();
        std::fs::create_dir_all(b.lima_home.join("_config")).unwrap();
        drop(crate::bridge::VmBridge::lock(&b).unwrap());
        Mac { dir, lima, b }
    }

    fn run(&self, args: &[&str]) -> Run {
        uninstall(
            || {
                Ok(Ctx {
                    bridge: Some(Arc::new(self.b.clone())),
                    ..Ctx::for_tests(self.dir.path())
                })
            },
            args,
        )
    }

    fn token(&self) -> PathBuf {
        self.dir.path().join("api-token")
    }
}

#[test]
fn bridged_deletes_the_vm_token_and_lock() {
    let m = Mac::new(|s| FakeLima::running(s, "b1"));
    let r = m.run(&["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let lock = crate::bridge::VmBridge::lock_path(&m.b);
    assert_eq!(
        r.json(),
        json!({
            "schema": "propel.uninstall/v1",
            "vm": {"name": "propel-vm", "deleted": true},
            "units": [],
            "removed": [m.token().to_str().unwrap(), lock.to_str().unwrap()],
            "purged": [],
        })
    );
    assert!(r.err.contains("Deleting propel-vm…"), "{}", r.err);
    assert!(m.lima.calls().contains(&"delete --force propel-vm".to_owned()));
    assert!(!m.token().exists() && !lock.exists());
    assert!(m.b.lima_home.join("_config").exists(), "no --purge");

    // Again: no VM, nothing to remove, still a success.
    let r = m.run(&[]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "propel-vm doesn't exist; nothing to delete.\n");
}

#[test]
fn bridged_refuses_a_busy_vm_unless_forced() {
    let m = Mac::new(|s| FakeLima::running(s, "b1"));
    m.lima.fake.state().prepares_in_flight = 1;
    let r = m.run(&["--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::InUse);
    assert!(
        e.message
            .starts_with("propel-vm runs 0 instance(s) and 1 build(s); uninstalling ends them"),
        "{}",
        e.message
    );
    assert!(!m.lima.calls().iter().any(|c| c.starts_with("delete")));
    assert!(m.token().exists());
    let r = m.run(&["--purge"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(
        r.err.contains("hint:  propel uninstall --force --purge"),
        "{}",
        r.err
    );

    let r = m.run(&["--force", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .starts_with("Deleted propel-vm with everything in it.\n  removed "),
        "{}",
        r.out
    );
    assert!(
        r.out
            .contains(&format!("  purged  {}\n", m.b.lima_home.display())),
        "{}",
        r.out
    );
    assert!(!m.b.lima_home.exists() && !m.token().exists());
}

#[test]
fn bridged_a_sleeping_vm_is_deleted_without_asking_its_daemon() {
    let m = Mac::new(|s| FakeLima::running(s, "b1"));
    m.lima.fake.state().prepares_in_flight = 1;
    m.lima.halt();
    m.lima.st().running = false;
    let r = m.run(&["--json", "-q"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["vm"]["deleted"], true);
    assert_eq!(m.run(&["-q"]).out, "");
}

#[test]
fn bridged_a_failed_delete_keeps_the_token() {
    let m = Mac::new(|s| FakeLima::running(s, "b1"));
    m.lima.st().fail.push((
        "delete",
        propel_core::PropelError::Internal("limactl delete failed".into()),
    ));
    let r = m.run(&["--json"]);
    assert_eq!(r.code, 1, "{}", r.err);
    assert!(m.token().exists());
}
