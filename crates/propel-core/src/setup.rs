//! `propel setup` host integration on Linux (spec §5.1): the `propel` group, the KVM udev rule
//! (`--ci`), and the systemd service + socket units. Every step compares before it writes and
//! runs its reload command only on a change, so a second `setup` touches nothing.
//!
//! Paths are rooted at [`SystemPaths::sysroot`] (`/` for real) and commands go through
//! [`Runner`], so the whole flow is tested against a temp dir and a recording runner.

use crate::PropelError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const GROUP: &str = "propel";
pub const UDEV_RULE_PATH: &str = "etc/udev/rules.d/99-propel-kvm.rules";
pub const SERVICE_PATH: &str = "etc/systemd/system/propel.service";
pub const SOCKET_PATH: &str = "etc/systemd/system/propel.socket";

/// The standard hosted-runner rule: `/dev/kvm` usable by every user (CI only).
pub const UDEV_RULE: &str = "# Installed by `propel setup --ci`: let every user open /dev/kvm on this CI runner.\n\
KERNEL==\"kvm\", GROUP=\"kvm\", MODE=\"0666\", OPTIONS+=\"static_node=kvm\"\n";

pub const SOCKET_UNIT: &str = "\
# Installed by `propel setup`.
[Unit]
Description=Propel daemon API socket

[Socket]
ListenStream=/run/propel/propel.sock
SocketUser=root
SocketGroup=propel
SocketMode=0660
DirectoryMode=0755

[Install]
WantedBy=sockets.target
";

/// The service unit for the daemon at `exe` (spec §3.2: delegated cgroup, `KillMode=mixed`,
/// 15 s stop timeout).
pub fn service_unit(exe: &Path) -> String {
    format!(
        "\
# Installed by `propel setup`.
[Unit]
Description=Propel microVM daemon
Requires=propel.socket
After=propel.socket network-online.target

[Service]
Type=simple
ExecStart={} serve
Delegate=yes
KillMode=mixed
TimeoutStopSec=15
Restart=on-failure
StateDirectory=propel
RuntimeDirectory=propel
RuntimeDirectoryPreserve=yes

[Install]
WantedBy=multi-user.target
",
        exe.display()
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

impl Runner for RealRunner {
    fn run(&self, argv: &[&str]) -> crate::Result<()> {
        let (prog, args) = argv.split_first().expect("argv has a program");
        let out = Command::new(prog)
            .args(args)
            .output()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => PropelError::EnvUnsupported {
                    message: format!(
                        "`{prog}` is not installed; propel setup needs shadow-utils, udev and systemd"
                    ),
                    remedy: Some(format!(
                        "install the package that provides `{prog}`, or run Propel on a systemd host"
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemReport {
    pub group: Change,
    /// A user newly added to the `propel` group.
    pub member_added: Option<String>,
    /// `None` without `--ci`.
    pub udev_rule: Option<Change>,
    pub units: Change,
}

impl SystemReport {
    pub fn changed(&self) -> bool {
        self.group.changed()
            || self.member_added.is_some()
            || self.udev_rule.is_some_and(Change::changed)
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

/// Writes `content` to `path` unless it already holds exactly that.
pub fn ensure_file(path: &Path, content: &str, mode: u32) -> crate::Result<Change> {
    let io = |e: std::io::Error| PropelError::Internal(format!("write {}: {e}", path.display()));
    let change = match std::fs::read_to_string(path) {
        Ok(cur) if cur == content => return Ok(Change::Unchanged),
        Ok(_) => Change::Updated,
        Err(_) => Change::Created,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let tmp = path.with_extension("propel-tmp");
    std::fs::write(&tmp, content).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).map_err(io)?;
    }
    std::fs::rename(&tmp, path).map_err(io)?;
    Ok(change)
}

/// Applies the host integration. Idempotent.
pub fn integrate(paths: &SystemPaths, run: &dyn Runner, o: &IntegrateOptions) -> crate::Result<SystemReport> {
    let etc_group = std::fs::read_to_string(paths.path("etc/group")).unwrap_or_default();
    let member = o.member.as_deref().filter(|u| !u.is_empty() && *u != "root");
    let (exists, is_member) = group_membership(&etc_group, GROUP, member);
    let group = if exists {
        Change::Unchanged
    } else {
        run.run(&["groupadd", "--system", GROUP])?;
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
        let c = ensure_file(&paths.path(UDEV_RULE_PATH), UDEV_RULE, 0o644)?;
        if c.changed() {
            run.run(&["udevadm", "control", "--reload-rules"])?;
            run.run(&["udevadm", "trigger", "--name-match=kvm"])?;
            run.run(&["udevadm", "settle"])?;
        }
        Some(c)
    } else {
        None
    };

    let s = ensure_file(&paths.path(SERVICE_PATH), &service_unit(&o.exe), 0o644)?;
    let k = ensure_file(&paths.path(SOCKET_PATH), SOCKET_UNIT, 0o644)?;
    let units = match (s, k) {
        (Change::Unchanged, Change::Unchanged) => Change::Unchanged,
        (Change::Created, Change::Created) => Change::Created,
        _ => Change::Updated,
    };
    if units.changed() {
        // Installed, not enabled: the daemon itself arrives in M4.
        run.run(&["systemctl", "daemon-reload"])?;
    }
    Ok(SystemReport {
        group,
        member_added,
        udev_rule,
        units,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Rec(RefCell<Vec<String>>, Option<&'static str>);
    impl Runner for Rec {
        fn run(&self, argv: &[&str]) -> crate::Result<()> {
            self.0.borrow_mut().push(argv.join(" "));
            if self.1.is_some_and(|f| argv[0] == f) {
                return Err(PropelError::Internal(format!("{} failed", argv[0])));
            }
            Ok(())
        }
    }

    fn opts(ci: bool, member: Option<&str>) -> IntegrateOptions {
        IntegrateOptions {
            ci,
            exe: PathBuf::from("/usr/local/bin/propel"),
            member: member.map(str::to_owned),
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
                units: Change::Created,
            }
        );
        assert!(rep.changed());
        assert_eq!(
            *r.0.borrow(),
            [
                "groupadd --system propel",
                "usermod -aG propel runner",
                "udevadm control --reload-rules",
                "udevadm trigger --name-match=kvm",
                "udevadm settle",
                "systemctl daemon-reload"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(paths.path(UDEV_RULE_PATH)).unwrap(),
            UDEV_RULE
        );
        let svc = std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap();
        assert!(svc.contains("ExecStart=/usr/local/bin/propel serve\n"));
        assert!(
            svc.contains("Delegate=yes")
                && svc.contains("KillMode=mixed")
                && svc.contains("TimeoutStopSec=15")
        );
        assert_eq!(
            std::fs::read_to_string(paths.path(SOCKET_PATH)).unwrap(),
            SOCKET_UNIT
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(paths.path(SOCKET_PATH))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o644);
        }

        // The group now exists with the member (what groupadd/usermod would have done).
        std::fs::write(paths.path("etc/group"), "root:x:0:\npropel:x:990:runner\n").unwrap();
        let r2 = Rec::default();
        let rep2 = integrate(&paths, &r2, &opts(true, Some("runner"))).unwrap();
        assert!(!rep2.changed(), "{rep2:?}");
        assert!(r2.0.borrow().is_empty(), "{:?}", r2.0.borrow());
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
            *r.0.borrow(),
            ["groupadd --system propel", "systemctl daemon-reload"]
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
        assert_eq!(*r.0.borrow(), ["systemctl daemon-reload"]);
        assert_eq!(
            ensure_file(&paths.path(SOCKET_PATH), SOCKET_UNIT, 0o644).unwrap(),
            Change::Unchanged
        );
    }

    #[test]
    fn command_failures_propagate() {
        let d = tempfile::tempdir().unwrap();
        let paths = SystemPaths {
            sysroot: d.path().to_path_buf(),
        };
        let r = Rec(RefCell::default(), Some("groupadd"));
        let e = integrate(&paths, &r, &opts(false, None)).unwrap_err();
        assert!(e.to_string().contains("groupadd failed"));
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
