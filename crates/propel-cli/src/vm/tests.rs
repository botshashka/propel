//! `propel-engine vm …`, macOS `doctor`/`setup`, and daemon commands through the bridge: the whole
//! CLI against a fake `limactl` whose VM runs a fake daemon on the bridge's socket.

use crate::bridge::VmBridge;
use crate::ctx::{Ctx, HostSnapshot};
use crate::lima::{Bridge, Payload, VM};
use crate::testkit::{FakeLima, PAYLOAD, Run, bridge, lima_socket, run_ctx};
use propel_core::PropelError;
use propel_core::macos::MacFacts;
use propel_proto::ErrorCode;
use std::path::Path;
use std::sync::Arc;

struct Mac {
    dir: tempfile::TempDir,
    lima: Arc<FakeLima>,
    b: Bridge,
    probe: Option<HostSnapshot>,
}

impl Mac {
    /// A Mac whose `propel-vm` doesn't exist yet.
    fn absent() -> Mac {
        let dir = tempfile::tempdir().unwrap();
        let lima = FakeLima::new(&lima_socket(dir.path()));
        Mac::with(dir, lima)
    }

    /// A Mac whose `propel-vm` runs a daemon of `build` (this client is `b1`).
    fn running(build: &str) -> Mac {
        let dir = tempfile::tempdir().unwrap();
        let lima = FakeLima::running(&lima_socket(dir.path()), build);
        Mac::with(dir, lima)
    }

    fn with(dir: tempfile::TempDir, lima: Arc<FakeLima>) -> Mac {
        lima.st().installs_build = Some("b1".into());
        let b = bridge(dir.path(), lima.clone(), "b1");
        Mac {
            dir,
            lima,
            b,
            probe: None,
        }
    }

    fn stopped(self) -> Mac {
        self.lima.halt();
        self.lima.st().running = false;
        self
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            bridge: Some(Arc::new(self.b.clone())),
            fake_probe: self.probe.clone(),
            ..Ctx::for_tests(self.dir.path())
        }
    }

    fn run(&self, args: &[&str]) -> Run {
        run_ctx(|| Ok(self.ctx()), args)
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }
}

fn mac_facts(chip: &str, lima: Option<&str>) -> HostSnapshot {
    HostSnapshot::Macos(MacFacts {
        chip: Some(chip.into()),
        macos_version: Some("15.3".into()),
        limactl: lima.map(str::to_owned),
        perf_cores: Some(4),
        memory_bytes: Some(16 << 30),
    })
}

// ---- vm status / start / stop ----

#[test]
fn status_json_and_human() {
    let m = Mac::running("b1");
    let r = m.run(&["vm", "status", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["name"], "propel-vm");
    assert_eq!(v["status"], "running");
    assert_eq!(
        (
            v["cpus"].as_u64(),
            v["memory_gib"].as_u64(),
            v["disk_gib"].as_u64()
        ),
        (Some(8), Some(11), Some(60))
    );
    assert_eq!(v["daemon"]["build_id"], "b1");
    assert_eq!(v["daemon"]["current"], true);
    assert_eq!(v["socket"], m.b.socket.to_str().unwrap());
    assert_eq!(v.get("daemon_error"), None);
    let r = m.run(&["vm", "status"]);
    assert!(
        r.out.starts_with(
            "propel-vm  running  ·  8 CPUs, 11 GiB memory, 60 GiB disk\n  daemon  propel-engine "
        ),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("(build b1), 0 instance(s), 0 build(s) running"),
        "{}",
        r.out
    );
    assert_eq!(m.run(&["vm", "status", "-q"]).out, "");

    let m = Mac::running("old");
    assert!(
        m.run(&["vm", "status"])
            .out
            .contains("(build old, not this build's)")
    );
    let m = Mac::absent();
    let r = m.run(&["vm", "status"]);
    assert_eq!(
        r.out,
        "propel-vm is not set up: `propel-engine setup` creates it.\n"
    );
    let m = Mac::running("b1").stopped();
    let r = m.run(&["vm", "status"]);
    assert!(
        r.out.contains("propel-vm  stopped") && r.out.contains("daemon  starts with the VM"),
        "{}",
        r.out
    );
    m.lima.st().running = true;
    assert!(m.run(&["vm", "status"]).out.contains("daemon  not answering: "));
}

#[test]
fn start_starts_and_upgrades_and_needs_setup() {
    let m = Mac::running("old").stopped();
    let r = m.run(&["vm", "start", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["daemon"]["build_id"], "b1");
    assert!(
        r.err.contains("Starting propel-vm") && r.err.contains("Upgrading"),
        "{}",
        r.err
    );
    let r = Mac::absent().run(&["vm", "start", "--json"]);
    assert_eq!(r.code, 3);
    assert!(r.error().error.message.contains("propel-engine setup"));
}

#[test]
fn stop_guards_running_instances() {
    let m = Mac::running("b1");
    m.lima.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let r = m.run(&["vm", "stop"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err
            .contains("runs 1 instance(s) and 0 build(s) (ins_01JQ8000000000000000000001)")
            && r.err.contains("propel-engine vm stop --force"),
        "{}",
        r.err
    );
    assert!(!m.lima.calls().contains(&"stop propel-vm".to_owned()));
    let r = m.run(&["vm", "stop", "--force", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["status"], "stopped");
    assert!(r.err.contains("Stopping propel-vm"));
    // Stopped already: nothing to do. Absent: not found.
    let n = m.lima.calls().len();
    assert_eq!(m.run(&["vm", "stop"]).code, 0);
    assert!(!m.lima.calls()[n..].iter().any(|c| c.starts_with("stop")));
    assert_eq!(Mac::absent().run(&["vm", "stop"]).code, 5);
    // A build in flight with no instance list to show.
    let m = Mac::running("b1");
    m.lima.fake.state().prepares_in_flight = 1;
    let r = m.run(&["vm", "stop"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(r.err.contains("runs 0 instance(s) and 1 build(s);"), "{}", r.err);
    // A disk tier still being written: stopping the VM would lose the hot tier it reads.
    let m = Mac::running("b1");
    m.lima.fake.state().disk_tiers_pending = 2;
    let r = m.run(&["vm", "stop"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(
        r.err
            .contains("runs 0 instance(s) and 0 build(s), writing 2 disk tier(s);"),
        "{}",
        r.err
    );
    let r = m.run(&["vm", "config", "--memory", "8"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(r.err.contains("writing 2 disk tier(s)"), "{}", r.err);
    assert!(!m.lima.calls().iter().any(|c| c.starts_with("stop")));
    m.lima.fake.state().disk_tiers_pending = 0;
    // A push still pending: stopping would cut it short (it resumes only with
    // --remote-push-hibernate).
    m.lima.fake.state().pushes_pending = 1;
    let r = m.run(&["vm", "stop"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(
        r.err
            .contains("runs 0 instance(s) and 0 build(s), pushing 1 snapshot(s);"),
        "{}",
        r.err
    );
    m.lima.fake.state().pushes_pending = 0;
    assert_eq!(m.run(&["vm", "stop"]).code, 0);
}

#[test]
fn commands_that_change_the_vm_wait_for_the_bridge_lock() {
    let m = Mac::running("b1");
    let held = m.b.lock().unwrap();
    std::thread::scope(|s| {
        // `status` reads only; it never waits.
        assert_eq!(m.run(&["vm", "status"]).code, 0);
        let stop = s.spawn(|| m.run(&["vm", "stop", "--force"]));
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(!stop.is_finished());
        assert!(!m.lima.calls().contains(&"stop propel-vm".to_owned()));
        drop(held);
        let r = stop.join().unwrap();
        assert_eq!(r.code, 0, "{}", r.err);
    });
    assert!(m.lima.calls().contains(&"stop propel-vm".to_owned()));
    // A shell session doesn't keep it: another command runs meanwhile (the fake attaches
    // instantly, so this checks the lock is free again afterwards).
    assert_eq!(m.run(&["vm", "shell"]).code, 0);
    drop(m.b.lock().unwrap());
}

// ---- shell / destroy / config / upgrade ----

#[test]
fn shell_attaches_and_passes_its_status() {
    let m = Mac::running("b1").stopped();
    let r = m.run(&["vm", "shell"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        m.lima.calls()[1..],
        ["start --tty=false propel-vm", "shell --workdir / propel-vm"]
    );
    m.lima.st().attach_status = 3;
    let r = m.run(&["vm", "shell", "--", "uname", "-a"]);
    assert_eq!(
        (r.code, r.err.as_str()),
        (3, ""),
        "the shell's own status, no error line"
    );
    m.lima.st().attach_status = 300;
    assert_eq!(m.run(&["vm", "shell"]).code, 1, "out of range: 1");
    m.lima.st().attach_status = -9;
    assert_eq!(m.run(&["vm", "shell"]).code, 1, "a signal: 1");
    m.lima.st().attach_status = 0;
    assert_eq!(m.run(&["vm", "shell"]).code, 0);
    assert_eq!(Mac::absent().run(&["vm", "shell"]).code, 5);
}

#[test]
fn destroy_needs_force_and_cleans_up() {
    let m = Mac::running("b1");
    let r = m.run(&["vm", "destroy"]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("propel-engine vm destroy --force"), "{}", r.err);
    for f in ["api-token", "bin/propel-linux-aarch64", "lima/propel-vm.yaml"] {
        let p = m.home().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
    }
    let r = m.run(&["vm", "destroy", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "Deleted propel-vm. `propel-engine setup` creates it again.\n"
    );
    assert!(m.lima.calls().contains(&"delete --force propel-vm".to_owned()));
    for f in ["api-token", "bin/propel-linux-aarch64", "lima/propel-vm.yaml"] {
        assert!(!m.home().join(f).exists(), "{f}");
    }
    let r = m.run(&["vm", "destroy", "--force", "--json"]);
    assert_eq!(
        r.json(),
        serde_json::json!({"name": "propel-vm", "deleted": false})
    );
    assert_eq!(
        m.run(&["vm", "destroy", "--force"]).out,
        "propel-vm doesn't exist; nothing to delete.\n"
    );
    assert_eq!(m.run(&["vm", "destroy", "--force", "-q"]).out, "");
    // A file that can't be removed (a directory in its place).
    std::fs::create_dir_all(m.home().join("api-token/x")).unwrap();
    assert_eq!(m.run(&["vm", "destroy", "--force"]).code, 1);
}

#[test]
fn config_changes_the_shape_of_an_idle_vm() {
    let m = Mac::running("b1");
    // No flags: show.
    let r = m.run(&["vm", "config", "--json"]);
    assert_eq!(r.code, 0);
    assert_eq!(r.json()["cpus"], 8);
    let changed = |m: &Mac| {
        m.lima
            .calls()
            .iter()
            .any(|c| c.starts_with("stop") || c.starts_with("edit"))
    };
    // Running with an instance: refused, nothing stopped.
    m.lima.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let r = m.run(&["vm", "config", "--cpus", "4"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err.contains("runs 1 instance(s)") && r.err.contains("propel-engine kill --all"),
        "{}",
        r.err
    );
    assert!(!changed(&m));
    // Running and idle: stopped, then edited; the next command starts it again.
    m.lima.fake.state().instances.clear();
    let r = m.run(&["vm", "config", "--memory", "11GiB", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["status"], "stopped");
    assert!(
        r.err.contains("Stopping propel-vm to reconfigure it")
            && r.err.contains("it starts again with the next command"),
        "{}",
        r.err
    );
    let calls = m.lima.calls();
    let at = |c: &str| calls.iter().position(|x| x == c).unwrap();
    assert!(at("stop propel-vm") < at("edit --tty=false propel-vm --memory 11"));
    // Stopped: edited as is.
    let r = m.run(&["vm", "config", "--disk", "40"]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("disks only grow"), "{}", r.err);
    let r = m.run(&["vm", "config", "--cpus", "4", "--disk", "80g"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        m.lima
            .calls()
            .contains(&"edit --tty=false propel-vm --cpus 4 --disk 80".to_owned())
    );
    let r = m.run(&["vm", "config", "--memory", "6"]);
    assert_eq!(r.code, 0);
    assert!(
        m.lima
            .calls()
            .contains(&"edit --tty=false propel-vm --memory 6".to_owned())
    );
    // Clap bounds and spellings.
    for bad in [
        &["vm", "config", "--memory", "2"][..],
        &["vm", "config", "--memory", "2GiB"],
        &["vm", "config", "--memory", "lots"],
        &["vm", "config", "--disk", "10"],
        &["vm", "config", "--cpus", "0"],
        &["vm", "config", "--idle-timeout", "30s"],
        &["vm", "config", "--idle-timeout", "soon"],
    ] {
        assert_eq!(m.run(bad).code, 2, "{bad:?}");
    }
    assert_eq!(Mac::absent().run(&["vm", "config"]).code, 5);
}

#[test]
fn gib_values_take_a_unit_or_none() {
    use crate::cli::parse_gib;
    for (s, n) in [("11", 11), ("11GiB", 11), ("11gib", 11), ("11G", 11), (" 8g ", 8)] {
        assert_eq!(parse_gib(s, 4, 1024), Ok(n), "{s}");
    }
    assert!(
        parse_gib("3", 4, 1024)
            .unwrap_err()
            .contains("must be 4–1024 GiB")
    );
    assert!(parse_gib("11MB", 4, 1024).unwrap_err().contains("expected GiB"));
    assert!(parse_gib("", 4, 1024).is_err());
}

#[test]
fn config_sets_the_idle_timeout_inside_the_vm() {
    use crate::lima::{IdleTimeout, idle_script};
    let shell = |t: IdleTimeout| format!("shell --workdir / propel-vm sudo sh -c {}", idle_script(t));
    let m = Mac::running("b1");
    let r = m.run(&["vm", "config", "--idle-timeout", "15m"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.err.contains("Setting propel-vm to power off after 15m unused"),
        "{}",
        r.err
    );
    let fifteen = "15m".parse().unwrap();
    assert!(m.lima.calls().contains(&shell(fifteen)), "{:?}", m.lima.calls());
    assert_eq!(m.lima.ssh_calls(), 1);
    let r = m.run(&["vm", "config", "--idle-timeout", "off", "-q"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert!(m.lima.calls().contains(&shell(IdleTimeout::Off)));
    let r = m.run(&["vm", "config", "--idle-timeout", "0"]);
    assert!(r.err.contains("idle timeout off"), "{}", r.err);
    // Busy: refused, as the daemon's restart would end what runs.
    m.lima.fake.state().prepares_in_flight = 1;
    let r = m.run(&["vm", "config", "--idle-timeout", "2h"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err.contains("runs 0 instance(s) and 1 build(s)") && r.err.contains("restarts its daemon"),
        "{}",
        r.err
    );
    m.lima.fake.state().prepares_in_flight = 0;
    let n = m.lima.ssh_calls();
    // Stopped, with a new shape too: edited first, then started for the timeout.
    let m = m.stopped();
    let r = m.run(&["vm", "config", "--cpus", "6", "--idle-timeout", "2h", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["status"], "running");
    let calls = m.lima.calls();
    let at = |c: &str| calls.iter().position(|x| x == c).unwrap();
    let two_hours = shell("2h".parse().unwrap());
    assert!(at("edit --tty=false propel-vm --cpus 6") < at("start --tty=false propel-vm"));
    assert!(at("start --tty=false propel-vm") < at(&two_hours));
    assert_eq!(m.lima.ssh_calls(), n + 1);
}

#[test]
fn config_upgrades_a_daemon_of_another_build_before_the_idle_timeout() {
    use crate::lima::idle_script;
    // The drop-in names this build's binary (`propel-engine`), which an older VM may lack: its
    // idle daemon is upgraded before the drop-in is written and the daemon restarted.
    let m = Mac::running("old");
    let r = m.run(&["vm", "config", "--idle-timeout", "2h"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("build old → b1"), "{}", r.err);
    assert_eq!(m.lima.fake.state().build_id.as_deref(), Some("b1"));
    let calls = m.lima.calls();
    let idle = format!(
        "shell --workdir / propel-vm sudo sh -c {}",
        idle_script("2h".parse().unwrap())
    );
    let at = calls.iter().position(|c| *c == idle).expect("idle script ran");
    assert!(
        calls[..at]
            .iter()
            .any(|c| c.contains("propel-engine --quiet setup")),
        "{calls:?}"
    );
    // Busy: refused as for any daemon command, nothing written.
    let m = Mac::running("old");
    m.lima.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let n = m.lima.ssh_calls();
    let r = m.run(&["vm", "config", "--idle-timeout", "2h", "--json"]);
    assert_eq!(r.code, 3, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::VersionMismatch);
    assert_eq!(m.lima.ssh_calls(), n);
}

#[test]
fn upgrade_current_idle_busy_and_forced() {
    let m = Mac::running("b1");
    let r = m.run(&["vm", "upgrade"]);
    assert_eq!(r.code, 0);
    assert!(r.err.contains("already runs build b1"), "{}", r.err);
    assert_eq!(m.lima.ssh_calls(), 0);

    let m = Mac::running("old");
    m.lima.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let r = m.run(&["vm", "upgrade", "--json"]);
    assert_eq!(r.code, 3);
    assert!(
        r.error()
            .error
            .message
            .contains("propel-engine vm upgrade --force")
    );
    let r = m.run(&["vm", "upgrade", "--force", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["daemon"]["build_id"], "b1");
    assert!(r.err.contains("build old → b1"), "{}", r.err);

    let mut m = Mac::running("old");
    m.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    assert_eq!(m.run(&["vm", "upgrade"]).code, 8);
}

/// The 6 GiB M3 upgrade that crash-looped `propel.service` into `start-limit-hit`: a plain
/// `vm upgrade` reports it within seconds (systemd's view and the log), and `--force` repairs it
/// at once — no 120 s health poll, a stopped VM started first.
#[test]
fn upgrade_force_repairs_a_dead_daemon_without_waiting() {
    let journal = [
        "propel-engine serve: only 1111 2 MiB pages could be freed of the 2112 one snapshot + one instance need",
        "propel.service: Start request repeated too quickly.",
    ];
    let mut m = Mac::running("old");
    m.b.timing.ready = std::time::Duration::from_secs(120);
    m.lima.crash(&journal);
    let t = std::time::Instant::now();
    let r = m.run(&["vm", "upgrade", "--json"]);
    assert!(
        t.elapsed() < std::time::Duration::from_secs(30),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(r.error().error.code, ErrorCode::DaemonUnreachable, "{}", r.err);
    let msg = r.error().error.message;
    assert!(
        msg.contains("propel.socket failed (service-start-limit-hit)"),
        "{msg}"
    );
    assert!(msg.contains("only 1111 2 MiB pages"), "{msg}");
    assert!(msg.contains("propel-engine vm upgrade --force"), "{msg}");
    // Any other command says the same, as fast.
    let t = std::time::Instant::now();
    let r = m.run(&["spawn", "x"]);
    assert!(t.elapsed() < std::time::Duration::from_secs(30));
    assert!(r.err.contains("start-limit-hit"), "{}", r.err);

    let t = std::time::Instant::now();
    let r = m.run(&["vm", "upgrade", "--force", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        t.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(r.json()["daemon"]["build_id"], "b1");
    assert!(
        r.err
            .contains("Reinstalling the propel daemon in propel-vm (build b1)…"),
        "{}",
        r.err
    );
    assert!(
        r.err.contains("✓ The daemon in propel-vm runs build b1"),
        "{}",
        r.err
    );
    assert!(!m.lima.st().crashed);
    // Repaired: the next command just works.
    assert_eq!(m.run(&["ls"]).code, 0);
    // Current: `--force` has nothing to do.
    let n = m.lima.ssh_calls();
    let r = m.run(&["vm", "upgrade", "--force"]);
    assert!(r.err.contains("already runs build b1"), "{}", r.err);
    assert_eq!(m.lima.ssh_calls(), n);

    // A stopped VM whose daemon dies at every boot: started, then reinstalled right away.
    let mut m = Mac::running("old").stopped();
    m.b.timing.ready = std::time::Duration::from_secs(120);
    m.lima.crash(&journal);
    let t = std::time::Instant::now();
    let r = m.run(&["vm", "upgrade", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        t.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        t.elapsed()
    );
    assert!(r.err.contains("Starting propel-vm…"), "{}", r.err);
    let calls = m.lima.calls();
    let at = |c: &str| calls.iter().position(|x| x.starts_with(c)).unwrap();
    assert!(at("start --tty=false propel-vm") < at("copy "));
    assert!(at("copy ") < at("shell --workdir / propel-vm sudo sh -c set -e; install"));
    // An absent VM can't be repaired: setup creates it.
    let r = Mac::absent().run(&["vm", "upgrade", "--force", "--json"]);
    assert_eq!(r.error().error.code, ErrorCode::NotFound, "{}", r.err);
    assert!(r.err.contains("propel-engine setup"), "{}", r.err);
}

/// `vm` messages on a live spinner: phases (`…`) get a timer, the rest is printed above it.
#[test]
fn vm_progress_on_a_live_spinner() {
    let (buf, mut sp) = live_spinner();
    crate::vm::progress(&mut sp, &crate::lima::upgrading(Some("a"), "b1"));
    assert_eq!(
        sp.phase(),
        Some("Upgrading the propel daemon in propel-vm (build a → b1)")
    );
    std::thread::sleep(std::time::Duration::from_millis(30));
    crate::vm::progress(&mut sp, "✓ The daemon in propel-vm runs build b1");
    assert_eq!(sp.phase(), None);
    crate::vm::progress(&mut sp, "Starting propel-vm…");
    crate::vm::progress(&mut sp, "The daemon in propel-vm already runs build b1.");
    assert_eq!(sp.phase(), None, "an informational line ends the phase");
    sp.clear();
    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("Upgrading the propel daemon in propel-vm (build a → b1)"),
        "{text}"
    );
    assert!(text.contains("The daemon in propel-vm runs build b1"), "{text}");
    assert!(text.contains("already runs build b1."), "{text}");
}

/// A terminal's stderr (and stdout, the same terminal) in a test.
#[derive(Clone, Default)]
struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buf {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn live_term() -> crate::ui::Term {
    crate::ui::Term {
        live_err: true,
        ..crate::ui::Term::plain()
    }
}

/// A live spinner drawing into the returned buffer.
fn live_spinner() -> (Buf, crate::ui::Spinner<'static>) {
    let buf = Buf::default();
    let sp = crate::ui::Spinner::live(
        Box::new(buf.clone()),
        live_term(),
        std::time::Duration::from_millis(5),
        std::time::Duration::ZERO,
    );
    (buf, sp)
}

/// `vm` on a terminal: a phase that fails isn't shown as done (the error follows it), and
/// `vm destroy`'s result is printed once the spinner is gone, on a line of its own.
#[test]
fn vm_on_a_live_spinner_never_marks_a_failure_done() {
    use crate::cli::VmCmd;
    let o = crate::Out {
        ui: live_term(),
        ..crate::Out::plain(false, false, 0)
    };
    let mut m = Mac::running("old");
    m.b.timing.ready = std::time::Duration::from_secs(60);
    m.b.timing.diagnose = std::time::Duration::from_millis(50);
    m.lima.crash(&["exit 8"]);
    let (buf, mut sp) = live_spinner();
    let e = crate::vm::run_on(
        &mut sp,
        &m.b,
        &VmCmd::Upgrade { force: false },
        o,
        &mut buf.clone(),
        &mut std::io::sink(),
    )
    .unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    drop(sp);
    let text = buf.text();
    assert!(!text.contains('✓'), "{text}");

    let m = Mac::running("b1");
    let (buf, mut sp) = live_spinner();
    crate::vm::run_on(
        &mut sp,
        &m.b,
        &VmCmd::Destroy { force: true },
        o,
        &mut buf.clone(),
        &mut std::io::sink(),
    )
    .unwrap();
    drop(sp);
    let text = buf.text();
    let done = text.find("✓ Deleting propel-vm").expect(&text);
    let result = text
        .find("Deleted propel-vm. `propel-engine setup` creates it again.\n")
        .expect(&text);
    assert!(done < result, "{text}");
    // On a line of its own: after the finished phase and the cursor shown again.
    assert!(
        text[..result].trim_end_matches("\u{1b}[?25h").ends_with('\n'),
        "{text:?}"
    );
    assert!(text.ends_with("creates it again.\n"), "{text:?}");
}

#[test]
fn vm_needs_the_bridge() {
    let d = tempfile::tempdir().unwrap();
    let r = run_ctx(|| Ok(Ctx::for_tests(d.path())), &["vm", "status"]);
    assert_eq!(r.code, 8);
    assert!(
        r.err.starts_with("error[env_unsupported]: `propel-engine vm`"),
        "{}",
        r.err
    );
}

// ---- doctor and setup on macOS ----

fn check<'a>(v: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("{id}: {v}"))
}

#[test]
fn doctor_adds_the_bridge_rows() {
    let lima = Some("limactl version 2.3.1");
    let mut m = Mac::running("b1");
    m.probe = Some(mac_facts("Apple M3 Pro", lima));
    let r = m.run(&["doctor", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(check(&v, "linux_daemon")["status"], "pass");
    assert_eq!(
        check(&v, "linux_daemon")["summary"],
        "embedded (sha256 0123456789ab)"
    );
    assert_eq!(check(&v, VM)["status"], "pass");
    assert_eq!(check(&v, "daemon")["status"], "pass");
    assert_eq!(check(&v, "daemon")["summary"], "build b1, 0 instance(s)");
    let r = m.run(&["doctor"]);
    assert!(r.out.contains("Ready: this Mac can run Propel"), "{}", r.out);
    assert!(r.out.contains("✓ Lima VM"), "{}", r.out);

    // Another build: a warning with the fix.
    let mut m = Mac::running("old");
    m.probe = Some(mac_facts("Apple M3", lima));
    let v = m.run(&["doctor", "--json"]).json();
    assert_eq!(check(&v, "daemon")["status"], "warn");
    assert_eq!(check(&v, "daemon")["fix"], "propel-engine vm upgrade");

    // Stopped: fine, it starts on demand; the daemon row is skipped.
    let mut m = Mac::running("b1").stopped();
    m.probe = Some(mac_facts("Apple M3", lima));
    let v = m.run(&["doctor", "--json"]).json();
    assert!(
        check(&v, VM)["summary"]
            .as_str()
            .unwrap()
            .ends_with("(asleep: the next command starts it)")
    );
    assert_eq!(check(&v, "daemon")["status"], "skip");
    // Running with nothing answering: a failure.
    m.lima.st().running = true;
    let r = m.run(&["doctor", "--json"]);
    assert_eq!(r.code, 8);
    assert_eq!(check(&r.json(), "daemon")["status"], "fail");
    // Broken.
    m.lima.st().status = Some("Broken");
    let v = m.run(&["doctor", "--json"]).json();
    assert_eq!(check(&v, VM)["status"], "fail");
    assert_eq!(check(&v, VM)["summary"], "propel-vm is broken");

    // Not set up; a dev build without the payload.
    let mut m = Mac::absent();
    m.probe = Some(mac_facts("Apple M3", lima));
    m.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let r = m.run(&["doctor", "--json"]);
    assert_eq!(r.code, 0);
    let v = r.json();
    assert_eq!(check(&v, VM)["fix"], "propel-engine setup");
    assert_eq!(check(&v, "linux_daemon")["status"], "warn");
    assert_eq!(
        check(&v, "linux_daemon")["fix"],
        "cargo xtask dist --target aarch64-apple-darwin"
    );
    // A payload without a recorded digest (not built by build.rs).
    m.b.payload = Payload {
        bytes: b"x",
        sha256: None,
    };
    assert_eq!(
        check(&m.run(&["doctor", "--json"]).json(), "linux_daemon")["summary"],
        "embedded"
    );

    // No Lima: the bridge rows are skipped and never call limactl.
    let mut m = Mac::absent();
    m.probe = Some(mac_facts("Apple M1", None));
    let r = m.run(&["doctor", "--json"]);
    assert_eq!(r.code, 8);
    let v = r.json();
    assert_eq!(check(&v, VM)["status"], "skip");
    assert_eq!(check(&v, "daemon")["status"], "skip");
    assert!(m.lima.calls().is_empty());
    // limactl failing: the VM row says why.
    let mut m = Mac::absent();
    m.probe = Some(mac_facts("Apple M3", lima));
    m.lima
        .st()
        .fail
        .push(("list", PropelError::Internal("lima is broken".into())));
    let v = m.run(&["doctor", "--json"]).json();
    assert_eq!(check(&v, VM)["status"], "fail");
    assert!(
        check(&v, VM)["summary"]
            .as_str()
            .unwrap()
            .contains("lima is broken")
    );
}

#[test]
fn setup_on_a_mac_end_to_end() {
    let mut m = Mac::absent();
    m.probe = Some(mac_facts("Apple M3 Pro", Some("limactl version 2.3.1")));
    let r = m.run(&["setup"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .starts_with(&format!("propel-engine {} · macOS", env!("CARGO_PKG_VERSION")))
            && r.out.contains("\n\n✓ Apple silicon"),
        "{}",
        r.out
    );
    assert!(
        r.out
            .contains("✓ propel-vm  created and started (8 CPUs, 11 GiB memory, 60 GiB disk)\n"),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("✓ Daemon     build b1 installed and running\n"),
        "{}",
        r.out
    );
    assert!(
        r.out
            .contains(&format!("✓ API token  {}", m.home().join("api-token").display()))
    );
    assert!(
        r.out
            .contains("next: propel-engine init --accept-eula && propel-engine build && propel-engine spawn")
    );
    // Progress on stderr; the VM got the host's default shape (4 P-cores, 16 GiB → 6 GiB).
    assert!(
        r.err
            .contains("· Creating propel-vm (4 CPUs, 6 GiB memory, 60 GiB disk"),
        "{}",
        r.err
    );
    let r = m.run(&["setup", "--json"]);
    assert_eq!(r.code, 0);
    let v = r.json();
    assert_eq!(
        (v["created"].as_bool(), v["installed"].as_bool()),
        (Some(false), Some(false))
    );
    assert_eq!(v["platform"], "macos");
    assert_eq!(r.err, "", "--json keeps stderr clean");
    let r = m.run(&["setup", "-q"]);
    assert_eq!((r.code, r.out.as_str()), (0, ""));
    // "Already running" wording.
    let r = m.run(&["setup"]);
    assert!(r.out.contains("✓ propel-vm  already running"), "{}", r.out);
    assert!(r.out.contains("✓ Daemon     already build b1"), "{}", r.out);
    let m2 = Mac::running("b1").stopped();
    let mut m2 = m2;
    m2.probe = m.probe.clone();
    std::fs::write(m2.home().join("api-token"), "t").unwrap();
    assert!(m2.run(&["setup"]).out.contains("✓ propel-vm  started"));

    // The M3 got nested virtualization (Firecracker in the VM).
    let yaml = std::fs::read_to_string(m.home().join("lima/propel-vm.yaml")).unwrap();
    assert!(yaml.contains("\nnestedVirtualization: true\n"), "{yaml}");

    // An M2 sets up too, warned: its VM has no nested virtualization, so the daemon runs gVisor.
    let mut m = Mac::absent();
    m.probe = Some(mac_facts("Apple M2", Some("limactl version 2.3.1")));
    let r = m.run(&["setup"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains(
            "! Apple silicon  Apple M2: no nested virtualization; the Lima VM runs gVisor (unmeasured on M1/M2)"
        ),
        "{}",
        r.out
    );
    let yaml = std::fs::read_to_string(m.home().join("lima/propel-vm.yaml")).unwrap();
    assert!(yaml.contains("\nnestedVirtualization: false\n"), "{yaml}");

    // Requirements first: an old macOS never reaches limactl.
    let mut m = Mac::absent();
    m.probe = Some(HostSnapshot::Macos(MacFacts {
        macos_version: Some("14.6".into()),
        ..match mac_facts("Apple M3", Some("limactl version 2.3.1")) {
            HostSnapshot::Macos(f) => f,
            HostSnapshot::Linux(_) | HostSnapshot::Windows(_) => unreachable!(),
        }
    }));
    let r = m.run(&["setup", "--json"]);
    assert_eq!(r.code, 8);
    assert!(m.lima.calls().is_empty());
}

// ---- daemon commands through the bridge ----

#[test]
fn spawn_ls_and_reset_drop_direct_addresses_and_use_no_ssh() {
    let m = Mac::running("b1");
    let r = m.run(&["spawn", "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["ports"][0]["host"], "127.0.0.1:25600");
    assert_eq!(v["ports"][0].get("direct"), None, "{v}");
    let r = m.run(&["ls", "--json"]);
    assert_eq!(r.json()[0]["ports"][0].get("direct"), None);
    let r = m.run(&["reset", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["ports"][0].get("direct"), None);
    let r = m.run(&["spawn", "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W"]);
    assert!(r.out.starts_with("✓ lp-demo-2   127.0.0.1:"), "{}", r.out);
    // 0 SSH (and not even `limactl list`) per command once the daemon is up.
    assert!(m.lima.calls().is_empty(), "{:?}", m.lima.calls());
    // The same daemon without the bridge keeps them.
    let sock = format!("unix:{}", m.b.socket.display());
    let r = run_ctx(
        || Ok(Ctx::for_tests(m.home())),
        &["--host", &sock, "ls", "--json"],
    );
    assert_eq!(r.json()[0]["ports"][0]["direct"], "10.201.0.2:25565");
    // An explicit --host bypasses the bridge too.
    let r = m.run(&["--host", &sock, "ls", "--json"]);
    assert_eq!(r.json()[0]["ports"][0]["direct"], "10.201.0.2:25565");
}

#[test]
fn a_command_starts_a_stopped_vm_with_one_status_line() {
    let m = Mac::running("b1").stopped();
    let r = m.run(&["snapshots", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.err, "· Starting propel-vm (Lima, ~10–20 s)…\n");
    m.lima.halt();
    m.lima.st().running = false;
    let r = m.run(&["snapshots", "ls", "-q"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
}

#[test]
fn busy_mismatches_refuse_work_but_allow_draining() {
    let m = Mac::running("old");
    m.lima.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let r = m.run(&["spawn", "x", "--json"]);
    assert_eq!(r.code, 3);
    assert_eq!(r.error().error.code, ErrorCode::VersionMismatch);
    let r = m.run(&["ls", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("warning: the daemon in propel-vm is build old"));
    let r = m.run(&["kill", "--all"]);
    assert_eq!(r.code, 0, "{}", r.err);
    // Now idle: the next command upgrades it first.
    let r = m.run(&["ls"]);
    assert!(
        r.err
            .contains("Upgrading the propel daemon in propel-vm (build old → b1)"),
        "{}",
        r.err
    );
    assert_eq!(m.lima.fake.state().build_id.as_deref(), Some("b1"));
}

/// `ls`, `kill` and `ping` against a sleeping VM: answered from one `limactl list`, never a
/// `limactl start` and never SSH (nothing can run in a stopped VM).
#[test]
fn ls_kill_and_ping_never_wake_a_sleeping_vm() {
    let m = Mac::running("b1").stopped();
    let none = "No instances. propel-engine spawn restores one.\n";
    let nothing = "No running instances.\n";
    for (args, out) in [
        (&["ls"][..], none),
        (&["ls", "--all"], none),
        (&["ls", "--snapshot", "lp-demo"], none),
        (&["ls", "--json"], "[]\n"),
        (&["kill"], nothing),
        (&["kill", "--all"], nothing),
        (&["kill", "--snapshot", "lp-demo"], nothing),
        (&["kill", "--json"], "[]\n"),
        (&["kill", "--all", "-q"], ""),
        (&["kill", "lp-demo-1", "--ignore-missing"], nothing),
        (&["kill", "a", "b", "--ignore-missing", "--json"], "[]\n"),
    ] {
        let r = m.run(args);
        assert_eq!((r.code, r.out.as_str(), r.err.as_str()), (0, out, ""), "{args:?}");
    }
    // A named instance can't be running: not found (exit 5).
    let r = m.run(&["kill", "lp-demo-1"]);
    assert_eq!(r.code, 5);
    assert!(
        r.err
            .contains("lp-demo-1 (propel-vm is asleep, so no instance runs)"),
        "{}",
        r.err
    );
    let r = m.run(&["ping"]);
    assert_eq!(r.code, 5);
    assert!(
        r.err.contains("no running instance") && r.err.contains("propel-engine spawn"),
        "{}",
        r.err
    );
    let r = m.run(&["ping", "lp-demo-1", "--json"]);
    assert_eq!(r.code, 5);
    assert_eq!(r.error().error.code, ErrorCode::NotFound);
    let calls = m.lima.calls();
    assert!(calls.iter().all(|c| c == "list --json"), "{calls:?}");
    assert_eq!(m.lima.ssh_calls(), 0);
    assert!(!m.lima.st().running, "still asleep");
    // Even a daemon of another build in it stays asleep (no upgrade).
    m.lima.fake.state().build_id = Some("old".into());
    assert_eq!(m.run(&["ls"]).code, 0);
    assert!(!m.lima.st().running);

    // An explicit --host skips the bridge (and so the shortcut): its own daemon's answer.
    let sock = format!("unix:{}", m.b.socket.display());
    assert_eq!(m.run(&["--host", &sock, "ls"]).code, 3, "nothing listens there");
    // Absent: setup first. Awake: the daemon answers as usual (no instance to ping).
    assert_eq!(Mac::absent().run(&["ls"]).code, 3);
    let m = Mac::running("b1");
    let r = m.run(&["ping", "--json"]);
    assert_eq!(r.code, 5);
    assert_eq!(r.error().error.code, ErrorCode::NotFound);
    assert!(m.lima.calls().is_empty());
}

#[test]
fn a_mac_out_of_memory_hints_at_more_vm_memory() {
    let m = Mac::running("b1");
    let snap = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";
    let refuse = |resource: &str| {
        m.lima.fake.state().fail.insert(
            "spawn",
            PropelError::CapacityExhausted {
                unit: "pages".into(),
                resource: resource.into(),
                need: 1024,
                available: 0,
                retry_after_s: 5,
            },
        );
    };
    refuse("2 MiB hugepages (the pool grew to 0 of 1024 requested)");
    let r = m.run(&["spawn", snap]);
    assert_eq!(r.code, 7, "{}", r.err);
    assert!(
        r.err.contains("hint:  propel-engine vm config --memory 8GiB"),
        "{}",
        r.err
    );
    let r = m.run(&["spawn", snap, "--json"]);
    let d = r.error().error.details.unwrap();
    assert_eq!(d["hint"], crate::MAC_MEMORY_HINT);
    assert_eq!(d["retry_after_s"], 5, "the daemon's details are kept");
    // Out of instance slots: more memory wouldn't help.
    refuse("instances: all 8 of this daemon's slots are in use (propel-engine serve --max-instances)");
    let r = m.run(&["spawn", snap]);
    assert_eq!(r.code, 7);
    assert!(!r.err.contains("hint:"), "{}", r.err);
    // Through --host it is the daemon's own error.
    refuse("RAM for a 4 KiB guest");
    let sock = format!("unix:{}", m.b.socket.display());
    let r = m.run(&["--host", &sock, "spawn", snap]);
    assert_eq!(r.code, 7);
    assert!(!r.err.contains("hint:"), "{}", r.err);
}

#[test]
fn local_checks_come_before_the_vm() {
    let m = Mac::absent();
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("propel.toml"), "schema = 1\nbogus = 1\n").unwrap();
    assert_eq!(m.run(&["build", d.path().to_str().unwrap()]).code, 2);
    assert_eq!(m.run(&["spawn", "x", "--name", "Bad Name"]).code, 2);
    // An address ping needs no daemon.
    assert_eq!(m.run(&["ping", "127.0.0.1:1", "--timeout", "100ms"]).code, 5);
    assert!(m.lima.calls().is_empty(), "{:?}", m.lima.calls());
    // A daemon command does need it.
    assert_eq!(m.run(&["ls"]).code, 3);
}

#[test]
fn build_uploads_local_inputs_through_the_bridge() {
    let m = Mac::running("b1");
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("plugins")).unwrap();
    std::fs::write(d.path().join("plugins/a.jar"), b"PK jar").unwrap();
    std::fs::write(
        d.path().join("propel.toml"),
        "name = \"demo\"\nplugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n",
    )
    .unwrap();
    let r = m.run(&["build", d.path().to_str().unwrap(), "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let calls = m.lima.fake.state().calls.clone();
    assert!(calls.iter().any(|c| c.starts_with("put_blob")), "{calls:?}");
    assert_eq!(m.lima.ssh_calls(), 0);
}

#[test]
fn the_stub_payload_constant_is_not_a_real_binary() {
    // Guards the fixtures: tests never ship the fake payload as if it were the daemon.
    assert!(PAYLOAD.bytes.starts_with(b"\x7fELF"));
    assert_eq!(PAYLOAD.sha256.unwrap().len(), 64);
}

/// A daemon busy by its own answer with nothing counted (a network group, a wake in flight) is
/// busy all the same, and says what holds it up; one idle by its own answer is idle whatever
/// the counts.
#[test]
fn busy_of_takes_the_daemons_own_answer() {
    use propel_core::daemon::Backend;
    let d = tempfile::tempdir().unwrap();
    let ctx = Ctx::for_tests(d.path());
    let host = crate::cli::Host::Unix(d.path().join("none.sock"));
    let c = crate::client::Client::new(&ctx, Some(&host));
    let mut h = propel_core::daemon::fake::FakeBackend::new().health();
    assert_eq!(crate::vm::busy_of(&h, &c), None);
    h.busy = Some(true);
    assert_eq!(
        crate::vm::busy_of(&h, &c).as_deref(),
        Some("0 instance(s) and 0 build(s), and holds a network group, a wake or a push or pull in flight")
    );
    h.busy = Some(false);
    h.instances = 2;
    assert_eq!(crate::vm::busy_of(&h, &c), None);
}
