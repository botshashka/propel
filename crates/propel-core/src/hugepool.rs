//! The 2 MiB hugepage pool (spec §3.3): its page size, the arithmetic every grow and release
//! uses, and the sysfs knobs behind it.
//!
//! Propel grows the pool for a hot file and records how many pages it added (`grown`), so a
//! release hands back only what Propel grew and nothing uses, never an administrator's
//! boot-time reservation. Callers serialize grow/create/release through one host-wide lock (the
//! hot tier's), so two builds never both see the same free pages.

use crate::{PropelError, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// `propel serve --hugepages static`: the pool is the host's boot-time reservation; Propel never
/// writes `nr_hugepages` and admits against what is free.
static STATIC: AtomicBool = AtomicBool::new(false);

/// Sets the process's pool policy (the daemon, once at startup).
pub fn set_static(on: bool) {
    STATIC.store(on, Ordering::SeqCst);
}

pub fn is_static() -> bool {
    STATIC.load(Ordering::SeqCst)
}

/// One hugetlb page.
pub const PAGE_BYTES: u64 = crate::backing::HUGEPAGE_MIB << 20;

/// Pages a file of `bytes` takes on hugetlbfs.
pub fn pages_for_bytes(bytes: u64) -> u64 {
    bytes.div_ceil(PAGE_BYTES)
}

/// Pages the regular files directly in `dir` take on hugetlbfs: what Propel's hot snapshots hold
/// in its mount (each file's pages are allocated or reserved). 0 when `dir` can't be read.
pub fn files_pages(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(std::fs::Metadata::is_file)
                .map(|m| pages_for_bytes(m.len()))
                .sum()
        })
        .unwrap_or(0)
}

/// Pages a new mapping can take: `free_hugepages` still counts the pages reserved by mappings
/// that haven't faulted them yet (every unwritten page of a hot file), so those are taken.
pub fn usable(free: u64, resv: u64) -> u64 {
    free.saturating_sub(resv)
}

/// The `nr_hugepages` to write so `need` pages are usable with `slack` to spare: `None` when
/// `need` already is.
pub fn grow_target(total: u64, usable: u64, need: u64, slack: u64) -> Option<u64> {
    (usable < need).then(|| total - usable.min(total) + need + slack)
}

/// The pool's sysfs directory and the file recording how many pages Propel grew it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    pub sysfs: PathBuf,
    pub grown_file: PathBuf,
    /// The static policy ([`set_static`]): never grown or shrunk.
    pub fixed: bool,
}

impl Pool {
    /// The host's 2 MiB pool, with Propel's record under `run_dir`.
    pub fn host(run_dir: &Path) -> Pool {
        Pool {
            sysfs: PathBuf::from(crate::probe::HUGEPAGES_2M_SYSFS),
            grown_file: run_dir.join("hugepages.grown"),
            fixed: is_static(),
        }
    }

    fn read(&self, name: &str) -> Result<u64> {
        let p = self.sysfs.join(name);
        std::fs::read_to_string(&p)
            .map_err(|e| PropelError::io("read", &p, e))?
            .trim()
            .parse()
            .map_err(|e| PropelError::Internal(format!("{}: {e}", p.display())))
    }

    fn set_total(&self, n: u64) -> Result<()> {
        let p = self.sysfs.join("nr_hugepages");
        std::fs::write(&p, n.to_string()).map_err(|e| PropelError::io("write", &p, e))
    }

    pub fn total(&self) -> Result<u64> {
        self.read("nr_hugepages")
    }

    pub fn usable(&self) -> Result<u64> {
        Ok(usable(self.read("free_hugepages")?, self.read("resv_hugepages")?))
    }

    /// Pages Propel added and hasn't handed back (0 when nothing is recorded).
    pub fn grown(&self) -> u64 {
        std::fs::read_to_string(&self.grown_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    fn set_grown(&self, n: u64) -> Result<()> {
        crate::fsx::write_atomic(&self.grown_file, n.to_string().as_bytes(), 0o644)
    }

    /// Grows the pool until `need()` pages are usable (plus `slack`), reading the grant back: a
    /// short pool (fragmentation) is `capacity_exhausted` with the pool restored, never a
    /// partial grant.
    ///
    /// `need` is evaluated before each read of the free count, because it includes what running
    /// VMs may still fault in, and they keep faulting: a page one of them takes leaves the free
    /// count and its outstanding promise together, so a need computed *before* the read is never
    /// short — while one computed before the grow and checked after it would be (a VM faulting
    /// in the meantime looks like a short grant).
    ///
    /// Under the static policy ([`Pool::fixed`]) it never grows: `need()` must fit what is usable.
    pub fn ensure_usable(&self, need: impl Fn() -> u64, slack: u64) -> Result<()> {
        let want = need();
        let (total, free) = (self.total()?, self.usable()?);
        if self.fixed {
            return if free >= want {
                Ok(())
            } else {
                Err(PropelError::CapacityExhausted {
                    resource: format!(
                        "2 MiB hugepages (the static pool of {total} is short; reserve more with hugepages= at boot)"
                    ),
                    need: want,
                    available: free,
                    retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
                })
            };
        }
        let Some(target) = grow_target(total, free, want, slack) else {
            return Ok(());
        };
        self.set_total(target)?;
        let granted = self.total()?;
        let need = need();
        let free_now = self.usable()?;
        if free_now < need {
            let _ = self.set_total(total);
            return Err(PropelError::CapacityExhausted {
                resource: format!("2 MiB hugepages (the pool grew to {granted} of {target} requested)"),
                need,
                available: free_now,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            });
        }
        self.set_grown(self.grown() + granted.saturating_sub(total))
    }

    /// Hands back every page Propel grew that nothing uses now (after a hot file is removed or
    /// an instance is gone), keeping `keep` usable: what live instances were promised and haven't
    /// consumed yet ([`crate::instance::outstanding`]). Best effort; nothing under the static
    /// policy.
    pub fn release(&self, keep: u64) {
        let grown = self.grown();
        if grown == 0 || self.fixed {
            return;
        }
        if let (Ok(total), Ok(free)) = (self.total(), self.usable()) {
            let back = grown.min(free.saturating_sub(keep)).min(total);
            if back > 0 && self.set_total(total - back).is_ok() {
                // The kernel may keep pages it can't free yet (surplus): count what went.
                let went = self.total().map_or(0, |now| total.saturating_sub(now));
                let _ = self.set_grown(grown - went.min(grown));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sysfs stand-in: plain files, so writing `nr_hugepages` grants nothing by itself.
    fn fake(total: u64, free: u64, resv: u64) -> (tempfile::TempDir, Pool) {
        let d = tempfile::tempdir().unwrap();
        let sysfs = d.path().join("sysfs");
        std::fs::create_dir(&sysfs).unwrap();
        for (f, v) in [
            ("nr_hugepages", total),
            ("free_hugepages", free),
            ("resv_hugepages", resv),
        ] {
            std::fs::write(sysfs.join(f), format!("{v}\n")).unwrap();
        }
        let pool = Pool {
            sysfs,
            grown_file: d.path().join("run/hugepages.grown"),
            fixed: false,
        };
        (d, pool)
    }

    #[cfg(unix)]
    fn set(p: &Pool, f: &str, v: u64) {
        std::fs::write(p.sysfs.join(f), v.to_string()).unwrap();
    }

    #[test]
    fn arithmetic() {
        assert_eq!(PAGE_BYTES, 2 << 20);
        assert_eq!(pages_for_bytes(0), 0);
        assert_eq!(pages_for_bytes(1), 1);
        assert_eq!(pages_for_bytes(PAGE_BYTES * 3), 3);
        assert_eq!(usable(10, 4), 6);
        assert_eq!(usable(2, 4), 0, "never negative");
        assert_eq!(grow_target(100, 50, 40, 0), None, "already usable");
        assert_eq!(grow_target(100, 10, 40, 0), Some(130));
        assert_eq!(grow_target(100, 10, 40, 64), Some(194));
        assert_eq!(grow_target(0, 0, 3, 0), Some(3));
        assert_eq!(
            Pool::host(Path::new("/run/propel")).grown_file,
            Path::new("/run/propel/hugepages.grown")
        );
    }

    #[cfg(unix)]
    #[test]
    fn files_pages_counts_whole_pages_of_regular_files_only() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(files_pages(d.path()), 0);
        assert_eq!(files_pages(&d.path().join("missing")), 0);
        std::fs::File::create(d.path().join("a.mem"))
            .unwrap()
            .set_len(1024 * PAGE_BYTES)
            .unwrap();
        std::fs::File::create(d.path().join("b.mem.tmp"))
            .unwrap()
            .set_len(PAGE_BYTES + 1)
            .unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(d.path().join("a.mem"), d.path().join("link")).unwrap();
        assert_eq!(
            files_pages(d.path()),
            1024 + 2,
            "a directory or a symlink holds none"
        );
    }

    #[test]
    fn a_pool_with_room_is_left_alone() {
        let (_d, p) = fake(2048, 2048, 0);
        p.ensure_usable(|| 1024, 64).unwrap();
        assert_eq!(p.total().unwrap(), 2048);
        assert_eq!(p.grown(), 0);
        // A release hands back nothing it didn't grow: the administrator's pool stays.
        p.release(0);
        assert_eq!(p.total().unwrap(), 2048);
    }

    #[test]
    fn reserved_pages_are_taken() {
        let (_d, p) = fake(10, 10, 8);
        assert_eq!(p.usable().unwrap(), 2);
        let e = p.ensure_usable(|| 4, 0).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    }

    #[test]
    fn a_short_grant_is_capacity_exhausted_with_the_pool_restored() {
        // Plain files: the write "succeeds" but no page becomes free.
        let (_d, p) = fake(4, 0, 0);
        let e = p.ensure_usable(|| 3, 64).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
        assert!(e.to_string().contains("grew to 71 of 71 requested"), "{e}");
        assert_eq!(p.total().unwrap(), 4, "restored");
        assert_eq!(p.grown(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn grows_are_recorded_and_releases_hand_back_only_unused_grown_pages() {
        // `free_hugepages` linked to `nr_hugepages`: a write grants every page at once, and
        // `resv_hugepages` stands for the pages in use.
        let (_d, p) = fake(100, 0, 100);
        std::fs::remove_file(p.sysfs.join("free_hugepages")).unwrap();
        std::os::unix::fs::symlink("nr_hugepages", p.sysfs.join("free_hugepages")).unwrap();
        p.ensure_usable(|| 50, 0).unwrap();
        assert_eq!((p.total().unwrap(), p.grown()), (150, 50));
        // 30 of the grown pages are now in use (a hot file): only 20 go back.
        set(&p, "resv_hugepages", 130);
        p.release(0);
        assert_eq!((p.total().unwrap(), p.grown()), (130, 30));
        // Live instances' unconsumed promises stay usable: of 30 free grown pages, 10 go.
        set(&p, "resv_hugepages", 100);
        p.release(20);
        assert_eq!((p.total().unwrap(), p.grown()), (120, 20));
        p.release(0);
        assert_eq!((p.total().unwrap(), p.grown()), (100, 0), "back to the baseline");
        p.release(0);
        assert_eq!(p.total().unwrap(), 100);
    }

    #[cfg(unix)]
    #[test]
    fn a_vm_faulting_during_the_grow_is_not_a_short_grant() {
        // 100 pages in use; this admission needs 50 plus 40 a running VM was promised.
        let (_d, p) = fake(100, 0, 100);
        std::fs::remove_file(p.sysfs.join("free_hugepages")).unwrap();
        std::os::unix::fs::symlink("nr_hugepages", p.sysfs.join("free_hugepages")).unwrap();
        let calls = std::cell::Cell::new(0);
        let need = || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                90
            } else {
                // While the pool grew, the VM faulted 30 of its 40 pages in: they left the free
                // count, and its promise shrank with them.
                set(&p, "resv_hugepages", 130);
                60
            }
        };
        p.ensure_usable(need, 0).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!((p.total().unwrap(), p.usable().unwrap()), (190, 60));
    }

    #[test]
    fn unreadable_sysfs_is_an_error() {
        let p = Pool {
            sysfs: PathBuf::from("/nonexistent/hugepages"),
            grown_file: PathBuf::from("/nonexistent/grown"),
            fixed: false,
        };
        assert!(p.total().is_err());
        assert!(p.usable().is_err());
        assert!(p.ensure_usable(|| 1, 0).is_err());
        assert_eq!(p.grown(), 0);
        p.release(0);
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("nr_hugepages"), "x").unwrap();
        let p = Pool {
            sysfs: d.path().to_path_buf(),
            grown_file: d.path().join("g"),
            fixed: false,
        };
        assert!(p.total().unwrap_err().to_string().contains("nr_hugepages"));
    }

    #[test]
    fn a_static_pool_is_never_written_and_admits_what_is_free() {
        let (_d, mut p) = fake(100, 40, 10);
        p.fixed = true;
        p.ensure_usable(|| 30, 64).unwrap();
        let e = p.ensure_usable(|| 31, 64).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
        assert!(e.to_string().contains("static pool of 100"), "{e}");
        assert_eq!(p.total().unwrap(), 100, "never written");
        std::fs::create_dir_all(p.grown_file.parent().unwrap()).unwrap();
        std::fs::write(&p.grown_file, "50").unwrap();
        p.release(0);
        assert_eq!(p.total().unwrap(), 100, "nor shrunk");
        assert!(!is_static());
        assert!(!Pool::host(Path::new("/run/propel")).fixed);
    }
}
