//! The on-disk layout of `$PROPEL_HOME` and `/run/propel` (spec §2.1), the content-addressed blob
//! store, operation ids and the store lock.
//!
//! ```text
//! $PROPEL_HOME/images/sha256-<bake key>.ext4    0444 baked server layers (+ .json: bytes, sha256)
//!             images/.tmp-<op>.ext4             bake scratch
//!             blobs/sha256/<hex>                inputs: paper and plugin jars, files, world tars
//!             recipes/<recipe_hash>/{recipe.json,lock.json}
//!             snapshots/<id>/{manifest.json,vmstate,boot.log,mem.chunks,mem.index.json}
//!             snapshots/.staging/<op>/          a snapshot being committed
//!             store.lock                        builds share it; rm/prune/warm take it alone
//! /run/propel/shm/staging/<op>/{mem,vmstate}     snapshot/create target (tmpfs)
//!             shm/hot/<id>.mem                  hot tier (UFFD backing)
//!             hugetlbfs/<id>.mem                hot tier (hugetlb backing)
//! ```

use crate::digest::{Digest, Sha256Hex, Sha512Hex};
use crate::{PropelError, Result};
use sha2::{Digest as _, Sha256, Sha512};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const RUN_DIR: &str = "/run/propel";
pub const STAGING: &str = ".staging";
pub const MANIFEST: &str = "manifest.json";
pub const VMSTATE: &str = "vmstate";
pub const BOOT_LOG: &str = "boot.log";
pub const MEM_CHUNKS: &str = "mem.chunks";
pub const MEM_INDEX: &str = "mem.index.json";
/// The staging memory file Firecracker writes.
pub const STAGING_MEM: &str = "mem";

/// Where everything lives. `home` is `$PROPEL_HOME`; `run` is `/run/propel` (tmpfs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    pub home: PathBuf,
    pub run: PathBuf,
}

impl Store {
    pub fn new(home: &Path, run: &Path) -> Store {
        Store {
            home: home.to_path_buf(),
            run: run.to_path_buf(),
        }
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.home.join("blobs/sha256")
    }
    pub fn blob(&self, sha: &Sha256Hex) -> PathBuf {
        self.blobs_dir().join(sha.to_string())
    }
    pub fn images_dir(&self) -> PathBuf {
        self.home.join("images")
    }
    /// A baked image, named by its bake key.
    pub fn image(&self, key: &Digest) -> PathBuf {
        self.images_dir().join(format!("sha256-{}.ext4", key.hex()))
    }
    /// The baked image's record (its bytes and sha256, so a build never rehashes it).
    pub fn image_meta(&self, key: &Digest) -> PathBuf {
        self.images_dir().join(format!("sha256-{}.json", key.hex()))
    }
    pub fn image_tmp(&self, op: &str) -> PathBuf {
        self.images_dir().join(format!(".tmp-{op}.ext4"))
    }
    pub fn recipes_dir(&self) -> PathBuf {
        self.home.join("recipes")
    }
    pub fn recipe_dir(&self, recipe_hash: &Digest) -> PathBuf {
        self.recipes_dir().join(recipe_hash.to_string().replace(':', "-"))
    }
    pub fn snapshots_dir(&self) -> PathBuf {
        self.home.join("snapshots")
    }
    pub fn snapshot_dir(&self, id: &str) -> PathBuf {
        self.snapshots_dir().join(id)
    }
    pub fn snapshot_staging(&self, op: &str) -> PathBuf {
        self.snapshots_dir().join(STAGING).join(op)
    }
    pub fn shm(&self) -> PathBuf {
        self.run.join("shm")
    }
    pub fn shm_staging(&self, op: &str) -> PathBuf {
        self.shm().join("staging").join(op)
    }
    pub fn shm_hot(&self, id: &str) -> PathBuf {
        self.shm().join("hot").join(format!("{id}.mem"))
    }
    pub fn hugetlbfs(&self) -> PathBuf {
        self.run.join("hugetlbfs")
    }
    pub fn hugetlb_hot(&self, id: &str) -> PathBuf {
        self.hugetlbfs().join(format!("{id}.mem"))
    }
    pub fn instances(&self) -> PathBuf {
        self.run.join("instances")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.home.join("store.lock")
    }

    /// Shared hold on the store (a build): any number at once, never alongside an exclusive one.
    pub fn lock_shared(&self) -> Result<StoreLock> {
        self.lock(libc::LOCK_SH, "a `snapshots rm`/`prune`/`warm` is running")
    }

    /// Exclusive hold (rm, prune, warm): staging dirs are only removed while no build runs.
    pub fn lock_exclusive(&self) -> Result<StoreLock> {
        self.lock(
            libc::LOCK_EX,
            "a `propel build` (or another snapshot command) is running",
        )
    }

    fn lock(&self, how: libc::c_int, holder: &str) -> Result<StoreLock> {
        let path = self.lock_file();
        let dir = crate::fsx::parent_dir(&path);
        std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
        let f = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| PropelError::io("open", &path, e))?;
        // SAFETY: flock on an fd we own.
        if unsafe { libc::flock(f.as_raw_fd(), how | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(PropelError::io("lock", &path, err));
            }
            return Err(PropelError::InUse {
                kind: "store".into(),
                id: self.home.display().to_string(),
                dependents: vec![holder.to_owned()],
            });
        }
        Ok(StoreLock { _file: f })
    }

    /// Stores a local file as a blob; returns its digest and size. An existing blob of the same
    /// digest is kept (its name is its content).
    pub fn put_blob_file(&self, src: &Path) -> Result<(Sha256Hex, u64)> {
        let f = std::fs::File::open(src).map_err(|e| PropelError::io("read", src, e))?;
        self.ingest(f, &Check::default()).map_err(|e| match e {
            IngestError::Read(e) => PropelError::io("read", src, e),
            IngestError::Mismatch(m) => PropelError::Internal(m),
            IngestError::Local(e) => e,
        })
    }

    /// Streams `body` into the blob store, hashing it on the way: sha256 always (the blob's name),
    /// and every expectation in `want` is checked before the blob is published. A partial file
    /// never survives a failure.
    pub fn ingest(&self, mut body: impl Read, want: &Check) -> Result<(Sha256Hex, u64), IngestError> {
        let dir = self.blobs_dir();
        let local = |what: &str, p: &Path, e: std::io::Error| IngestError::Local(PropelError::io(what, p, e));
        std::fs::create_dir_all(&dir).map_err(|e| local("create", &dir, e))?;
        let tmp = crate::fsx::temp_sibling(&dir.join("blob"));
        let guard = RemoveOnDrop(Some(tmp.clone()));
        let mut f = std::fs::File::create(&tmp).map_err(|e| local("write", &tmp, e))?;
        let mut s256 = Sha256::new();
        let mut s512 = want.sha512.map(|_| Sha512::new());
        let mut buf = vec![0u8; 1 << 20];
        let mut total = 0u64;
        let cap = want.size.map_or(u64::MAX, |n| n.saturating_add(1));
        loop {
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(IngestError::Read(e)),
            };
            s256.update(&buf[..n]);
            if let Some(h) = &mut s512 {
                h.update(&buf[..n]);
            }
            f.write_all(&buf[..n]).map_err(|e| local("write", &tmp, e))?;
            total += n as u64;
            if total >= cap {
                break;
            }
        }
        if let Some(size) = want.size.filter(|s| *s != total) {
            return Err(IngestError::Mismatch(format!(
                "expected {size} bytes, got {}{total}; the file was discarded",
                if total > size { "more than " } else { "" }
            )));
        }
        let sha256 = Sha256Hex(s256.finalize().into());
        if let Some(w) = want.sha256.filter(|w| *w != sha256) {
            return Err(IngestError::Mismatch(format!(
                "sha256 mismatch: expected {w}, got {sha256}; the file was discarded"
            )));
        }
        if let (Some(w), Some(h)) = (want.sha512, s512) {
            let got = Sha512Hex(h.finalize().into());
            if got != w {
                return Err(IngestError::Mismatch(format!(
                    "sha512 mismatch: expected {w}, got {got}; the file was discarded"
                )));
            }
        }
        f.sync_all().map_err(|e| local("write", &tmp, e))?;
        drop(f);
        let dst = self.blob(&sha256);
        crate::fsx::chmod(&tmp, 0o444).map_err(IngestError::Local)?;
        std::fs::rename(&tmp, &dst).map_err(|e| local("write", &dst, e))?;
        drop(guard.disarm());
        Ok((sha256, total))
    }
}

/// What an ingested blob must be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Check {
    pub sha256: Option<Sha256Hex>,
    pub sha512: Option<Sha512Hex>,
    pub size: Option<u64>,
}

#[derive(Debug)]
pub enum IngestError {
    /// The source failed mid-stream (a download worth retrying).
    Read(std::io::Error),
    /// The bytes are not the expected ones.
    Mismatch(String),
    Local(PropelError),
}

/// Removes a path when dropped unless disarmed.
#[derive(Debug)]
pub struct RemoveOnDrop(pub Option<PathBuf>);

impl RemoveOnDrop {
    pub fn disarm(mut self) -> Self {
        self.0 = None;
        self
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// A held `store.lock`; released on drop.
#[derive(Debug)]
pub struct StoreLock {
    _file: std::fs::File,
}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `N` (≤ 256) random bytes from the kernel.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    const { assert!(N <= 256, "getentropy fills at most 256 bytes") };
    let mut b = [0u8; N];
    // SAFETY: fills our own buffer of N ≤ 256 bytes (getrandom never returns short for ≤ 256).
    #[cfg(target_os = "linux")]
    let ok = unsafe { libc::getrandom(b.as_mut_ptr().cast(), N, 0) } == N as isize;
    // SAFETY: as above.
    #[cfg(not(target_os = "linux"))]
    let ok = unsafe { libc::getentropy(b.as_mut_ptr().cast(), N) } == 0;
    assert!(ok, "the kernel's RNG failed: {}", std::io::Error::last_os_error());
    b
}

/// A ULID (Crockford base32: 48-bit millisecond time, then 80 random bits) — sortable by time.
pub fn ulid_at(ms: u64, rand: [u8; 10]) -> String {
    let mut v: u128 = u128::from(ms & ((1 << 48) - 1)) << 80;
    for (i, b) in rand.iter().enumerate() {
        v |= u128::from(*b) << (8 * (9 - i));
    }
    (0..26)
        .rev()
        .map(|i| CROCKFORD[((v >> (5 * i)) & 31) as usize] as char)
        .collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A new snapshot id: `snp_<ULID>`.
pub fn snapshot_id() -> String {
    format!("snp_{}", ulid_at(now_ms(), random_bytes()))
}

/// A new operation id (staging names): `op_<ULID>`.
pub fn op_id() -> String {
    format!("op_{}", ulid_at(now_ms(), random_bytes()))
}

/// Whether `s` is a snapshot id this build makes (and so a safe path segment).
pub fn is_snapshot_id(s: &str) -> bool {
    s.strip_prefix("snp_")
        .is_some_and(|u| u.len() == 26 && u.bytes().all(|b| CROCKFORD.contains(&b)))
}

#[cfg(test)]
mod tests;
