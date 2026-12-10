//! Per-instance cgroup v2 placement (spec §3.2), optional: without a writable cgroup2 hierarchy
//! Propel degrades to PDEATHSIG + PID tracking.
//!
//! Instances live in `<root>/propel/instances/<id>`. Cleanup is `cgroup.kill` (Linux ≥ 5.14),
//! falling back to SIGKILL of every pid in `cgroup.procs`, then `rmdir` once the cgroup is empty.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";
pub const BASE: &str = "propel/instances";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceCgroup {
    pub path: PathBuf,
}

impl InstanceCgroup {
    /// Creates the instance cgroup. This is also the availability probe: an `Err` (no cgroup2
    /// mount at `root`, or no permission to create in it) means "run without one" — attempting
    /// the create, rather than checking first, has no window between check and use.
    pub fn create(root: &Path, id: &str) -> io::Result<InstanceCgroup> {
        if !root.join("cgroup.controllers").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is not a cgroup2 mount", root.display()),
            ));
        }
        let cg = InstanceCgroup::of(root, id);
        std::fs::create_dir_all(&cg.path)?;
        Ok(cg)
    }

    /// Instance `id`'s cgroup under `root`, whether or not it exists.
    pub fn of(root: &Path, id: &str) -> InstanceCgroup {
        InstanceCgroup {
            path: root.join(BASE).join(id),
        }
    }

    pub fn procs(&self) -> Vec<i32> {
        std::fs::read_to_string(self.path.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    /// Kills everything inside and removes the cgroup; waits up to `timeout` for it to empty.
    pub fn destroy(&self, timeout: Duration) -> io::Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let kill = self.path.join("cgroup.kill");
        if !kill.is_file() || std::fs::write(&kill, "1").is_err() {
            for pid in self.procs() {
                // SAFETY: plain kill of a pid listed in our own cgroup.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let t0 = Instant::now();
        loop {
            match std::fs::remove_dir(&self.path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) if t0.elapsed() >= timeout => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

/// Every leftover instance cgroup (reconcile: a crashed daemon's VMs).
pub fn leftovers(root: &Path) -> Vec<InstanceCgroup> {
    let Ok(rd) = std::fs::read_dir(root.join(BASE)) else {
        return vec![];
    };
    let mut v: Vec<_> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| InstanceCgroup { path: e.path() })
        .collect();
    v.sort_by(|a, b| a.path.cmp(&b.path));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain directory stands in for cgroupfs: `create`, `procs`, `leftovers` and the rmdir
    /// path behave the same; the kill fallback reads `cgroup.procs`.
    #[test]
    fn lifecycle_on_a_stand_in_hierarchy() {
        let d = tempfile::tempdir().unwrap();
        let e = InstanceCgroup::create(d.path(), "ins_a").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert!(
            !d.path().join(BASE).exists(),
            "nothing is created without a cgroup2 mount"
        );
        std::fs::write(d.path().join("cgroup.controllers"), "").unwrap();
        let cg = InstanceCgroup::create(d.path(), "ins_a").unwrap();
        assert_eq!(cg.path, d.path().join("propel/instances/ins_a"));
        assert_eq!(cg.procs(), Vec::<i32>::new());
        InstanceCgroup::create(d.path(), "ins_b").unwrap();
        assert_eq!(leftovers(d.path()).len(), 2);
        // A real cgroup dir only holds kernel files; rmdir of a non-empty stand-in fails until
        // the timeout.
        std::fs::write(cg.path.join("cgroup.procs"), "999999999\nx\n").unwrap();
        assert_eq!(cg.procs(), vec![999_999_999]);
        assert!(cg.destroy(Duration::from_millis(20)).is_err());
        std::fs::remove_file(cg.path.join("cgroup.procs")).unwrap();
        // With `cgroup.kill` present (Linux >= 5.14) it is written instead of signalling pids.
        std::fs::write(cg.path.join("cgroup.kill"), "").unwrap();
        assert!(cg.destroy(Duration::from_millis(20)).is_err());
        assert_eq!(std::fs::read_to_string(cg.path.join("cgroup.kill")).unwrap(), "1");
        std::fs::remove_file(cg.path.join("cgroup.kill")).unwrap();
        cg.destroy(Duration::from_secs(1)).unwrap();
        cg.destroy(Duration::from_secs(1)).unwrap(); // already gone
        assert_eq!(leftovers(d.path()).len(), 1);
        assert!(leftovers(&d.path().join("nope")).is_empty());
    }

    #[test]
    fn an_unwritable_hierarchy_is_an_error_not_a_panic() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("cgroup.controllers"), "").unwrap();
        // `propel` exists as a file, so `propel/instances` can't be created.
        std::fs::write(d.path().join("propel"), "").unwrap();
        assert!(InstanceCgroup::create(d.path(), "ins_a").is_err());
    }
}
