//! The hot tier (spec §5.4 step 8, §6.2): the snapshot's guest memory where a restore maps it.
//!
//! - **hugetlbfs** (hugetlb backing): `/run/propel/hugetlbfs/<id>.mem`, filled through a shared
//!   `mmap` — hugetlbfs has no `write(2)` — with the pool grown first and read back, never
//!   overcommitted ([`crate::hugepool`]).
//! - **tmpfs** (UFFD backing): `/run/propel/shm/hot/<id>.mem`; from staging it is a `rename`.
//!
//! All-zero 2 MiB pages are never written (a fresh hot file reads as zeros), which is also how
//! `nonzero_bytes` is counted. [`scan_pages`] reads the staging file through a read-only mapping
//! (no copy into a buffer first), reads only its data extents (`SEEK_DATA` / `SEEK_HOLE`: a hole
//! read through a tmpfs mapping would allocate it), checks them a `u128` at a time and hands the
//! non-zero ones to [`COPY_THREADS`] threads: the kernel zeroes every hugetlb page
//! as it is first written, and that — not the copy — is most of an install, so it scales with
//! CPUs (2 GiB on a bare-metal host: ~0.3 s on one thread, ~0.15 s on four).
//!
//! The 2 MiB pool is grown when the hot file is created, after the snapshot VM is gone — never
//! ahead of (or overlapping) the boot: the snapshot VM's own memory, its staging file and the
//! pool would then all be resident at once (a third more peak memory, which a small host or the
//! macOS VM doesn't have), and pages grown before their file maps them are free pages that a
//! concurrent spawn's admission may take (holding `hot.lock` from boot to install instead would
//! stall every spawn for the whole build).

use crate::chunks::is_zero;
use crate::manifest::HotKind;
use crate::{PropelError, Result};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// The hot tier's page: one hugetlb page.
pub const PAGE: u64 = crate::hugepool::PAGE_BYTES;
/// The most threads [`scan_pages`] runs (fewer on a smaller host or a smaller file).
pub const COPY_THREADS: usize = 4;

/// A hot-tier file being filled. Dropping it unfinished leaves a partial file for the caller's
/// cleanup guard to remove.
#[derive(Debug)]
pub struct HotFile {
    path: PathBuf,
    len: u64,
    inner: Inner,
    /// The room it was admitted with, while it fills ([`HotFile::holding`]).
    hold: Option<Hold>,
}

/// What a [`HotFile`] holds until it is finished.
struct Hold(#[allow(dead_code)] Box<dyn std::any::Any + Send>);

impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hold")
    }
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
            hold: None,
        })
    }

    /// Keeps `hold` (the room its RAM was admitted with) until the file is finished or dropped: a
    /// tmpfs file is sparse, its RAM taken only as it fills, so meanwhile the hold is what keeps
    /// other admissions from counting that RAM as free.
    pub fn holding(mut self, hold: Box<dyn std::any::Any + Send>) -> HotFile {
        self.hold = Some(Hold(hold));
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `data` at `off` (within the file).
    pub fn write_at(&mut self, off: u64, data: &[u8]) -> Result<()> {
        self.writer().write_at(off, data)
    }

    /// Copies the non-zero data of `src` (a file of at most this one's length) into it at the
    /// same offsets ([`scan_pages`]); returns `src`'s length and its non-zero bytes.
    pub fn fill_from(&mut self, src: &Path) -> Result<(u64, u64)> {
        let w = self.writer();
        scan_pages(src, |off, data| w.write_at(off, data))
    }

    /// A handle that writes from several threads at once, each to its own range.
    fn writer(&mut self) -> HotWriter<'_> {
        let to = match &mut self.inner {
            Inner::File(f) => Target::File(f),
            #[cfg(target_os = "linux")]
            Inner::Map(m) => Target::Map(m.slice_mut().as_mut_ptr() as usize, std::marker::PhantomData),
        };
        HotWriter {
            path: &self.path,
            len: self.len,
            to,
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

/// Writes into a [`HotFile`] from several threads. Private: its one concurrent user,
/// [`HotFile::fill_from`], writes through [`scan_pages`], which hands each page to exactly one
/// thread, so the ranges never overlap.
#[derive(Debug)]
struct HotWriter<'a> {
    path: &'a Path,
    len: u64,
    to: Target<'a>,
}

#[derive(Debug)]
enum Target<'a> {
    File(&'a std::fs::File),
    /// The mapping's address, borrowed mutably for `'a`.
    #[cfg(target_os = "linux")]
    Map(usize, std::marker::PhantomData<&'a mut [u8]>),
}

impl HotWriter<'_> {
    /// Writes `data` at `off` (within the file). Concurrent calls must write disjoint ranges.
    fn write_at(&self, off: u64, data: &[u8]) -> Result<()> {
        if off
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(PropelError::Internal(format!(
                "write of {} bytes at {off} is beyond the {}-byte hot file",
                data.len(),
                self.len
            )));
        }
        match &self.to {
            Target::File(f) => {
                crate::fsx::write_all_at(f, data, off).map_err(|e| PropelError::io("write", self.path, e))
            }
            #[cfg(target_os = "linux")]
            Target::Map(base, _) => {
                // SAFETY: `off..off + len` is inside the mapping (checked above), which outlives
                // `'a`; writers touch disjoint ranges, so no two threads write the same bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        (*base as *mut u8).add(off as usize),
                        data.len(),
                    );
                }
                Ok(())
            }
        }
    }
}

/// What installing a hot tier did.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HotInstall {
    pub path: PathBuf,
    pub bytes: u64,
    pub nonzero_bytes: u64,
    /// The whole install.
    pub ms: f64,
    /// Of it, creating the hot file: growing the 2 MiB pool for it (hugetlbfs).
    pub alloc_ms: f64,
}

/// A read-only shared mapping of a whole file.
struct View {
    ptr: *const u8,
    len: usize,
}

// SAFETY: a read-only mapping, only ever read.
unsafe impl Sync for View {}

impl View {
    /// On Windows (never a hot tier's host: only tests reach it there) a copy of the file.
    #[cfg(not(unix))]
    fn map(f: &std::fs::File, len: usize) -> std::io::Result<View> {
        let mut b = vec![0u8; len].into_boxed_slice();
        crate::fsx::read_exact_at(f, &mut b, 0)?;
        Ok(View {
            ptr: Box::into_raw(b).cast::<u8>().cast_const(),
            len,
        })
    }

    #[cfg(unix)]
    fn map(f: &std::fs::File, len: usize) -> std::io::Result<View> {
        use std::os::fd::AsRawFd;
        // SAFETY: a fresh read-only mapping of `len` (> 0) bytes of an open file.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(View { ptr: p.cast(), len })
    }

    fn slice(&self) -> &[u8] {
        // SAFETY: `ptr` maps `len` bytes for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `map` mapped.
        #[cfg(unix)]
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len)
        };
        // SAFETY: the box `map` leaked, of `len` bytes.
        #[cfg(not(unix))]
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(self.ptr.cast_mut(), self.len)) });
    }
}

/// The byte ranges of `f` (`len` bytes) that hold data, ascending and clipped to `len`: the
/// file without its holes (`SEEK_DATA` / `SEEK_HOLE`). The whole file when the filesystem can't
/// say.
pub fn data_extents(f: &std::fs::File, len: u64) -> Vec<(u64, u64)> {
    let all = || if len == 0 { Vec::new() } else { vec![(0, len)] };
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let seek = |from: u64, whence| {
            // SAFETY: lseek on an open descriptor; it only moves the file offset.
            let r = unsafe { libc::lseek(f.as_raw_fd(), from as libc::off_t, whence) };
            if r < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(r as u64)
            }
        };
        let mut extents = Vec::new();
        let mut at = 0;
        while at < len {
            let data = match seek(at, libc::SEEK_DATA) {
                Ok(d) => d,
                // No data past `at`.
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => break,
                Err(_) => return all(),
            };
            let Ok(hole) = seek(data, libc::SEEK_HOLE) else {
                return all();
            };
            let end = hole.min(len);
            if data < end {
                extents.push((data, end));
            }
            at = hole.max(data + 1);
        }
        extents
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = f;
        all()
    }
}

/// The indices of the [`PAGE`]s that `extents` ([`data_extents`]) touch, ascending, once each.
pub fn extent_pages(extents: &[(u64, u64)]) -> Vec<u64> {
    let mut pages: Vec<u64> = Vec::new();
    for &(a, b) in extents {
        let from = pages.last().map_or(a / PAGE, |&l| (a / PAGE).max(l + 1));
        pages.extend(from..b.div_ceil(PAGE));
    }
    pages
}

/// Calls `page(off, data)` for the data of every [`PAGE`] of `src` with a non-zero byte, from
/// up to [`COPY_THREADS`] threads (each page by exactly one thread). Only data extents are read:
/// `data` is a non-zero extent's part of the page (the whole page in a file without holes; a
/// short last page is passed short), and what is left out reads as zeros. Returns the file's
/// length and the bytes of its non-zero pages; the first error from `page` stops the scan and is
/// returned.
pub fn scan_pages(src: &Path, page: impl Fn(u64, &[u8]) -> Result<()> + Sync) -> Result<(u64, u64)> {
    let f = std::fs::File::open(src).map_err(|e| PropelError::io("read", src, e))?;
    let len = f.metadata().map_err(|e| PropelError::io("read", src, e))?.len();
    if len == 0 {
        return Ok((0, 0));
    }
    let extents = data_extents(&f, len);
    let pages = extent_pages(&extents);
    let view = View::map(&f, len as usize).map_err(|e| PropelError::io("map", src, e))?;
    let next = AtomicUsize::new(0);
    let nonzero = AtomicU64::new(0);
    let stop = AtomicBool::new(false);
    let failed: Mutex<Option<PropelError>> = Mutex::new(None);
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(COPY_THREADS)
        .min(pages.len())
        .max(1);
    let work = || {
        let mem = view.slice();
        while !stop.load(Ordering::Relaxed) {
            let Some(&p) = pages.get(next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            let (start, end) = (p * PAGE, ((p + 1) * PAGE).min(len));
            // The extents that reach into this page: the first one ending after its start on.
            let first = extents.partition_point(|&(_, b)| b <= start);
            let mut counted = false;
            for &(a, b) in extents[first..].iter().take_while(|&&(a, _)| a < end) {
                let (a, b) = (a.max(start), b.min(end));
                let data = &mem[a as usize..b as usize];
                if is_zero(data) {
                    continue;
                }
                if !counted {
                    nonzero.fetch_add(end - start, Ordering::Relaxed);
                    counted = true;
                }
                if let Err(e) = page(a, data) {
                    stop.store(true, Ordering::Relaxed);
                    failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                    return;
                }
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(work);
        }
        work();
    });
    match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(e) => Err(e),
        None => Ok((len, nonzero.into_inner())),
    }
}

/// Moves a snapshot's staging memory file into the hot tier at `dst` (removing the staging file).
/// A hugetlbfs file gets its pages from `env` first.
pub fn install(env: &dyn HotEnv, kind: &HotKind, staging_mem: &Path, dst: &Path) -> Result<HotInstall> {
    let t = Instant::now();
    let mut alloc_ms = 0.0;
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
            let ta = Instant::now();
            let hot = env.create(kind, dst, len)?;
            alloc_ms = crate::boot::ms(ta.elapsed());
            let counted = fill(hot, staging_mem)?;
            guard.disarm();
            counted
        }
    };
    Ok(HotInstall {
        path: dst.to_path_buf(),
        bytes,
        nonzero_bytes,
        ms: crate::boot::ms(t.elapsed()),
        alloc_ms,
    })
}

/// Copies a snapshot's staging memory file into `hot` (created ahead, its pages already
/// admitted: a checkpoint creates it before it drains anyone), finishes it and removes the
/// staging file. `(bytes, nonzero bytes)`. A failure leaves `hot`'s file for the caller to remove.
pub fn fill(mut hot: HotFile, staging_mem: &Path) -> Result<(u64, u64)> {
    let counted = hot.fill_from(staging_mem)?;
    hot.finish()?;
    let _ = std::fs::remove_file(staging_mem);
    Ok(counted)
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
    /// Holds `bytes` of RAM for `what` (a build's 4 KiB boot and its tmpfs staging copy) against
    /// every other admission until the returned guard drops, idle hot tiers evicted on a
    /// shortfall: `capacity_exhausted` before the VM is forked, never an OOM after. Nothing to
    /// hold by default (tests, a store outside the real run dir).
    fn room(
        &self,
        bytes: u64,
        what: crate::instance::RamUse,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>> {
        let _ = (bytes, what);
        Ok(None)
    }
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
    /// A tmpfs hot file is admitted against RAM ([`admit_hot`]) like a guest: the daemon's
    /// always is (a 4 KiB host's hot tier and gVisor's every restore's are RAM); `false` only
    /// where no hot file is created (`serve`'s start-up eviction).
    pub admit_ram: bool,
}

/// Admits a hot file of `kind` and `bytes` on `sys` beside what live instances still hold
/// (`live()`, as in [`crate::instance::admit_on`]): a hugetlbfs one grows the pool for its pages
/// (live instances' unconsumed promises stay usable, spec §3.3, T5; 4 KiB guests' promised RAM
/// is never grown into), a tmpfs one is RAM (gVisor admits it like a sandbox).
pub fn admit_hot(
    sys: &dyn crate::hugepool::PoolSys,
    live: &dyn Fn() -> (u64, u64),
    kind: &HotKind,
    bytes: u64,
) -> Result<()> {
    if *kind == HotKind::Hugetlbfs {
        let need = crate::hugepool::pages_for_bytes(bytes);
        crate::hugepool::ensure_usable(
            sys,
            &|| need + live().0,
            &|| live().1,
            crate::backing::POOL_SLACK_PAGES,
        )
    } else {
        let (pages, ram) = live();
        crate::instance::admit_ram(sys, pages, ram, bytes, crate::instance::RamUse::TmpfsHot)
    }
}

/// Whether RAM (`meminfo`) admits a tmpfs hot file of `bytes` beside live instances' unconsumed
/// promises `outstanding` (the same rule as a sandbox's, [`crate::instance::ram_admits`]).
pub fn tmpfs_admits(meminfo: &str, outstanding: u64, bytes: u64) -> Result<()> {
    let avail = crate::instance::mem_available(meminfo)
        .ok_or_else(|| PropelError::Internal("/proc/meminfo has no MemAvailable".into()))?;
    crate::instance::ram_admits(avail, outstanding, bytes, crate::instance::RamUse::TmpfsHot)
}

#[cfg(target_os = "linux")]
impl SystemHot {
    fn host_lock(&self) -> Result<std::fs::File> {
        linux::lock_blocking(&self.store.hot_lock())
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
        if *kind != HotKind::Hugetlbfs && !self.admit_ram {
            return HotFile::create(kind, path, bytes);
        }
        let instances = self.store.instances();
        // Propel's own cache never refuses a hot tier (a build's, a re-warm's, a checkpoint's):
        // short of room, the oldest idle hot tier whose disk tier is ready goes and it tries
        // again. Evicted outside `hot.lock` (its release takes it); a tier whose lock its caller
        // holds (the one being re-warmed or converted) is never the one that goes.
        crate::instance::with_eviction(
            || {
                // Held until the file exists (a mapping's pages then count as reserved).
                let _l = self.host_lock()?;
                admit_hot(
                    &self.pool(),
                    &|| crate::instance::linux::outstanding_here(&instances, &[]),
                    kind,
                    bytes,
                )?;
                let f = HotFile::create(kind, path, bytes)?;
                if *kind == HotKind::Hugetlbfs {
                    // Its shared mapping reserved its pages already.
                    return Ok(f);
                }
                // Sparse until filled: its RAM held, under the same lock, until then.
                let res = crate::instance::Reservation::Ram { bytes, fc_pid: None };
                let p = crate::instance::linux::hold_room_locked(&self.store.run, res)?;
                Ok(f.holding(Box::new(p)))
            },
            |e| crate::snapshots::evict_one_for(&self.store, &[], self, e).is_some(),
        )
    }
    fn room(
        &self,
        bytes: u64,
        what: crate::instance::RamUse,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>> {
        let hold = crate::instance::Reservation::Ram { bytes, fc_pid: None };
        let mut p = crate::instance::with_eviction(
            || crate::instance::linux::check_room(&self.store.run, 0, bytes, what, &[hold]),
            |e| crate::snapshots::evict_one_for(&self.store, &[], self, e).is_some(),
        )?;
        Ok(p.pop().map(|p| Box::new(p) as Box<dyn std::any::Any + Send>))
    }
    /// Whatever kind was released, pages the pool grew that no hot file or live instance needs
    /// go back: a tmpfs build's cold boots shrink what a killed hugetlb-2m instance left too.
    fn release(&self, _: &HotKind) {
        crate::instance::linux::release_pool(&self.store.run, 0);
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
    fn a_gvisor_tmpfs_hot_file_needs_room_in_ram() {
        let mib = 1u64 << 20;
        let meminfo =
            |avail_mib: u64| format!("MemTotal: 8000000 kB\nMemAvailable: {} kB\n", avail_mib << 10);
        // The file, live instances' unconsumed promises and the 512 MiB headroom.
        tmpfs_admits(&meminfo(2560), 512 * mib, 1536 * mib).unwrap();
        let e = tmpfs_admits(&meminfo(2559), 512 * mib, 1536 * mib).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted, "{e}");
        let e = tmpfs_admits("MemTotal: 1 kB\n", 0, 1).unwrap_err();
        assert!(e.to_string().contains("MemAvailable"), "{e}");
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
        let env = SystemHot {
            store: store.clone(),
            admit_ram: false,
        };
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

    #[cfg(unix)]
    /// A sparse file: data, a hole, data again (one byte at the end of its page), a hole.
    fn sparse(d: &Path, pages: u64) -> (PathBuf, Vec<u8>) {
        use std::os::unix::fs::FileExt;
        let p = d.join("sparse");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(pages * PAGE).unwrap();
        f.write_all_at(&[1; 10], 3).unwrap();
        f.write_all_at(&[2], 5 * PAGE - 1).unwrap();
        let mut v = vec![0u8; (pages * PAGE) as usize];
        v[3..13].fill(1);
        v[(5 * PAGE - 1) as usize] = 2;
        (p, v)
    }

    #[cfg(unix)]
    #[test]
    fn holes_are_skipped_unread() {
        let d = tempfile::tempdir().unwrap();
        let (p, _) = sparse(d.path(), 8);
        let f = std::fs::File::open(&p).unwrap();
        let pages = extent_pages(&data_extents(&f, 8 * PAGE));
        // Linux filesystems report the holes; elsewhere every page is scanned.
        assert!(pages.contains(&0) && pages.contains(&4), "{pages:?}");
        assert!(
            pages.windows(2).all(|w| w[0] < w[1]),
            "ascending, no repeats: {pages:?}"
        );
        #[cfg(target_os = "linux")]
        if pages.len() < 8 {
            assert!(!pages.contains(&7), "the trailing hole: {pages:?}");
        }
        // A file that is all hole has no data pages (or, without SEEK_DATA, all of them).
        let empty = d.path().join("hole");
        let h = std::fs::File::create(&empty).unwrap();
        h.set_len(3 * PAGE).unwrap();
        let n = extent_pages(&data_extents(&h, 3 * PAGE)).len();
        assert!(n == 0 || n == 3, "{n}");
        assert!(data_extents(&h, 0).is_empty());
        // A short tail page counts.
        let tail = d.path().join("tail");
        std::fs::write(&tail, vec![5u8; (PAGE + 7) as usize]).unwrap();
        let t = std::fs::File::open(&tail).unwrap();
        assert_eq!(extent_pages(&data_extents(&t, PAGE + 7)), vec![0, 1]);
    }

    #[test]
    fn a_parallel_scan_sees_every_nonzero_page_once() {
        let d = tempfile::tempdir().unwrap();
        // 64 pages, every third one non-zero in a different byte.
        let n = 64u64;
        let mut v = vec![0u8; (n * PAGE) as usize];
        for i in (0..n).step_by(3) {
            v[(i * PAGE + i * 977 % PAGE) as usize] = i as u8 + 1;
        }
        let src = d.path().join("mem");
        std::fs::write(&src, &v).unwrap();
        let seen = Mutex::new(Vec::new());
        let (len, nz) = scan_pages(&src, |off, data| {
            assert_eq!(data.len() as u64, PAGE);
            assert!(!is_zero(data));
            seen.lock().unwrap().push(off);
            Ok(())
        })
        .unwrap();
        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        let want: Vec<u64> = (0..n).step_by(3).map(|i| i * PAGE).collect();
        assert_eq!(seen, want);
        assert_eq!((len, nz), (n * PAGE, want.len() as u64 * PAGE));
        // Byte for byte through the mapped writer (a regular file stands in for hugetlbfs).
        let dst = d.path().join("out/hot.mem");
        let r = install(&PlainDirs, &HotKind::Hugetlbfs, &src, &dst);
        #[cfg(target_os = "linux")]
        {
            let r = r.unwrap();
            assert_eq!((r.bytes, r.nonzero_bytes), (len, nz));
            assert!(r.alloc_ms >= 0.0 && r.alloc_ms <= r.ms);
            assert!(std::fs::read(&dst).unwrap() == v, "byte-identical");
        }
        #[cfg(not(target_os = "linux"))]
        assert!(r.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_sparse_staging_file_installs_byte_for_byte() {
        let d = tempfile::tempdir().unwrap();
        let (src, v) = sparse(d.path(), 8);
        let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join("t/hot.mem"), 8 * PAGE).unwrap();
        let (len, nz) = h.fill_from(&src).unwrap();
        assert_eq!((len, nz), (8 * PAGE, 2 * PAGE));
        assert!(std::fs::read(h.finish().unwrap()).unwrap() == v);
    }

    #[test]
    fn the_first_error_stops_the_scan() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("mem");
        std::fs::write(&src, vec![1u8; (40 * PAGE) as usize]).unwrap();
        let calls = AtomicUsize::new(0);
        let e = scan_pages(&src, |off, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            Err(PropelError::Internal(format!("no room at {off}")))
        })
        .unwrap_err();
        assert!(e.to_string().contains("no room at"), "{e}");
        // Each thread stops after (at most) the page it was on.
        assert!(calls.into_inner() <= COPY_THREADS);
        // An empty file has nothing to scan (and isn't mapped).
        let empty = d.path().join("empty");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(scan_pages(&empty, |_, _| panic!("no pages")).unwrap(), (0, 0));
        // A writer refuses to write past the file, from any thread.
        let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join("small"), PAGE).unwrap();
        let e = h.fill_from(&src).unwrap_err();
        assert!(e.to_string().contains("beyond"), "{e}");
        // An offset whose end overflows is beyond the file too, not a wrapped write.
        let e = h.writer().write_at(u64::MAX, b"ab").unwrap_err();
        assert!(e.to_string().contains("beyond"), "{e}");
    }

    #[cfg(unix)]
    /// Holes inside a page that holds data are never read: through a tmpfs mapping, reading one
    /// would allocate it. Each data extent is passed alone, and the copy is still exact.
    #[test]
    fn holes_inside_a_page_are_not_read() {
        use std::os::unix::fs::{FileExt, MetadataExt};
        // tmpfs where the host has one (where a read fault allocates), a temp dir otherwise.
        let d = tempfile::tempdir_in("/dev/shm")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let p = d.path().join("mem");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(2 * PAGE).unwrap();
        f.write_all_at(&[1; 3], 5).unwrap();
        f.write_all_at(&[2], PAGE - 1).unwrap();
        f.write_all_at(&[3; 4096], PAGE + 8192).unwrap();
        drop(f);
        let blocks = || std::fs::metadata(&p).unwrap().blocks();
        let before = blocks();
        let seen = Mutex::new(Vec::new());
        let (len, nz) = scan_pages(&p, |off, data| {
            seen.lock().unwrap().push((off, data.len()));
            Ok(())
        })
        .unwrap();
        assert_eq!((len, nz), (2 * PAGE, 2 * PAGE));
        assert_eq!(blocks(), before, "the scan allocated a hole");
        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        let f = std::fs::File::open(&p).unwrap();
        if data_extents(&f, len).len() > 1 {
            // The filesystem reports holes: only the data extents were passed.
            assert!(
                seen.len() >= 3 && seen.iter().all(|&(_, n)| n < PAGE as usize),
                "{seen:?}"
            );
        }
        let mut want = vec![0u8; (2 * PAGE) as usize];
        want[5..8].fill(1);
        want[(PAGE - 1) as usize] = 2;
        want[(PAGE + 8192) as usize..(PAGE + 8192 + 4096) as usize].fill(3);
        let out = d.path().join("hot.mem");
        let mut h = HotFile::create(&HotKind::Tmpfs, &out, 2 * PAGE).unwrap();
        h.fill_from(&p).unwrap();
        assert!(std::fs::read(h.finish().unwrap()).unwrap() == want);
        // All hole: nothing is passed and nothing counts.
        let hole = d.path().join("hole");
        std::fs::File::create(&hole).unwrap().set_len(3 * PAGE).unwrap();
        assert_eq!(
            scan_pages(&hole, |_, _| panic!("a hole has no data")).unwrap(),
            (3 * PAGE, 0)
        );
    }

    /// A descriptor `lseek` can't search (a pipe) reports the whole file as data.
    #[cfg(target_os = "linux")]
    #[test]
    fn extents_fall_back_to_the_whole_file() {
        let mut fds = [0; 2];
        // SAFETY: a fresh pipe; both ends are owned by the `File`s below.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        use std::os::fd::FromRawFd;
        // SAFETY: the descriptors were just created and nothing else owns them.
        let (r, _w) = unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        };
        assert_eq!(data_extents(&r, 3 * PAGE + 1), vec![(0, 3 * PAGE + 1)]);
        assert_eq!(extent_pages(&data_extents(&r, 3 * PAGE + 1)), vec![0, 1, 2, 3]);
        assert!(data_extents(&r, 0).is_empty());
        // Extents sharing a page list it once.
        assert_eq!(extent_pages(&[(0, 10), (20, 30), (PAGE, PAGE + 1)]), vec![0, 1]);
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

    #[test]
    fn a_hot_files_hold_lasts_until_it_is_finished_or_dropped() {
        struct Flag(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let d = tempfile::tempdir().unwrap();
        for finish in [true, false] {
            let gone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join(format!("h{finish}")), 4)
                .unwrap()
                .holding(Box::new(Flag(gone.clone())));
            h.write_at(0, b"ab").unwrap();
            assert!(
                !gone.load(std::sync::atomic::Ordering::SeqCst),
                "held while it fills"
            );
            if finish {
                h.finish().unwrap();
            } else {
                drop(h);
            }
            assert!(gone.load(std::sync::atomic::Ordering::SeqCst));
        }
    }
}
