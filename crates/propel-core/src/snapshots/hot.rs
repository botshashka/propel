//! The hot tier (spec §5.4 step 8, §6.2): the snapshot's guest memory where a restore maps it.
//!
//! - **hugetlbfs** (hugetlb backing): `/run/propel/hugetlbfs/<id>.mem`, filled through a shared
//!   `mmap` — hugetlbfs has no `write(2)` — with the pool grown first and read back, never
//!   overcommitted ([`crate::hugepool`]).
//! - **tmpfs** (UFFD backing): `/run/propel/shm/hot/<id>.mem`; from staging it is a `rename`.
//!
//! All-zero 2 MiB pages are never written (a fresh hot file reads as zeros), which is also how
//! `nonzero_bytes` is counted.

use crate::chunks::{fill, is_zero};
use crate::manifest::HotKind;
use crate::{PropelError, Result};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The hot tier's page: one hugetlb page.
pub const PAGE: u64 = crate::hugepool::PAGE_BYTES;

/// A hot-tier file being filled. Dropping it unfinished leaves a partial file for the caller's
/// cleanup guard to remove.
#[derive(Debug)]
pub struct HotFile {
    path: PathBuf,
    len: u64,
    inner: Inner,
}

#[derive(Debug)]
enum Inner {
    File(std::fs::File),
    #[cfg(target_os = "linux")]
    Map(linux::Mapping),
}

impl HotFile {
    /// Creates (replacing) the hot file of `len` bytes, zero-filled.
    pub fn create(kind: &HotKind, path: &Path, len: u64) -> Result<HotFile> {
        let io = |e| PropelError::io("create", path, e);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let _ = std::fs::remove_file(path);
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(io)?;
        let inner = match kind {
            HotKind::Tmpfs => {
                f.set_len(len).map_err(io)?;
                Inner::File(f)
            }
            #[cfg(target_os = "linux")]
            HotKind::Hugetlbfs => {
                if !len.is_multiple_of(PAGE) {
                    return Err(PropelError::Internal(format!(
                        "a hugetlbfs file must be a multiple of 2 MiB, not {len} bytes"
                    )));
                }
                f.set_len(len).map_err(io)?;
                Inner::Map(linux::Mapping::shared(f, len as usize).map_err(io)?)
            }
            other => {
                return Err(PropelError::EnvUnsupported {
                    message: format!("hot tier {:?} needs Linux", other.as_str()),
                    remedy: None,
                });
            }
        };
        Ok(HotFile {
            path: path.to_path_buf(),
            len,
            inner,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `data` at `off` (within the file).
    pub fn write_at(&mut self, off: u64, data: &[u8]) -> Result<()> {
        if off + data.len() as u64 > self.len {
            return Err(PropelError::Internal(format!(
                "write of {} bytes at {off} is beyond the {}-byte hot file",
                data.len(),
                self.len
            )));
        }
        match &mut self.inner {
            Inner::File(f) => {
                use std::os::unix::fs::FileExt;
                f.write_all_at(data, off)
                    .map_err(|e| PropelError::io("write", &self.path, e))
            }
            #[cfg(target_os = "linux")]
            Inner::Map(m) => {
                m.slice_mut()[off as usize..off as usize + data.len()].copy_from_slice(data);
                Ok(())
            }
        }
    }

    /// Flushes and closes it.
    pub fn finish(self) -> Result<PathBuf> {
        match self.inner {
            Inner::File(f) => f.sync_all().map_err(|e| PropelError::io("sync", &self.path, e))?,
            #[cfg(target_os = "linux")]
            Inner::Map(m) => drop(m),
        }
        Ok(self.path)
    }
}

/// What installing a hot tier did.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HotInstall {
    pub path: PathBuf,
    pub bytes: u64,
    pub nonzero_bytes: u64,
    pub ms: f64,
}

/// Reads `src` page by page, calling `page(off, data)` for every non-zero page. Returns the
/// file's length and the non-zero bytes.
pub fn scan_pages(src: &Path, mut page: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<(u64, u64)> {
    let mut f = std::fs::File::open(src).map_err(|e| PropelError::io("read", src, e))?;
    let mut buf = vec![0u8; PAGE as usize];
    let (mut off, mut nonzero) = (0u64, 0u64);
    loop {
        let n = fill(&mut f, &mut buf).map_err(|e| PropelError::io("read", src, e))?;
        if n == 0 {
            break;
        }
        if !is_zero(&buf[..n]) {
            nonzero += n as u64;
            page(off, &buf[..n])?;
        }
        off += n as u64;
        if n < buf.len() {
            break;
        }
    }
    Ok((off, nonzero))
}

/// Moves a snapshot's staging memory file into the hot tier at `dst` (removing the staging file).
/// A hugetlbfs file gets its pages from `env` first.
pub fn install(env: &dyn HotEnv, kind: &HotKind, staging_mem: &Path, dst: &Path) -> Result<HotInstall> {
    let t = Instant::now();
    let (bytes, nonzero_bytes) = match kind {
        HotKind::Tmpfs => {
            env.check(kind)?;
            let counted = scan_pages(staging_mem, |_, _| Ok(()))?;
            if let Some(dir) = dst.parent() {
                std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
            }
            std::fs::rename(staging_mem, dst).map_err(|e| PropelError::io("rename", staging_mem, e))?;
            counted
        }
        _ => {
            let len = std::fs::metadata(staging_mem)
                .map_err(|e| PropelError::io("read", staging_mem, e))?
                .len();
            let guard = crate::fsx::RemoveOnDrop::new(dst);
            let mut hot = env.create(kind, dst, len)?;
            let counted = scan_pages(staging_mem, |off, data| hot.write_at(off, data))?;
            hot.finish()?;
            guard.disarm();
            let _ = std::fs::remove_file(staging_mem);
            counted
        }
    };
    Ok(HotInstall {
        path: dst.to_path_buf(),
        bytes,
        nonzero_bytes,
        ms: crate::boot::ms(t.elapsed()),
    })
}

/// Whether a hot file is present with the snapshot's memory size.
pub fn present(path: &Path, bytes: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == bytes)
}

/// A mountinfo path field decoded: the kernel writes space, tab, newline and backslash as
/// `\040`, `\011`, `\012` and `\134`.
fn unescape_mountinfo(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .filter(|d| b[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match oct {
            Some(d) => {
                out.push(d.iter().fold(0u8, |acc, c| acc.wrapping_mul(8) + (c - b'0')));
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether `/proc/self/mountinfo` shows a `fstype` filesystem mounted exactly at `path` (which
/// must be canonical: mountinfo records the resolved path).
pub fn mounted(mountinfo: &str, path: &Path, fstype: &str) -> bool {
    let want = path.to_string_lossy();
    mountinfo.lines().any(|l| {
        // `id parent maj:min root mountpoint opts [optional…] - fstype source superopts`
        let mut halves = l.splitn(2, " - ");
        let (left, right) = (halves.next().unwrap_or(""), halves.next().unwrap_or(""));
        left.split(' ').nth(4).map(unescape_mountinfo).as_deref() == Some(want.as_ref())
            && right.split(' ').next() == Some(fstype)
    })
}

/// The host side of a hot tier: its filesystems, the room a hot file takes and giving it back.
pub trait HotEnv {
    /// Mounts the filesystems `kind` lives on (and the shm staging area). A mount hides whatever
    /// was written to its directory before, so this runs before anything is written there.
    fn mount(&self, kind: &HotKind) -> Result<()>;
    /// Fails unless `kind`'s filesystems are [`HotEnv::mount`]ed.
    fn check(&self, kind: &HotKind) -> Result<()>;
    /// Creates the zero-filled hot file `path` of `bytes`, making room for it first (the 2 MiB
    /// pool), atomically with respect to every other Propel process.
    fn create(&self, kind: &HotKind, path: &Path, bytes: u64) -> Result<HotFile>;
    /// A hot file of `kind` was removed: hand back what nothing uses now.
    fn release(&self, kind: &HotKind);
}

/// A [`HotEnv`] that does nothing: the tier directories are plain directories (tests, or a store
/// whose run dir is not the real `/run/propel`).
#[derive(Debug, Clone, Copy, Default)]
pub struct PlainDirs;

impl HotEnv for PlainDirs {
    fn mount(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn check(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn create(&self, kind: &HotKind, path: &Path, bytes: u64) -> Result<HotFile> {
        HotFile::create(kind, path, bytes)
    }
    fn release(&self, _: &HotKind) {}
}

/// The real host (root): `/run/propel/shm` and `/run/propel/hugetlbfs` are mounted before first
/// use, and the 2 MiB pool grows for each hugetlbfs hot file and shrinks back when one is
/// removed. Every step holds `/run/propel/hot.lock`, so concurrent builds never race a mount or
/// both count the same free pages.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub struct SystemHot {
    pub store: crate::store::Store,
}

#[cfg(target_os = "linux")]
impl SystemHot {
    fn host_lock(&self) -> Result<std::fs::File> {
        linux::lock_blocking(&self.store.run.join("hot.lock"))
    }

    fn pool(&self) -> crate::hugepool::Pool {
        crate::hugepool::Pool::host(&self.store.run)
    }
}

#[cfg(target_os = "linux")]
impl HotEnv for SystemHot {
    fn mount(&self, kind: &HotKind) -> Result<()> {
        let _l = self.host_lock()?;
        linux::ensure_runtime_mounts(&self.store, *kind == HotKind::Hugetlbfs)
    }
    fn check(&self, kind: &HotKind) -> Result<()> {
        linux::require_runtime_mounts(&self.store, *kind == HotKind::Hugetlbfs)
    }
    fn create(&self, kind: &HotKind, path: &Path, bytes: u64) -> Result<HotFile> {
        self.check(kind)?;
        if *kind != HotKind::Hugetlbfs {
            return HotFile::create(kind, path, bytes);
        }
        // Held until the mapping exists: its pages then count as reserved, not usable. Live
        // instances' unconsumed promises stay usable too (spec §3.3, T5).
        let _l = self.host_lock()?;
        let need = crate::hugepool::pages_for_bytes(bytes);
        let instances = self.store.instances();
        self.pool().ensure_usable(
            || need + crate::instance::linux::outstanding_here(&instances, None).0,
            crate::backing::POOL_SLACK_PAGES,
        )?;
        HotFile::create(kind, path, bytes)
    }
    fn release(&self, kind: &HotKind) {
        if *kind == HotKind::Hugetlbfs
            && let Ok(_l) = self.host_lock()
        {
            let (promised, _) = crate::instance::linux::outstanding_here(&self.store.instances(), None);
            self.pool().release(promised);
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    //! The hugetlbfs mapping, the 2 MiB pool and the `/run/propel` mounts (root).

    use super::mounted;
    use crate::{PropelError, Result};
    use std::path::Path;

    /// A shared, writable mapping of a whole file.
    #[derive(Debug)]
    pub struct Mapping {
        ptr: *mut u8,
        len: usize,
        _file: std::fs::File,
    }

    // SAFETY: the mapping is owned and only reached through `&mut self`.
    unsafe impl Send for Mapping {}

    impl Mapping {
        pub fn shared(f: std::fs::File, len: usize) -> std::io::Result<Mapping> {
            use std::os::fd::AsRawFd;
            // SAFETY: a fresh shared mapping of a file we own, of its full length.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Mapping {
                ptr: p.cast(),
                len,
                _file: f,
            })
        }

        pub fn slice_mut(&mut self) -> &mut [u8] {
            // SAFETY: `ptr` maps `len` bytes for as long as `self` lives.
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: unmapping exactly what `shared` mapped.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }

    /// An exclusive `flock` on `path` (created), waiting for any holder.
    pub fn lock_blocking(path: &Path) -> Result<std::fs::File> {
        Ok(crate::fsx::lock_file(path, true)?.expect("a blocking lock is always taken"))
    }

    fn mountinfo() -> String {
        std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
    }

    /// `path` resolved (it may be reached through a symlink such as `/var/run`): mountinfo
    /// records the resolved path.
    fn canonical(path: &Path) -> Result<std::path::PathBuf> {
        std::fs::create_dir_all(path).map_err(|e| PropelError::io("create", path, e))?;
        std::fs::canonicalize(path).map_err(|e| PropelError::io("resolve", path, e))
    }

    /// Mounts `fstype` at `path` unless it is already mounted there.
    pub fn ensure_mount(path: &Path, fstype: &str, data: &str) -> Result<()> {
        let path = &canonical(path)?;
        if mounted(&mountinfo(), path, fstype) {
            return Ok(());
        }
        let c = |s: &str| std::ffi::CString::new(s).expect("no NUL");
        let (src, target, ty, data) = (c("propel"), c(&path.to_string_lossy()), c(fstype), c(data));
        // SAFETY: plain mount(2) with NUL-terminated strings.
        let rc = unsafe {
            libc::mount(
                src.as_ptr(),
                target.as_ptr(),
                ty.as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                data.as_ptr().cast(),
            )
        };
        if rc != 0 {
            return Err(PropelError::io(
                &format!("mount {fstype} at"),
                path,
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }

    /// `/run/propel/shm` (tmpfs, half of RAM: staging + UFFD hot tier) and
    /// `/run/propel/hugetlbfs` (pagesize 2M).
    pub fn ensure_runtime_mounts(store: &crate::store::Store, hugetlb: bool) -> Result<()> {
        ensure_mount(&store.shm(), "tmpfs", "size=50%,mode=0755")?;
        if hugetlb {
            ensure_mount(&store.hugetlbfs(), "hugetlbfs", "pagesize=2M,mode=0755")?;
        }
        Ok(())
    }

    /// Fails unless [`ensure_runtime_mounts`] ran: mounting now would hide files already written.
    pub fn require_runtime_mounts(store: &crate::store::Store, hugetlb: bool) -> Result<()> {
        let info = mountinfo();
        let mut want = vec![(store.shm(), "tmpfs")];
        if hugetlb {
            want.push((store.hugetlbfs(), "hugetlbfs"));
        }
        let missing = |(p, t): &(std::path::PathBuf, &str)| {
            std::fs::canonicalize(p).map_or(true, |c| !mounted(&info, &c, t))
        };
        match want.into_iter().find(missing) {
            None => Ok(()),
            Some((p, t)) => Err(PropelError::internal(format!(
                "{} is not a {t} mount (mount the hot tier first)",
                p.display()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(d: &Path) -> PathBuf {
        // Page 0 data, page 1 zero, page 2 data, then a short non-zero tail.
        let mut v = vec![0u8; (3 * PAGE + 100) as usize];
        v[7] = 1;
        v[(2 * PAGE + 5) as usize] = 9;
        v[(3 * PAGE + 99) as usize] = 3;
        let p = d.join("mem");
        std::fs::write(&p, v).unwrap();
        p
    }

    #[test]
    fn a_tmpfs_install_renames_and_counts_nonzero_pages() {
        let d = tempfile::tempdir().unwrap();
        let src = image(d.path());
        let want = std::fs::read(&src).unwrap();
        let dst = d.path().join("hot/snp.mem");
        let r = install(&PlainDirs, &HotKind::Tmpfs, &src, &dst).unwrap();
        assert_eq!(r.bytes, want.len() as u64);
        assert_eq!(r.nonzero_bytes, 2 * PAGE + 100);
        assert!(!src.exists(), "staging is consumed");
        assert_eq!(std::fs::read(&dst).unwrap(), want);
        assert!(present(&dst, want.len() as u64));
        assert!(!present(&dst, 1));
        assert!(!present(&d.path().join("none"), 0));
    }

    #[test]
    fn hot_files_are_zero_filled_and_bounded() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x/hot.mem");
        let mut h = HotFile::create(&HotKind::Tmpfs, &p, 10).unwrap();
        h.write_at(2, b"ab").unwrap();
        assert!(h.write_at(9, b"ab").unwrap_err().to_string().contains("beyond"));
        assert_eq!(h.path(), p);
        h.finish().unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"\0\0ab\0\0\0\0\0\0");
        // Re-creating replaces it.
        HotFile::create(&HotKind::Tmpfs, &p, 3).unwrap().finish().unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"\0\0\0");
        let other = HotKind::from("ramfs");
        let e = HotFile::create(&other, &d.path().join("y"), 3).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
        assert!(scan_pages(&d.path().join("missing"), |_, _| Ok(())).is_err());
        assert!(install(&PlainDirs, &HotKind::Tmpfs, &d.path().join("missing"), &p).is_err());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn hugetlbfs_needs_linux() {
        let d = tempfile::tempdir().unwrap();
        let e = HotFile::create(&HotKind::Hugetlbfs, &d.path().join("h"), PAGE).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
    }

    /// A shared mapping of a regular file stands in for hugetlbfs (same code path).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_mapped_install_copies_nonzero_pages_through_the_mapping() {
        let d = tempfile::tempdir().unwrap();
        let mut v = std::fs::read(image(d.path())).unwrap();
        v.truncate((3 * PAGE) as usize);
        let src = d.path().join("mem2");
        std::fs::write(&src, &v).unwrap();
        let dst = d.path().join("huge/snp.mem");
        let r = install(&PlainDirs, &HotKind::Hugetlbfs, &src, &dst).unwrap();
        assert_eq!((r.bytes, r.nonzero_bytes), (3 * PAGE, 2 * PAGE));
        assert_eq!(std::fs::read(&dst).unwrap(), v);
        assert!(!src.exists());
        let e = HotFile::create(&HotKind::Hugetlbfs, &d.path().join("odd"), 5).unwrap_err();
        assert!(e.to_string().contains("multiple of 2 MiB"), "{e}");
    }

    /// The real thing: both tier filesystems mounted under a temp run dir, the 2 MiB pool grown
    /// for the file, a hugetlbfs copy through the shared mapping, and the pool handed back.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root and a 2 MiB hugepage pool"]
    fn a_hugetlbfs_hot_tier_on_the_real_host() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
        let env = SystemHot { store: store.clone() };
        let pool = || {
            let r = |f: &str| {
                std::fs::read_to_string(format!("{}/{f}", crate::probe::HUGEPAGES_2M_SYSFS))
                    .unwrap()
                    .trim()
                    .parse::<u64>()
                    .unwrap()
            };
            (r("nr_hugepages"), r("free_hugepages"))
        };
        let before = pool();
        let src = d.path().join("mem");
        let mut v = vec![0u8; (3 * PAGE) as usize];
        v[1] = 1;
        v[(2 * PAGE + 9) as usize] = 2;
        std::fs::write(&src, &v).unwrap();
        let e = env.check(&HotKind::Hugetlbfs).unwrap_err();
        assert!(e.to_string().contains("not a tmpfs mount"), "{e}");
        env.mount(&HotKind::Hugetlbfs).unwrap();
        let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        let canon = |p: PathBuf| std::fs::canonicalize(p).unwrap();
        assert!(mounted(&info, &canon(store.shm()), "tmpfs"));
        assert!(mounted(&info, &canon(store.hugetlbfs()), "hugetlbfs"));
        // Mounting again is a no-op: it doesn't hide what's already there.
        let staged = store.shm().join("staged");
        std::fs::write(&staged, b"x").unwrap();
        env.mount(&HotKind::Hugetlbfs).unwrap();
        assert!(staged.exists());
        std::fs::remove_file(&staged).unwrap();
        let dst = store.hugetlb_hot("snp_TEST");
        let r = install(&env, &HotKind::Hugetlbfs, &src, &dst).unwrap();
        assert_eq!((r.bytes, r.nonzero_bytes), (3 * PAGE, 2 * PAGE));
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            v,
            "hugetlbfs reads back byte for byte"
        );
        // The zero page was never faulted: it stays reserved for the file, so it isn't free for
        // the next one. A second hot file fits only if the pool counts it as taken.
        let resv = || {
            std::fs::read_to_string(format!("{}/resv_hugepages", crate::probe::HUGEPAGES_2M_SYSFS))
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap()
        };
        assert!(resv() >= 1, "the unwritten page is reserved");
        std::fs::write(&src, &v).unwrap(); // `install` consumed it
        let dst2 = store.hugetlb_hot("snp_TEST2");
        install(&env, &HotKind::Hugetlbfs, &src, &dst2).unwrap();
        for d in [&dst, &dst2] {
            std::fs::remove_file(d).unwrap();
            env.release(&HotKind::Hugetlbfs);
        }
        assert_eq!(pool().0, before.0, "the pool is back to its baseline");
        for m in [store.hugetlbfs(), store.shm()] {
            let c = std::ffi::CString::new(m.to_string_lossy().as_bytes()).unwrap();
            // SAFETY: unmounting what this test mounted.
            assert_eq!(unsafe { libc::umount(c.as_ptr()) }, 0);
        }
    }

    #[test]
    fn mountinfo_lookup() {
        let info = "22 1 0:21 / /run rw,nosuid shared:5 - tmpfs tmpfs rw,size=1632280k\n\
                    40 22 0:35 / /run/propel/shm rw,nosuid,nodev - tmpfs propel rw,size=8G\n\
                    41 22 0:36 / /run/propel/hugetlbfs rw - hugetlbfs propel rw,pagesize=2M\n";
        assert!(mounted(info, Path::new("/run/propel/shm"), "tmpfs"));
        assert!(mounted(info, Path::new("/run/propel/hugetlbfs"), "hugetlbfs"));
        assert!(!mounted(info, Path::new("/run/propel/hugetlbfs"), "tmpfs"));
        assert!(!mounted(info, Path::new("/run/propel"), "tmpfs"));
        assert!(!mounted("garbage", Path::new("/run"), "tmpfs"));
        // Paths with spaces are escaped in mountinfo.
        let esc = "50 22 0:40 / /srv/my\\040run/shm rw - tmpfs propel rw\n";
        assert!(mounted(esc, Path::new("/srv/my run/shm"), "tmpfs"));
        assert_eq!(unescape_mountinfo(r"a\134b\011c\x"), "a\\b\tc\\x");
    }
}
