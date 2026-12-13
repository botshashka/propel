//! Stamps of the images Propel verified (`$PROPEL_HOME/verified/`): a re-warm from the disk
//! tier skips re-hashing a server or rootfs image whose stamp is unchanged since its sha256 was
//! checked — 2+ GiB of SHA-256, most of a cold spawn's warm.
//!
//! A stamp is the file's identity and its change times: device, inode, size, mtime and ctime.
//! Rewriting the file in place moves its mtime and ctime, replacing it moves its inode, and ctime
//! can't be set back by any user (only the clock can); so an unchanged stamp means a file nobody
//! wrote since. It is trusted only for Propel's own local images and only by [`trusting`] callers
//! (the daemon's re-warms): `snapshots warm`, `prune --verify`, a pull and an upload always hash
//! in full, and every hash that matches records the stamp again.
//!
//! A record is `verified/<sha256 of the path>.json`: the path, the content's sha256 and size,
//! and the stamp; it says nothing about any other path or content.
//!
//! [`trusting`]: crate::snapshots::Verifier::trusting_stamps

use crate::digest::Sha256Hex;
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A file's identity and change times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// Seconds and nanoseconds.
    pub mtime: (i64, i64),
    pub ctime: (i64, i64),
}

impl Stamp {
    /// `md`'s stamp (Unix; elsewhere `None`: nothing is trusted by stamp there).
    pub fn of(md: &std::fs::Metadata) -> Option<Stamp> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Stamp {
                dev: md.dev(),
                ino: md.ino(),
                size: md.size(),
                mtime: (md.mtime(), md.mtime_nsec()),
                ctime: (md.ctime(), md.ctime_nsec()),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = md;
            None
        }
    }

    /// The stamp of the file at `path` (its link not followed), if it is a regular file.
    pub fn at(path: &Path) -> Option<Stamp> {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .as_ref()
            .and_then(Stamp::of)
    }
}

/// One `verified/<…>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    path: String,
    sha256: Sha256Hex,
    bytes: u64,
    stamp: Stamp,
}

fn record_path(store: &Store, path: &Path) -> std::path::PathBuf {
    let key = Sha256Hex::of(path.to_string_lossy().as_bytes());
    store.verified_dir().join(format!("{key}.json"))
}

/// Records that the file at `path` held `sha256` (`bytes` long) while its stamp was `seen`:
/// written only if the file still has that stamp (a write since the hash leaves no record).
/// Best effort: a record that can't be written only costs the next re-warm a full hash.
pub fn record(store: &Store, path: &Path, sha256: &Sha256Hex, bytes: u64, seen: Stamp) {
    if seen.size != bytes || Stamp::at(path) != Some(seen) {
        return;
    }
    let rec = Record {
        path: path.to_string_lossy().into_owned(),
        sha256: *sha256,
        bytes,
        stamp: seen,
    };
    let dst = record_path(store, path);
    if let Err(e) = crate::fsx::write_json(&dst, &rec, 0o644) {
        crate::logln!("propel: {}: its stamp isn't recorded ({e})", path.display());
    }
}

/// Records the stamp `path` has now for content `sha256`: for a file Propel itself just wrote and
/// hashed (a bake's image, published).
pub fn record_now(store: &Store, path: &Path, sha256: &Sha256Hex, bytes: u64) {
    if let Some(s) = Stamp::at(path) {
        record(store, path, sha256, bytes, s);
    }
}

/// Whether `path` is unchanged since Propel verified it held `sha256` (`bytes` long): a record
/// for that path and content whose stamp is the file's now.
pub fn unchanged(store: &Store, path: &Path, sha256: &Sha256Hex, bytes: u64) -> bool {
    let Ok(raw) = std::fs::read(record_path(store, path)) else {
        return false;
    };
    let Ok(rec) = serde_json::from_slice::<Record>(&raw) else {
        return false;
    };
    rec.path == path.to_string_lossy()
        && rec.sha256 == *sha256
        && rec.bytes == bytes
        && Stamp::at(path) == Some(rec.stamp)
}

/// Removes `path`'s record (its content was found to differ).
pub fn forget(store: &Store, path: &Path) {
    let _ = std::fs::remove_file(record_path(store, path));
}

/// The records `prune` removes: unreadable ones and those whose file is gone (an image removed
/// by `rm` or `prune`). A record of a file that exists stays, whatever it says: one that no
/// longer matches is never trusted anyway ([`unchanged`]).
pub fn stale_records(store: &Store) -> Vec<std::path::PathBuf> {
    let Ok(rd) = std::fs::read_dir(store.verified_dir()) else {
        return Vec::new();
    };
    rd.filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter(|p| {
            let rec = std::fs::read(p)
                .ok()
                .and_then(|raw| serde_json::from_slice::<Record>(&raw).ok());
            rec.is_none_or(|r| std::fs::symlink_metadata(&r.path).is_err())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(&d.path().join("home"), &d.path().join("run"));
        (d, s)
    }

    #[cfg(unix)]
    #[test]
    fn a_recorded_file_is_unchanged_until_it_is_written_replaced_or_resized() {
        let (d, s) = store();
        let p = d.path().join("server.ext4");
        std::fs::write(&p, b"image v1").unwrap();
        let sha = Sha256Hex::of(b"image v1");
        assert!(!unchanged(&s, &p, &sha, 8), "no record yet");
        record_now(&s, &p, &sha, 8);
        assert!(unchanged(&s, &p, &sha, 8));
        // Another content or size, or another path: not this record.
        assert!(!unchanged(&s, &p, &Sha256Hex::of(b"other"), 8));
        assert!(!unchanged(&s, &p, &sha, 9));
        assert!(!unchanged(&s, &d.path().join("rootfs.ext4"), &sha, 8));

        // Rewritten in place (same size): its mtime and ctime move.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&p, b"image v2").unwrap();
        assert!(!unchanged(&s, &p, &sha, 8), "an in-place write");
        record_now(&s, &p, &sha, 8);
        // A chmod moves only its ctime.
        std::thread::sleep(std::time::Duration::from_millis(20));
        crate::fsx::chmod(&p, 0o444).unwrap();
        assert!(!unchanged(&s, &p, &sha, 8), "a ctime change");
        record_now(&s, &p, &sha, 8);
        assert!(unchanged(&s, &p, &sha, 8));
        // Replaced by another file (a new inode), even one copied with its times.
        let q = d.path().join("copy");
        std::fs::copy(&p, &q).unwrap();
        std::fs::rename(&q, &p).unwrap();
        assert!(!unchanged(&s, &p, &sha, 8), "another inode");
        crate::fsx::chmod(&p, 0o644).unwrap();
        record_now(&s, &p, &sha, 8);
        assert!(unchanged(&s, &p, &sha, 8));
        // Truncated.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(3)
            .unwrap();
        assert!(!unchanged(&s, &p, &sha, 8), "resized");
        // Gone, or a link to the file instead of the file.
        std::fs::remove_file(&p).unwrap();
        assert!(!unchanged(&s, &p, &sha, 8));
        assert!(Stamp::at(&p).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn records_of_gone_files_and_garbled_ones_are_stale() {
        let (d, s) = store();
        assert!(stale_records(&s).is_empty(), "no verified dir: none");
        let (kept, gone) = (d.path().join("kept"), d.path().join("gone"));
        for p in [&kept, &gone] {
            std::fs::write(p, b"abcd").unwrap();
            record_now(&s, p, &Sha256Hex::of(b"abcd"), 4);
        }
        std::fs::remove_file(&gone).unwrap();
        let garbled = s.verified_dir().join("garbled.json");
        std::fs::write(&garbled, b"{").unwrap();
        std::fs::write(s.verified_dir().join("other.txt"), b"not a record").unwrap();
        let mut stale = stale_records(&s);
        stale.sort();
        let mut want = vec![record_path(&s, &gone), garbled];
        want.sort();
        assert_eq!(stale, want);
    }

    #[cfg(unix)]
    #[test]
    fn a_record_is_written_only_for_the_stamp_that_was_hashed() {
        let (d, s) = store();
        let p = d.path().join("img");
        std::fs::write(&p, b"abcd").unwrap();
        let sha = Sha256Hex::of(b"abcd");
        let seen = Stamp::at(&p).unwrap();
        // Written meanwhile: no record.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&p, b"wxyz").unwrap();
        record(&s, &p, &sha, 4, seen);
        assert!(!unchanged(&s, &p, &sha, 4));
        // A size that isn't the content's: no record.
        let now = Stamp::at(&p).unwrap();
        record(&s, &p, &sha, 5, now);
        assert!(!s.verified_dir().join("x").exists() && !unchanged(&s, &p, &sha, 5));
        // Forgotten.
        record(&s, &p, &sha, 4, now);
        assert!(unchanged(&s, &p, &sha, 4));
        forget(&s, &p);
        assert!(!unchanged(&s, &p, &sha, 4));
        // A garbled record is no record; a symlink has no stamp.
        record(&s, &p, &sha, 4, now);
        std::fs::write(record_path(&s, &p), b"{").unwrap();
        assert!(!unchanged(&s, &p, &sha, 4));
        let l = d.path().join("link");
        std::os::unix::fs::symlink(&p, &l).unwrap();
        assert!(Stamp::at(&l).is_none());
        record_now(&s, &l, &sha, 4);
        assert!(!unchanged(&s, &l, &sha, 4));
        // An unwritable store logs and moves on.
        let (_d2, s2) = store();
        std::fs::create_dir_all(&s2.home).unwrap();
        std::fs::write(s2.verified_dir(), b"a file").unwrap();
        record(&s2, &p, &sha, 4, now);
        assert!(!unchanged(&s2, &p, &sha, 4));
    }

    #[cfg(not(unix))]
    #[test]
    fn nothing_is_trusted_by_stamp_without_unix_metadata() {
        let (d, s) = store();
        let p = d.path().join("img");
        std::fs::write(&p, b"abcd").unwrap();
        let sha = Sha256Hex::of(b"abcd");
        assert!(Stamp::at(&p).is_none());
        record_now(&s, &p, &sha, 4);
        assert!(!unchanged(&s, &p, &sha, 4));
    }
}
