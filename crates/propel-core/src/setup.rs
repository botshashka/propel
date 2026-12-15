//! `propel setup` host integration on Linux (spec §5.1): the `propel` group, KVM's ignored-MSR
//! reports off (now and on every later module load), the KVM udev rule (`--ci`), and the systemd
//! service + socket units. Every step compares before it writes and runs its reload command only
//! on a change, so a second `setup` touches nothing.
//!
//! Paths are rooted at [`SystemPaths::sysroot`] (`/` for real) and commands go through
//! [`Runner`], so the whole flow is tested against a temp dir and a recording runner.

use crate::PropelError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const GROUP: &str = "propel";
/// The daemon's API socket (the socket unit listens there).
pub const DAEMON_SOCKET: &str = "/run/propel/propel.sock";
pub const UDEV_RULE_PATH: &str = "etc/udev/rules.d/99-propel-kvm.rules";
pub const SERVICE_PATH: &str = "etc/systemd/system/propel.service";
pub const SOCKET_PATH: &str = "etc/systemd/system/propel.socket";
pub const SERVICE_UNIT: &str = "propel.service";
pub const SOCKET_UNIT: &str = "propel.socket";
/// The link `systemctl enable propel.socket` makes.
pub const SOCKET_WANTS_PATH: &str = "etc/systemd/system/sockets.target.wants/propel.socket";

/// The standard hosted-runner rule: `/dev/kvm` usable by every user (CI only).
pub const UDEV_RULE: &str = "# Installed by `propel setup --ci`: let every user open /dev/kvm on this CI runner.\n\
KERNEL==\"kvm\", GROUP=\"kvm\", MODE=\"0666\", OPTIONS+=\"static_node=kvm\"\n";

/// KVM's "Unhandled WRMSR" reports. On a nested host every restore logs two at KERN_ERR, which
/// reach the framebuffer console; once it fills, each line scrolls the whole screen on the host
/// CPU and adds 30–45 ms to every restore.
pub const KVM_REPORT_IGNORED_MSRS: &str = "sys/module/kvm/parameters/report_ignored_msrs";
/// Keeps the reports off across reboots and kvm module reloads.
pub const KVM_MODPROBE_PATH: &str = "etc/modprobe.d/propel-kvm.conf";
pub const KVM_MODPROBE_CONF: &str = "# Installed by `propel setup`: KVM's ignored-MSR reports slow restores once they fill the console.\n\
options kvm report_ignored_msrs=0\n";

/// The socket unit: the API socket, reachable by the `propel` group.
pub fn socket_unit() -> String {
    format!(
        "\
# Installed by `propel setup`.
[Unit]
Description=Propel daemon API socket

[Socket]
ListenStream={DAEMON_SOCKET}
SocketUser=root
SocketGroup={GROUP}
SocketMode=0660
DirectoryMode=0755

[Install]
WantedBy=sockets.target
"
    )
}

/// How long systemd lets the daemon stop (`TimeoutStopSec`) before it kills the whole unit.
/// A stop saves every volume-backed world first (a flush can take its full budget, then the
/// control call's), so this stays above the daemon's worst-case shutdown; a test in the
/// supervisor holds the two together.
pub const STOP_TIMEOUT_SECS: u64 = 90;

/// The service unit for the daemon at `exe` (spec §3.2: delegated cgroup, `KillMode=mixed`,
/// a [`STOP_TIMEOUT_SECS`] stop timeout). `force_gvisor` (`setup --backend gvisor`) runs
/// `serve --backend gvisor`.
pub fn service_unit(exe: &Path, force_gvisor: bool) -> String {
    format!(
        "\
# Installed by `propel setup`.
[Unit]
Description=Propel microVM daemon
Requires=propel.socket
After=propel.socket network-online.target

[Service]
Type=simple
ExecStart={} serve{}
Delegate=yes
KillMode=mixed
TimeoutStopSec={STOP_TIMEOUT_SECS}
LimitNOFILE=65536
Restart=on-failure
StateDirectory=propel
RuntimeDirectory=propel
RuntimeDirectoryPreserve=yes

[Install]
WantedBy=multi-user.target
",
        exe.display(),
        if force_gvisor { " --backend gvisor" } else { "" }
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Unchanged,
    Created,
    Updated,
}

impl Change {
    pub fn changed(self) -> bool {
        self != Change::Unchanged
    }
}

/// Runs a host command.
pub trait Runner {
    fn run(&self, argv: &[&str]) -> crate::Result<()>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RealRunner;

/// A [`Runner`] for testing command plans: records every command line and fails those
/// containing any of `fail`.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct RecordingRunner {
    pub log: std::cell::RefCell<Vec<String>>,
    pub fail: Vec<&'static str>,
}

#[cfg(test)]
impl RecordingRunner {
    pub fn failing(fail: &[&'static str]) -> Self {
        RecordingRunner {
            log: Default::default(),
            fail: fail.to_vec(),
        }
    }

    pub fn lines(&self) -> Vec<String> {
        self.log.borrow().clone()
    }
}

#[cfg(test)]
impl Runner for RecordingRunner {
    fn run(&self, argv: &[&str]) -> crate::Result<()> {
        let line = argv.join(" ");
        self.log.borrow_mut().push(line.clone());
        if self.fail.iter().any(|f| line.contains(f)) {
            Err(PropelError::Internal(format!("{line} failed")))
        } else {
            Ok(())
        }
    }
}

impl Runner for RealRunner {
    fn run(&self, argv: &[&str]) -> crate::Result<()> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| PropelError::internal("an empty command line"))?;
        let out = Command::new(prog)
            .args(args)
            .output()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => PropelError::EnvUnsupported {
                    message: format!("`{prog}` is not installed"),
                    remedy: Some(format!(
                        "install the package that provides `{prog}` (Propel needs shadow-utils, udev, systemd, iproute2 and iptables)"
                    )),
                },
                _ => PropelError::Internal(format!("run {prog}: {e}")),
            })?;
        if out.status.success() {
            Ok(())
        } else {
            Err(PropelError::Internal(format!(
                "{} failed ({}): {}",
                argv.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPaths {
    pub sysroot: PathBuf,
}

impl Default for SystemPaths {
    fn default() -> Self {
        SystemPaths {
            sysroot: PathBuf::from("/"),
        }
    }
}

impl SystemPaths {
    pub fn path(&self, rel: &str) -> PathBuf {
        self.sysroot.join(rel)
    }
}

#[derive(Debug, Clone)]
pub struct IntegrateOptions {
    pub ci: bool,
    /// The `propel` binary the service unit runs.
    pub exe: PathBuf,
    /// `$SUDO_USER`: added to the `propel` group so it can reach the daemon socket.
    pub member: Option<String>,
    /// `setup --backend gvisor`: the unit's `serve` keeps that choice even where KVM works.
    pub force_gvisor: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemReport {
    pub group: Change,
    /// A user newly added to the `propel` group.
    pub member_added: Option<String>,
    /// `None` without `--ci`.
    pub udev_rule: Option<Change>,
    /// Ignored-MSR reports turned off: `None` when this kernel's KVM has no such parameter (the
    /// module isn't loaded, or KVM isn't x86).
    #[serde(default)]
    pub kvm_msr_reports: Option<MsrReports>,
    pub units: Change,
    /// `propel.socket` was enabled and started by this run.
    #[serde(default)]
    pub socket_started: bool,
}

/// KVM's ignored-MSR reports, turned off for the running module and for every later load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsrReports {
    /// The live module parameter.
    pub runtime: Change,
    /// [`KVM_MODPROBE_PATH`].
    pub persisted: Change,
}

impl MsrReports {
    pub fn changed(self) -> bool {
        self.runtime.changed() || self.persisted.changed()
    }
}

impl SystemReport {
    pub fn changed(&self) -> bool {
        self.socket_started
            || self.group.changed()
            || self.member_added.is_some()
            || self.udev_rule.is_some_and(Change::changed)
            || self.kvm_msr_reports.is_some_and(MsrReports::changed)
            || self.units.changed()
    }
}

/// `(group exists, user is a member)` from `/etc/group` text.
pub fn group_membership(etc_group: &str, group: &str, user: Option<&str>) -> (bool, bool) {
    for line in etc_group.lines() {
        let mut f = line.split(':');
        if f.next() != Some(group) {
            continue;
        }
        let members = f.nth(2).unwrap_or("");
        let is_member = user.is_some_and(|u| members.split(',').any(|m| m.trim() == u));
        return (true, is_member);
    }
    (false, false)
}

/// Writes `content` to `path` (atomically, durably) unless it already holds exactly that.
pub fn ensure_file(path: &Path, content: &str, mode: u32) -> crate::Result<Change> {
    Ok(Staged::default().ensure(path, content, mode)?.0)
}

/// Files one step wrote, with what they held before: if the step's activation command fails,
/// they are put back, so the next `setup` sees the change again and retries the command instead
/// of finding the file "unchanged" and never activating it.
#[derive(Debug, Default)]
struct Staged {
    previous: Vec<(PathBuf, Option<String>, u32)>,
}

impl Staged {
    fn ensure(mut self, path: &Path, content: &str, mode: u32) -> crate::Result<(Change, Staged)> {
        let previous = std::fs::read_to_string(path).ok();
        let change = match &previous {
            Some(cur) if cur == content => return Ok((Change::Unchanged, self)),
            Some(_) => Change::Updated,
            None => Change::Created,
        };
        crate::fsx::write_atomic(path, content.as_bytes(), mode)?;
        self.previous.push((path.to_path_buf(), previous, mode));
        Ok((change, self))
    }

    /// Runs `activate` if anything changed, restoring every file if it fails.
    fn activate(self, activate: impl FnOnce() -> crate::Result<()>) -> crate::Result<()> {
        if self.previous.is_empty() {
            return Ok(());
        }
        let Err(e) = activate() else {
            return Ok(());
        };
        for (path, previous, mode) in self.previous.into_iter().rev() {
            // Best effort: the activation error is the one to report.
            let _ = match previous {
                Some(c) => crate::fsx::write_atomic(&path, c.as_bytes(), mode),
                None => std::fs::remove_file(&path).map_err(|e| PropelError::io("remove", &path, e)),
            };
        }
        Err(e)
    }
}

/// Applies the host integration. Idempotent.
pub fn integrate(paths: &SystemPaths, run: &dyn Runner, o: &IntegrateOptions) -> crate::Result<SystemReport> {
    let etc_group = std::fs::read_to_string(paths.path("etc/group")).unwrap_or_default();
    let member = o.member.as_deref().filter(|u| !u.is_empty() && *u != "root");
    let (exists, is_member) = group_membership(&etc_group, GROUP, member);
    let group = if exists {
        Change::Unchanged
    } else {
        // `-f`: a group only NSS knows (LDAP, sssd) already exists; that's success.
        run.run(&["groupadd", "-f", "--system", GROUP])?;
        Change::Created
    };
    let member_added = match member {
        Some(u) if !is_member => {
            run.run(&["usermod", "-aG", GROUP, u])?;
            Some(u.to_owned())
        }
        _ => None,
    };

    let udev_rule = if o.ci {
        let (c, staged) = Staged::default().ensure(&paths.path(UDEV_RULE_PATH), UDEV_RULE, 0o644)?;
        staged.activate(|| {
            run.run(&["udevadm", "control", "--reload-rules"])?;
            run.run(&["udevadm", "trigger", "--name-match=kvm"])?;
            run.run(&["udevadm", "settle"])
        })?;
        Some(c)
    } else {
        None
    };

    let kvm_msr_reports = quiet_msr_reports(paths)?;

    let (s, staged) = Staged::default().ensure(
        &paths.path(SERVICE_PATH),
        &service_unit(&o.exe, o.force_gvisor),
        0o644,
    )?;
    let (k, staged) = staged.ensure(&paths.path(SOCKET_PATH), &socket_unit(), 0o644)?;
    let units = match (s, k) {
        (Change::Unchanged, Change::Unchanged) => Change::Unchanged,
        (Change::Created, Change::Created) => Change::Created,
        _ => Change::Updated,
    };
    staged.activate(|| run.run(&["systemctl", "daemon-reload"]))?;
    // Socket activation (spec §3.2): the first client starts the daemon. Enabled when it isn't
    // (no `sockets.target.wants` link) or isn't listening (no socket file).
    let socket_started = units != Change::Unchanged
        || paths.path(SOCKET_WANTS_PATH).symlink_metadata().is_err()
        || !paths.path(DAEMON_SOCKET.trim_start_matches('/')).exists();
    if socket_started {
        run.run(&["systemctl", "enable", "--now", SOCKET_UNIT])?;
    }
    // A running daemon picks up a changed unit (a moved binary) only on a restart.
    if units == Change::Updated {
        run.run(&["systemctl", "try-restart", SERVICE_UNIT])?;
    }
    Ok(SystemReport {
        group,
        member_added,
        udev_rule,
        kvm_msr_reports,
        units,
        socket_started,
    })
}

/// Turns KVM's ignored-MSR reports off on any host whose KVM has the parameter: it only silences
/// log lines. The live parameter covers this boot; the modprobe.d option every later load of the
/// module (a reboot, `modprobe -r kvm`). A kernel without the parameter (arm64 KVM has none)
/// gets neither.
fn quiet_msr_reports(paths: &SystemPaths) -> crate::Result<Option<MsrReports>> {
    let Some(runtime) = quiet_msr_parameter(&paths.path(KVM_REPORT_IGNORED_MSRS))? else {
        return Ok(None);
    };
    let persisted = ensure_file(&paths.path(KVM_MODPROBE_PATH), KVM_MODPROBE_CONF, 0o644)?;
    Ok(Some(MsrReports { runtime, persisted }))
}

/// The live parameter; `None` when it doesn't exist. A sysfs parameter is written in place, never
/// renamed over.
fn quiet_msr_parameter(param: &Path) -> crate::Result<Option<Change>> {
    let Ok(cur) = std::fs::read_to_string(param) else {
        return Ok(None);
    };
    if crate::probe::kernel_bool(&cur) == Some(false) {
        return Ok(Some(Change::Unchanged));
    }
    std::fs::write(param, "N\n").map_err(|e| PropelError::io("write", param, e))?;
    Ok(Some(Change::Updated))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    type Rec = RecordingRunner;

    #[cfg(unix)]
    /// What `systemctl enable --now propel.socket` leaves behind.
    fn activated(paths: &SystemPaths) {
        let wants = paths.path(SOCKET_WANTS_PATH);
        std::fs::create_dir_all(wants.parent().unwrap()).unwrap();
        let _ = std::os::unix::fs::symlink("../propel.socket", &wants);
        let sock = paths.path(DAEMON_SOCKET.trim_start_matches('/'));
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        std::fs::write(sock, "").unwrap();
    }

    fn opts(ci: bool, member: Option<&str>) -> IntegrateOptions {
        IntegrateOptions {
            ci,
            exe: PathBuf::from("/usr/local/bin/propel"),
            member: member.map(str::to_owned),
            force_gvisor: false,
        }
    }

    #[test]
    fn group_membership_parses_etc_group() {
        let g = "root:x:0:\nkvm:x:993:alice\npropel:x:990:alice,bob\n";
        assert_eq!(group_membership(g, "propel", Some("bob")), (true, true));
        assert_eq!(group_membership(g, "propel", Some("carol")), (true, false));
        assert_eq!(group_membership(g, "propel", None), (true, false));
        assert_eq!(group_membership(g, "docker", Some("bob")), (false, false));
        assert_eq!(
            group_membership("propel:x:990", "propel", Some("a")),
            (true, false)
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_run_installs_everything_and_second_run_changes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let paths = SystemPaths {
            sysroot: d.path().to_path_buf(),
        };
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "root:x:0:\n").unwrap();
        let r = Rec::default();
        let rep = integrate(&paths, &r, &opts(true, Some("runner"))).unwrap();
        assert_eq!(
            rep,
            SystemReport {
                group: Change::Created,
                member_added: Some("runner".into()),
                udev_rule: Some(Change::Created),
                kvm_msr_reports: None,
                units: Change::Created,
                socket_started: true,
            }
        );
        assert!(rep.changed());
        assert_eq!(
            r.lines(),
            [
                "groupadd -f --system propel",
                "usermod -aG propel runner",
                "udevadm control --reload-rules",
                "udevadm trigger --name-match=kvm",
                "udevadm settle",
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(paths.path(UDEV_RULE_PATH)).unwrap(),
            UDEV_RULE
        );
        assert!(
            !paths.path(KVM_MODPROBE_PATH).exists(),
            "no KVM MSR parameter, no option"
        );
        let svc = std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap();
        assert!(svc.contains("ExecStart=/usr/local/bin/propel serve\n"));
        let forced = service_unit(Path::new("/usr/local/bin/propel"), true);
        assert!(forced.contains("ExecStart=/usr/local/bin/propel serve --backend gvisor\n"));
        assert!(
            svc.contains("Delegate=yes")
                && svc.contains("KillMode=mixed")
                && svc.contains("TimeoutStopSec=90")
                && svc.contains("LimitNOFILE=65536\n")
        );
        assert_eq!(
            std::fs::read_to_string(paths.path(SOCKET_PATH)).unwrap(),
            socket_unit()
        );
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(paths.path(SOCKET_PATH))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o777, 0o644);

        // The group now exists with the member (what groupadd/usermod would have done), and the
        // socket listens.
        std::fs::write(paths.path("etc/group"), "root:x:0:\npropel:x:990:runner\n").unwrap();
        activated(&paths);
        let r2 = Rec::default();
        let rep2 = integrate(&paths, &r2, &opts(true, Some("runner"))).unwrap();
        assert!(!rep2.changed(), "{rep2:?}");
        assert!(r2.lines().is_empty(), "{:?}", r2.lines());

        // A socket that stopped listening (the unit was disabled or stopped) is started again.
        std::fs::remove_file(paths.path(DAEMON_SOCKET.trim_start_matches('/'))).unwrap();
        let r3 = Rec::default();
        let rep3 = integrate(&paths, &r3, &opts(true, Some("runner"))).unwrap();
        assert!(rep3.socket_started && rep3.changed());
        assert_eq!(r3.lines(), ["systemctl enable --now propel.socket"]);
    }

    /// A sysroot whose `propel` group exists and whose KVM reports ignored MSRs (`raw`).
    fn msr_host(raw: Option<&str>) -> (tempfile::TempDir, SystemPaths) {
        let d = tempfile::tempdir().unwrap();
        let paths = SystemPaths {
            sysroot: d.path().to_path_buf(),
        };
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "propel:x:990:\n").unwrap();
        activated(&paths);
        if let Some(raw) = raw {
            let param = paths.path(KVM_REPORT_IGNORED_MSRS);
            std::fs::create_dir_all(param.parent().unwrap()).unwrap();
            std::fs::write(&param, raw).unwrap();
        }
        (d, paths)
    }

    #[cfg(unix)]
    #[test]
    fn every_setup_turns_ignored_msr_reports_off_and_persists_it() {
        for ci in [false, true] {
            let (_d, paths) = msr_host(Some("Y\n"));
            let param = paths.path(KVM_REPORT_IGNORED_MSRS);
            let conf = paths.path(KVM_MODPROBE_PATH);

            let r = Rec::default();
            let rep = integrate(&paths, &r, &opts(ci, None)).unwrap();
            assert_eq!(
                rep.kvm_msr_reports,
                Some(MsrReports {
                    runtime: Change::Updated,
                    persisted: Change::Created,
                }),
                "ci={ci}"
            );
            assert!(rep.changed());
            assert_eq!(std::fs::read_to_string(&param).unwrap(), "N\n");
            assert_eq!(std::fs::read_to_string(&conf).unwrap(), KVM_MODPROBE_CONF);
            assert!(KVM_MODPROBE_CONF.ends_with("\noptions kvm report_ignored_msrs=0\n"));
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(&conf).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o644);
            assert!(
                !r.lines().iter().any(|l| l.contains("modprobe")),
                "takes effect at the next load: {:?}",
                r.lines()
            );

            let r = Rec::default();
            let rep = integrate(&paths, &r, &opts(ci, None)).unwrap();
            assert_eq!(
                rep.kvm_msr_reports,
                Some(MsrReports {
                    runtime: Change::Unchanged,
                    persisted: Change::Unchanged,
                })
            );
            assert!(!rep.changed(), "{rep:?}");
            assert!(r.lines().is_empty(), "{:?}", r.lines());
        }
    }

    /// Each half is checked on its own: a reboot turns the reports back on with the option still
    /// in place, and a hand-edited option is put back while the module stays quiet.
    #[test]
    fn msr_reports_repair_whichever_half_drifted() {
        let (_d, paths) = msr_host(Some("0"));
        let conf = paths.path(KVM_MODPROBE_PATH);
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            rep.kvm_msr_reports,
            Some(MsrReports {
                runtime: Change::Unchanged,
                persisted: Change::Created,
            }),
            "`0` already reads as off"
        );

        std::fs::write(&conf, "options kvm report_ignored_msrs=1\n").unwrap();
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            rep.kvm_msr_reports,
            Some(MsrReports {
                runtime: Change::Unchanged,
                persisted: Change::Updated,
            })
        );
        assert!(rep.changed());
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), KVM_MODPROBE_CONF);

        std::fs::write(paths.path(KVM_REPORT_IGNORED_MSRS), "Y\n").unwrap();
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            rep.kvm_msr_reports,
            Some(MsrReports {
                runtime: Change::Updated,
                persisted: Change::Unchanged,
            })
        );
        assert!(rep.changed());
    }

    /// No parameter (kvm not loaded, or arm64 KVM): nothing is written, not even the option.
    #[test]
    fn without_the_msr_parameter_nothing_is_written() {
        let (_d, paths) = msr_host(None);
        let rep = integrate(&paths, &Rec::default(), &opts(true, None)).unwrap();
        assert_eq!(rep.kvm_msr_reports, None);
        assert!(!paths.path(KVM_MODPROBE_PATH).exists());
        assert!(!paths.path(KVM_REPORT_IGNORED_MSRS).exists());
    }

    #[test]
    fn an_unwritable_msr_option_is_an_io_error() {
        let (_d, paths) = msr_host(Some("Y\n"));
        // `etc/modprobe.d` is a file, so the option's directory can't be created.
        std::fs::write(paths.path("etc/modprobe.d"), "").unwrap();
        let e = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap_err();
        assert!(e.to_string().contains("modprobe.d"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_msr_parameter_is_an_io_error() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let param = d.path().join("report_ignored_msrs");
        std::fs::write(&param, "Y\n").unwrap();
        std::fs::set_permissions(&param, std::fs::Permissions::from_mode(0o444)).unwrap();
        match quiet_msr_parameter(&param) {
            Err(e) => assert!(e.to_string().contains("report_ignored_msrs"), "{e}"),
            // Root ignores the mode bits; the write then succeeds.
            Ok(c) => assert_eq!(c, Some(Change::Updated)),
        }
    }

    #[test]
    fn without_ci_there_is_no_udev_rule_and_root_is_never_added() {
        let d = tempfile::tempdir().unwrap();
        let paths = SystemPaths {
            sysroot: d.path().to_path_buf(),
        };
        let r = Rec::default();
        let rep = integrate(&paths, &r, &opts(false, Some("root"))).unwrap();
        assert_eq!(rep.udev_rule, None);
        assert_eq!(rep.member_added, None);
        assert!(!paths.path(UDEV_RULE_PATH).exists());
        assert_eq!(
            r.lines(),
            [
                "groupadd -f --system propel",
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket"
            ]
        );
    }

    #[test]
    fn a_changed_unit_is_updated_and_reloaded() {
        let d = tempfile::tempdir().unwrap();
        let paths = SystemPaths {
            sysroot: d.path().to_path_buf(),
        };
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "propel:x:990:\n").unwrap();
        integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        let mut o = opts(false, None);
        o.exe = PathBuf::from("/opt/propel/bin/propel");
        let r = Rec::default();
        let rep = integrate(&paths, &r, &o).unwrap();
        assert_eq!(rep.units, Change::Updated);
        assert_eq!(
            r.lines(),
            [
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket",
                "systemctl try-restart propel.service"
            ]
        );
        assert_eq!(
            ensure_file(&paths.path(SOCKET_PATH), &socket_unit(), 0o644).unwrap(),
            Change::Unchanged
        );
    }

    /// A failed activation puts the files back, so the next run sees the change and retries it.
    #[test]
    fn a_failed_reload_rolls_its_files_back() {
        let d = tempfile::tempdir().unwrap();
        let paths = SystemPaths {
            sysroot: d.path().to_path_buf(),
        };
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "propel:x:990:\n").unwrap();
        let e = integrate(&paths, &Rec::failing(&["udevadm"]), &opts(true, None)).unwrap_err();
        assert!(
            e.to_string().contains("udevadm ") && e.to_string().ends_with(" failed"),
            "{e}"
        );
        assert!(!paths.path(UDEV_RULE_PATH).exists(), "a created rule is removed");

        // Units: an update is reverted to the old content, a creation removed.
        integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        let old = std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap();
        let mut o = opts(false, None);
        o.exe = PathBuf::from("/opt/propel/bin/propel");
        let e = integrate(&paths, &Rec::failing(&["systemctl"]), &o).unwrap_err();
        assert!(
            e.to_string().contains("systemctl ") && e.to_string().ends_with(" failed"),
            "{e}"
        );
        assert_eq!(std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap(), old);
        assert_eq!(
            std::fs::read_to_string(paths.path(SOCKET_PATH)).unwrap(),
            socket_unit(),
            "an unchanged file is left alone"
        );
        let r = Rec::default();
        assert_eq!(integrate(&paths, &r, &o).unwrap().units, Change::Updated);
        assert_eq!(
            r.lines(),
            [
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket",
                "systemctl try-restart propel.service"
            ],
            "retried"
        );
    }

    #[test]
    fn the_socket_unit_serves_the_group() {
        let u = socket_unit();
        assert!(u.contains(&format!("ListenStream={DAEMON_SOCKET}\n")));
        assert!(u.contains(&format!("SocketGroup={GROUP}\n")));
        assert!(RealRunner.run(&[]).is_err());
    }

    #[test]
    fn command_failures_propagate() {
        let d = tempfile::tempdir().unwrap();
        let paths = SystemPaths {
            sysroot: d.path().to_path_buf(),
        };
        let r = Rec::failing(&["groupadd"]);
        let e = integrate(&paths, &r, &opts(false, None)).unwrap_err();
        assert!(e.to_string().contains("groupadd ") && e.to_string().ends_with(" failed"));
    }

    #[test]
    fn real_runner_reports_exit_status_and_spawn_errors() {
        assert!(RealRunner.run(&["true"]).is_ok());
        let e = RealRunner.run(&["false"]).unwrap_err();
        assert!(e.to_string().contains("false failed"), "{e}");
        let e = RealRunner.run(&["propel-definitely-not-a-command"]).unwrap_err();
        assert_eq!(e.exit_code(), 8);
        assert!(
            e.to_string()
                .contains("`propel-definitely-not-a-command` is not installed"),
            "{e}"
        );
        // Present but not executable: an internal error naming it.
        let e = RealRunner.run(&["/etc/hosts"]).unwrap_err();
        assert!(e.to_string().contains("run /etc/hosts:"), "{e}");
        assert_eq!(
            SystemPaths::default().path("etc/group"),
            PathBuf::from("/etc/group")
        );
    }
}
