use super::*;
use crate::testkit::{FakeLima, LIMA_LIST, PAYLOAD, bridge, lima_socket};
use propel_core::macos::VmShape;
use propel_proto::ErrorCode;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// The bridge's status lines, collected.
#[derive(Default)]
struct Said(Vec<String>);
impl Said {
    fn f(&mut self) -> impl FnMut(&str) + '_ {
        |m| self.0.push(m.to_owned())
    }
    fn any(&self, s: &str) -> bool {
        self.0.iter().any(|l| l.contains(s))
    }
}

fn spec_shape() -> VmShape {
    VmShape {
        cpus: 8,
        memory_gib: 11,
        disk_gib: 60,
    }
}

// ---- limactl list ----

/// `LIMA_LIST` is the real `limactl list --json` of Lima 2.3.1 for an instance created from this
/// template (`limactl create --tty=false --name propel-vm`; captured on a Linux host, so with
/// `vmType: qemu` swapped in — the only change — and user, paths and timezone redacted).
#[test]
fn parses_real_limactl_list_output() {
    let i = parse_list(LIMA_LIST, VM).unwrap().unwrap();
    assert_eq!(i.name, "propel-vm");
    assert_eq!(i.status, "Stopped");
    assert!(!i.running());
    assert_eq!(i.cpus, Some(8));
    assert_eq!(i.memory, Some(11 << 30));
    assert_eq!(i.disk, Some(60 << 30));
    assert_eq!(i.arch.as_deref(), Some("aarch64"));
    assert_eq!(i.vm_type.as_deref(), Some("qemu"));
    assert_eq!(i.dir, Some(PathBuf::from("/tmp/lh/propel-vm")));
    assert_eq!(parse_list(LIMA_LIST, "default").unwrap(), None);
    // Lima prints nothing (a warning on stderr) when there are no instances.
    assert_eq!(parse_list("", VM).unwrap(), None);
    // Several instances: one object per line.
    let other = LIMA_LIST.replace("\"name\":\"propel-vm\"", "\"name\":\"default\"");
    let both = format!("{other}\n{}", LIMA_LIST.replace("Stopped", "Running"));
    assert!(parse_list(&both, VM).unwrap().unwrap().running());
    let e = parse_list("{not json", VM).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(e.to_string().contains("limactl list --json"), "{e}");
}

/// The capture came from [`render`]'s output, so Lima itself parsed this template: its config
/// echoes every field spec §5.5 fixes, with Lima's own `{{.Dir}}` / `{{.User}}` expanded.
#[test]
fn the_template_is_what_lima_accepted() {
    let v: serde_json::Value = serde_json::from_str(LIMA_LIST.trim()).unwrap();
    let c = &v["config"];
    assert_eq!(c["arch"], "aarch64");
    assert_eq!(c["nestedVirtualization"], true);
    assert_eq!(c["cpus"], 8);
    assert_eq!(c["memory"], "11GiB");
    assert_eq!(c["disk"], "60GiB");
    assert_eq!(c["containerd"]["system"], false);
    assert_eq!(c["containerd"]["user"], false);
    assert_eq!(c.get("mounts"), None, "no mounts");
    let img = &c["images"][0];
    let rendered = render(spec_shape());
    assert!(rendered.contains(img["location"].as_str().unwrap()));
    assert!(rendered.contains(img["digest"].as_str().unwrap()));
    let pf = c["portForwards"].as_array().unwrap();
    assert_eq!(pf.len(), 4);
    assert_eq!(pf[0]["guestSocket"], "/run/propel/propel.sock");
    assert_eq!(pf[0]["hostSocket"], "/tmp/lh/propel-vm/sock/propel.sock");
    assert_eq!(
        (pf[1]["guestPort"].as_u64(), pf[1]["hostPort"].as_u64()),
        (Some(7171), Some(7171))
    );
    assert_eq!(pf[2]["guestPortRange"], serde_json::json!([25600, 25759]));
    assert_eq!(pf[2]["hostPortRange"], serde_json::json!([25600, 25759]));
    assert_eq!(pf[3]["guestPortRange"], serde_json::json!([1, 65535]));
    assert_eq!(pf[3]["ignore"], true);
    let script = c["provision"][0]["script"].as_str().unwrap();
    assert_eq!(c["provision"][0]["mode"], "system");
    assert!(script.contains("usermod -aG propel \"u\""), "{script}");
    assert!(script.contains("/etc/tmpfiles.d/propel-thp.conf"));
    assert!(script.contains("install -d -m 0755 /run/propel"));
}

#[test]
fn the_template_renders_the_shape_and_pins_a_dated_image() {
    let y = render(VmShape {
        cpus: 6,
        memory_gib: 10,
        disk_gib: 80,
    });
    assert!(!y.contains("@@"), "every placeholder is filled");
    for want in [
        "vmType: vz\n",
        "nestedVirtualization: true\n",
        "arch: aarch64\n",
        "cpus: 6\n",
        "memory: \"10GiB\"\n",
        "disk: \"80GiB\"\n",
        "mounts: []\n",
        "hostSocket: \"{{.Dir}}/sock/propel.sock\"",
        "usermod -aG propel \"{{.User}}\"",
        "echo 'w /sys/kernel/mm/transparent_hugepage/enabled - - - - always'",
    ] {
        assert!(y.contains(want), "{want}");
    }
    // A dated release (never the mutable `current`), arm64, with a real-looking digest.
    let url = y
        .lines()
        .find_map(|l| l.trim().strip_prefix("- location: "))
        .unwrap()
        .trim_matches('"');
    assert!(
        url.starts_with("https://cloud-images.ubuntu.com/releases/noble/release-2")
            && url.ends_with("/ubuntu-24.04-server-cloudimg-arm64.img"),
        "{url}"
    );
    let digest = y
        .lines()
        .find_map(|l| l.trim().strip_prefix("digest: \"sha256:"))
        .unwrap()
        .trim_end_matches('"');
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
}

// ---- payload ----

#[test]
fn payloads_and_the_stub() {
    let e = Payload {
        bytes: b"",
        sha256: None,
    }
    .require()
    .unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert_eq!(
        e.details().unwrap()["remedy"],
        "cargo xtask dist --target aarch64-apple-darwin"
    );
    assert_eq!(PAYLOAD.require().unwrap(), PAYLOAD.bytes);
    // What this test build embeds: a stub unless PROPEL_LINUX_AARCH64 was set.
    let p = Payload::embedded();
    assert_eq!(p.present(), p.sha256.is_some());
    if let Some(sha) = p.sha256 {
        assert_eq!(Sha256Hex::of(p.bytes).to_string(), sha);
        assert!(p.bytes.starts_with(b"\x7fELF"));
    }
}

// ---- the real limactl runner (driven through /bin/sh) ----

fn sh(home: &Path) -> RealLimactl {
    RealLimactl {
        program: PathBuf::from("/bin/sh"),
        lima_home: home.to_path_buf(),
    }
}

#[test]
fn real_limactl_sets_lima_home_and_reports_failures() {
    let d = tempfile::tempdir().unwrap();
    let l = sh(d.path());
    assert_eq!(
        l.run(&["-c", "printf %s \"$LIMA_HOME\""]).unwrap(),
        d.path().to_str().unwrap()
    );
    let e = l
        .run(&["-c", "for i in 1 2 3 4 5 6; do echo line$i >&2; done; exit 3"])
        .unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    let m = e.to_string();
    assert!(m.contains("`limactl -c"), "{m}");
    assert!(
        m.contains("line3 / line4 / line5 / line6") && !m.contains("line2"),
        "{m}"
    );
    assert!(m.contains('3'), "{m}");
    assert_eq!(l.attach(&["-c", "exit 7"]).unwrap(), 7);
    assert_eq!(l.attach(&["-c", "exit 0"]).unwrap(), 0);
    // Killed by a signal: no exit code.
    assert_eq!(l.attach(&["-c", "kill -9 $$"]).unwrap(), 1);

    let missing = RealLimactl {
        program: d.path().join("no-limactl"),
        lima_home: d.path().to_path_buf(),
    };
    for e in [
        missing.run(&["list"]).unwrap_err(),
        missing.attach(&["shell"]).unwrap_err(),
    ] {
        assert_eq!(e.code(), ErrorCode::EnvUnsupported);
        assert_eq!(e.details().unwrap()["remedy"], "brew install lima");
    }
    // Not executable (a directory): an internal error, not "install Lima".
    let dir = RealLimactl {
        program: d.path().to_path_buf(),
        lima_home: d.path().to_path_buf(),
    };
    assert_eq!(dir.run(&["list"]).unwrap_err().code(), ErrorCode::Internal);
}

#[test]
fn stderr_tails() {
    assert_eq!(stderr_tail(b""), "no output");
    assert_eq!(stderr_tail(b"\n  \n"), "no output");
    assert_eq!(stderr_tail(b"a\n\nb\n"), "a / b");
}

// ---- the bridge ----

#[test]
fn bridge_paths_and_defaults() {
    let b = Bridge::real(Path::new("/h/.propel"), "b1");
    assert_eq!(b.lima_home, Path::new("/h/.propel/lima"));
    assert_eq!(b.socket, Path::new("/h/.propel/lima/propel-vm/sock/propel.sock"));
    assert_eq!(b.build_id, "b1");
    assert_eq!(b.timing.ready, Duration::from_secs(120));
    assert_eq!(b.timing.poll, Duration::from_millis(250));
    assert_eq!(b.timing.probe, Duration::from_secs(5));
    let c = b.client();
    assert!(c.bridged);
    assert_eq!(c.target, Target::Unix(b.socket.clone()));
    let dbg = format!("{b:?}");
    assert!(dbg.starts_with("Bridge {") && dbg.contains("lima_home"), "{dbg}");
}

#[test]
fn a_current_daemon_costs_one_request_and_no_limactl() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    let mut said = Said::default();
    let h = b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert_eq!(h.build_id, "b1");
    assert!(lima.calls().is_empty(), "{:?}", lima.calls());
    assert!(said.0.is_empty());
}

#[test]
fn a_dead_socket_starts_the_vm() {
    let d = tempfile::tempdir().unwrap();
    let sock = lima_socket(d.path());
    // No socket at all, then a stale one (a listener that went away: connection refused).
    for stale in [false, true] {
        let lima = FakeLima::new(&sock);
        lima.fake.state().build_id = Some("b1".into());
        lima.st().exists = true;
        if stale {
            std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
            let _ = std::fs::remove_file(&sock);
            drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        }
        let b = bridge(d.path(), lima.clone(), "b1");
        let mut said = Said::default();
        b.ensure(Policy::Strict, &mut said.f()).unwrap();
        assert_eq!(lima.calls(), ["list --json", "start --tty=false propel-vm"]);
        assert!(said.any("Starting propel-vm"), "{:?}", said.0);
        lima.halt();
    }
}

#[test]
fn an_absent_vm_needs_setup_and_limactl_errors_surface() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    let b = bridge(d.path(), lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(e.to_string().contains("run `propel setup`"), "{e}");

    lima.st().exists = true;
    lima.st().fail.push((
        "start",
        PropelError::Internal("`limactl start` failed: boom".into()),
    ));
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("boom"), "{e}");

    lima.st().fail = vec![(
        "list",
        PropelError::EnvUnsupported {
            message: "limactl is not installed".into(),
            remedy: Some("brew install lima".into()),
        },
    )];
    assert_eq!(
        b.ensure(Policy::Strict, &mut |_| {}).unwrap_err().code(),
        ErrorCode::EnvUnsupported
    );
}

#[test]
fn a_running_vm_gets_time_for_its_daemon() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    lima.fake.state().build_id = Some("b1".into());
    {
        let mut s = lima.st();
        s.exists = true;
        s.running = true;
    }
    let mut b = bridge(d.path(), lima.clone(), "b1");
    // It comes up a little later.
    let l2 = lima.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        l2.serve();
    });
    let mut said = Said::default();
    b.ensure(Policy::Strict, &mut said.f()).unwrap();
    t.join().unwrap();
    assert!(said.any("Waiting for the propel daemon"), "{:?}", said.0);
    assert_eq!(lima.calls(), ["list --json"], "no start for a running VM");

    // It never does.
    lima.halt();
    b.timing.ready = Duration::from_millis(100);
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(e.to_string().contains("propel vm shell"), "{e}");
}

#[test]
fn an_idle_daemon_of_another_build_is_upgraded() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    lima.st().installs_build = Some("b1".into());
    let b = bridge(d.path(), lima.clone(), "b1");
    let mut said = Said::default();
    let h = b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert_eq!(h.build_id, "b1");
    assert!(said.any("Upgrading the propel daemon in propel-vm: build old → b1"));
    assert!(said.any("✓ The daemon in propel-vm runs build b1"));
    let bin = d.path().join(PAYLOAD_FILE);
    assert_eq!(
        lima.calls(),
        [
            format!("copy {} propel-vm:/tmp/propel.new", bin.display()),
            format!("shell --workdir / propel-vm sudo sh -c {INSTALL_SCRIPT}"),
            "shell --workdir / propel-vm sudo cat /var/lib/propel/api-token".into(),
        ]
    );
    assert_eq!(std::fs::read(&bin).unwrap(), PAYLOAD.bytes);
    assert_eq!(
        std::fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let token = d.path().join("api-token");
    assert_eq!(std::fs::read_to_string(&token).unwrap(), "guest-token\n");
    assert_eq!(
        std::fs::metadata(&token).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Done: the next command costs nothing.
    let n = lima.calls().len();
    b.ensure(Policy::Strict, &mut |_| {}).unwrap();
    assert_eq!(lima.calls().len(), n);
}

#[test]
fn an_upgrade_that_does_not_take_is_a_mismatch() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    lima.st().installs_build = Some("other".into());
    let b = bridge(d.path(), lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    assert_eq!(e.exit_code(), 3);
    assert!(e.to_string().contains("of another build"), "{e}");
}

#[test]
fn a_busy_daemon_of_another_build_is_refused_or_tolerated() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let b = bridge(d.path(), lima.clone(), "b1");
    for (instances, builds) in [(1, 0), (0, 1)] {
        {
            let mut f = lima.fake.state();
            f.instances = (1..=instances)
                .map(|n| propel_core::daemon::fake::instance(n, None, "snp"))
                .collect();
            f.prepares_in_flight = builds;
        }
        let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
        assert_eq!(e.code(), ErrorCode::VersionMismatch);
        let remedy = e.details().unwrap()["remedy"].as_str().unwrap().to_owned();
        assert!(remedy.contains("propel vm upgrade --force"), "{remedy}");
        assert!(
            remedy.contains(&format!("{instances} instance(s), {builds} build(s)")),
            "{remedy}"
        );
        let mut said = Said::default();
        let h = b.ensure(Policy::Lenient, &mut said.f()).unwrap();
        assert_eq!(h.build_id, "old");
        assert!(
            said.any("warning: the daemon in propel-vm is build old"),
            "{:?}",
            said.0
        );
    }
    assert_eq!(lima.ssh_calls(), 0, "nothing was installed");
}

#[test]
fn a_dev_build_cannot_upgrade() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let mut b = bridge(d.path(), lima.clone(), "b1");
    b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    assert!(e.to_string().contains("cargo xtask lima-dev"), "{e}");
    b.ensure(Policy::Lenient, &mut |_| {}).unwrap();
    assert_eq!(lima.ssh_calls(), 0);
}

#[test]
fn another_api_version_is_never_tolerated() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let mut b = bridge(d.path(), lima.clone(), "b1");
    b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let mut h = b.health().unwrap();
    h.api = 2;
    let e = b.handshake(h, Policy::Lenient, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
}

#[test]
fn extract_rewrites_only_a_changed_payload_and_tokens_must_exist() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    let p = b.extract().unwrap();
    let ino = std::fs::metadata(&p).unwrap().ino();
    b.extract().unwrap();
    assert_eq!(
        std::fs::metadata(&p).unwrap().ino(),
        ino,
        "unchanged: not rewritten"
    );
    std::fs::write(&p, b"older").unwrap();
    b.extract().unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), PAYLOAD.bytes);

    lima.st().token = "  ".into();
    let e = b.mirror_token().unwrap_err();
    assert!(e.to_string().contains("api-token is empty"), "{e}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_non_utf8_home_is_refused_before_ssh() {
    use std::os::unix::ffi::OsStrExt;
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join(std::ffi::OsStr::from_bytes(b"h\xff"));
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let b = bridge(&home, lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    let e = b.setup(spec_shape(), true, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert_eq!(lima.ssh_calls(), 0);
    // An absent VM: the rendered template's path is refused before `limactl create`.
    let lima = FakeLima::new(&lima_socket(d.path()));
    let e = bridge(&home, lima.clone(), "b1")
        .setup(spec_shape(), false, &mut |_| {})
        .unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert_eq!(lima.calls(), ["list --json"]);
}

#[test]
fn a_home_with_a_colon_is_refused_before_ssh() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("a:b");
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let b = bridge(&home, lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("without ':'"), "{e}");
    assert_eq!(lima.ssh_calls(), 0);
}

// ---- concurrent commands ----

/// `n` threads run `ensure` at once against `lima`.
fn ensure_concurrently(d: &Path, lima: &Arc<FakeLima>, n: usize) {
    let barrier = Arc::new(std::sync::Barrier::new(n));
    let threads: Vec<_> = (0..n)
        .map(|_| {
            let b = bridge(d, lima.clone(), "b1");
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                b.ensure(Policy::Strict, &mut |_| {}).map(|h| h.build_id)
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap().unwrap(), "b1");
    }
}

#[test]
fn concurrent_commands_upgrade_an_idle_daemon_once() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    lima.st().installs_build = Some("b1".into());
    ensure_concurrently(d.path(), &lima, 4);
    let calls = lima.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("copy ")).count(),
        1,
        "{calls:?}"
    );
    assert!(d.path().join("lima").join(BRIDGE_LOCK).is_file());
}

#[test]
fn concurrent_commands_start_a_stopped_vm_once() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    lima.fake.state().build_id = Some("b1".into());
    lima.st().exists = true;
    ensure_concurrently(d.path(), &lima, 4);
    let calls = lima.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("start ")).count(),
        1,
        "{calls:?}"
    );
}

#[test]
fn a_held_bridge_lock_holds_back_everything_but_a_current_daemon() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    let held = b.lock().unwrap();
    // A current daemon needs no lock.
    b.ensure(Policy::Strict, &mut |_| {}).unwrap();
    // A daemon of another build waits for the holder (here: a command upgrading it).
    lima.fake.state().build_id = Some("old".into());
    lima.st().installs_build = Some("b1".into());
    let b2 = b.clone();
    let t = std::thread::spawn(move || b2.ensure(Policy::Strict, &mut |_| {}).map(|h| h.build_id));
    std::thread::sleep(Duration::from_millis(150));
    assert!(!t.is_finished());
    assert_eq!(lima.ssh_calls(), 0);
    lima.fake.state().build_id = Some("b1".into());
    drop(held);
    assert_eq!(t.join().unwrap().unwrap(), "b1");
    assert_eq!(lima.ssh_calls(), 0, "the holder already upgraded it");
}

// ---- status ----

#[test]
fn status_never_starts_anything() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    let b = bridge(d.path(), lima.clone(), "b1");
    let s = b.status().unwrap();
    assert_eq!(s.status, "absent");
    assert_eq!((s.cpus, s.memory_gib, s.disk_gib), (None, None, None));
    assert_eq!(s.daemon, None);

    lima.st().exists = true;
    let s = b.status().unwrap();
    assert_eq!(s.status, "stopped");
    assert_eq!((s.cpus, s.memory_gib, s.disk_gib), (Some(8), Some(11), Some(60)));
    assert_eq!((s.daemon.as_ref(), s.daemon_error.as_ref()), (None, None));

    lima.st().running = true;
    let s = b.status().unwrap();
    assert_eq!(s.status, "running");
    assert!(s.daemon_error.is_some(), "running, nothing answers");

    lima.serve();
    let s = b.status().unwrap();
    let dm = s.daemon.unwrap();
    assert_eq!(
        (dm.build_id.as_str(), dm.current, dm.instances),
        ("fake", false, 0)
    );
    assert_eq!(lima.calls(), ["list --json"; 4]);
}

// ---- setup ----

#[test]
fn setup_creates_starts_installs_and_is_idempotent() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    lima.st().installs_build = Some("b1".into());
    let b = bridge(d.path(), lima.clone(), "b1");
    let mut said = Said::default();
    let r = b.setup(spec_shape(), false, &mut said.f()).unwrap();
    assert!(r.created && r.started && r.installed);
    assert_eq!((r.schema, r.platform), ("propel.setup/v1", "macos"));
    assert_eq!(r.build_id, "b1");
    assert_eq!(r.vm.status, "running");
    assert!(r.vm.daemon.as_ref().unwrap().current);
    assert_eq!(r.token, d.path().join("api-token"));
    let yaml = d.path().join("lima").join(RENDERED);
    assert_eq!(std::fs::read_to_string(&yaml).unwrap(), render(spec_shape()));
    let calls = lima.calls();
    assert_eq!(calls[0], "list --json");
    assert_eq!(
        calls[1],
        format!("create --tty=false --name propel-vm {}", yaml.display())
    );
    assert_eq!(calls[2..4], ["list --json", "start --tty=false propel-vm"]);
    assert_eq!(lima.ssh_calls(), 3, "copy, install, token");
    assert!(said.any("Creating propel-vm (8 CPUs, 11 GiB memory, 60 GiB disk"));
    assert!(said.any("Installing propel b1"));

    // Again: nothing to do, no SSH.
    let n = calls.len();
    let r = b.setup(spec_shape(), false, &mut |_| {}).unwrap();
    assert!(!r.created && !r.started && !r.installed);
    assert_eq!(lima.calls()[n..], ["list --json", "list --json"]);

    // --force reinstalls.
    let r = b.setup(spec_shape(), true, &mut |_| {}).unwrap();
    assert!(r.installed && !r.created);
    assert_eq!(lima.ssh_calls(), 6);

    // A stopped VM is started, and its daemon (installed: the token is mirrored) waited for,
    // not reinstalled.
    lima.halt();
    lima.st().running = false;
    let ssh = lima.ssh_calls();
    let r = b.setup(spec_shape(), false, &mut |_| {}).unwrap();
    assert!(r.started && !r.installed && !r.created);
    assert_eq!(lima.ssh_calls(), ssh);

    // A missing token reinstalls.
    lima.halt();
    lima.st().running = false;
    std::fs::remove_file(d.path().join("api-token")).unwrap();
    let r = b.setup(spec_shape(), false, &mut |_| {}).unwrap();
    assert!(r.started && r.installed && !r.created);
}

#[test]
fn setup_restarts_a_vm_whose_socket_forward_predates_the_group() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    {
        let mut s = lima.st();
        s.exists = true;
        s.running = true;
        s.installs_build = Some("b1".into());
    }
    let mut b = bridge(d.path(), lima.clone(), "b1");
    b.timing.ready = Duration::from_millis(100);
    let mut said = Said::default();
    let r = b.setup(spec_shape(), false, &mut said.f()).unwrap();
    assert!(r.installed && !r.started);
    assert!(said.any("Restarting propel-vm"), "{:?}", said.0);
    assert!(lima.calls().iter().any(|c| c == "stop propel-vm"));

    // And when even that doesn't answer, setup fails with where to look.
    lima.halt();
    lima.st().dead_starts = 2;
    lima.st().running = false;
    let e = b.setup(spec_shape(), true, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
}

#[test]
fn setup_refusals() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    let mut b = bridge(d.path(), lima.clone(), "b1");
    // The installed daemon reports another build.
    lima.st().installs_build = Some("other".into());
    let e = b.setup(spec_shape(), false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    // A dev build has nothing to install: refused before any limactl call.
    let lima = FakeLima::new(&lima_socket(d.path()));
    b.limactl = lima.clone();
    b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    assert_eq!(
        b.setup(spec_shape(), false, &mut |_| {}).unwrap_err().code(),
        ErrorCode::EnvUnsupported
    );
    assert!(lima.calls().is_empty());
}

/// A `limactl` whose `create` "succeeds" without creating anything.
struct Hollow;
impl Limactl for Hollow {
    fn run(&self, _: &[&str]) -> Result<String> {
        Ok(String::new())
    }
    fn attach(&self, _: &[&str]) -> Result<i32> {
        Ok(0)
    }
}

#[test]
fn setup_notices_a_create_that_created_nothing() {
    let d = tempfile::tempdir().unwrap();
    let b = Bridge::new(d.path(), Arc::new(Hollow), PAYLOAD, "b1");
    let e = b.setup(spec_shape(), false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(e.to_string().contains("isn't listed"), "{e}");
    assert_eq!(Hollow.attach(&[]).unwrap(), 0);
}
