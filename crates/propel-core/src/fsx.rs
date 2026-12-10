//! Filesystem helpers shared by every install path: permissions and atomic, durable publication.

use crate::{PropelError, Result};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub fn chmod(p: &Path, mode: u32) -> Result<()> {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
        .map_err(|e| PropelError::io("chmod", p, e))
}

/// `path`'s directory (`.` for a bare file name).
pub fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// A hidden sibling of `path`, unique to this process and call.
pub fn temp_sibling(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    parent_dir(path).join(format!(".{name}.{}-{n}.tmp", std::process::id()))
}

/// Whether a file name is a [`temp_sibling`]: a crashed writer's leftover.
pub fn is_temp_sibling(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// fsyncs a directory, making the renames and creations inside it durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| PropelError::io("sync", dir, e))
}

/// Publishes the finished file `tmp` at `dst`: chmod `mode` (the umask may have narrowed it),
/// fsync, rename over `dst`, fsync `dst`'s directory. Once this returns, `dst` survives a crash.
pub fn publish(tmp: &Path, dst: &Path, mode: u32) -> Result<()> {
    chmod(tmp, mode)?;
    std::fs::File::open(tmp)
        .and_then(|f| f.sync_all())
        .map_err(|e| PropelError::io("sync", tmp, e))?;
    std::fs::rename(tmp, dst)
        .map_err(|e| PropelError::Internal(format!("rename {} to {}: {e}", tmp.display(), dst.display())))?;
    sync_dir(parent_dir(dst))
}

/// Removes whatever is at `p` (a file, a symlink — never followed — or a tree); absent is fine.
pub fn remove_any(p: &Path) -> Result<()> {
    let r = match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    r.map_err(|e| PropelError::io("remove", p, e))
}

/// Removes a path ([`remove_any`]) when dropped, unless disarmed.
#[derive(Debug)]
pub struct RemoveOnDrop(pub Option<PathBuf>);

impl RemoveOnDrop {
    pub fn new(p: impl Into<PathBuf>) -> RemoveOnDrop {
        RemoveOnDrop(Some(p.into()))
    }

    /// Keeps the path.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = remove_any(&p);
        }
    }
}

/// Fails when any existing component of `base/rel` (below `base`) is a symlink: a write there
/// would land wherever the link points.
pub fn check_no_symlinks(base: &Path, rel: &Path) -> Result<()> {
    let mut p = base.to_path_buf();
    for c in rel.components() {
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(PropelError::Internal(format!(
                    "{} is a symlink; refusing to write through it",
                    p.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(PropelError::io("stat", &p, e)),
        }
    }
    Ok(())
}

/// An exclusive `flock` on `path` (created with its parent). Without `wait`, returns `None`
/// when another process holds it; with `wait`, blocks until it is free. Released on drop.
pub fn lock_file(path: &Path, wait: bool) -> Result<Option<std::fs::File>> {
    let how = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    flock_path(path, how)
}

/// A shared [`lock_file`], waited for: any number of holders, none alongside an exclusive one.
pub fn lock_file_shared(path: &Path) -> Result<std::fs::File> {
    Ok(flock_path(path, libc::LOCK_SH)?.expect("a blocking lock is always taken"))
}

fn flock_path(path: &Path, how: libc::c_int) -> Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    let dir = parent_dir(path);
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    let f = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| PropelError::io("open", path, e))?;
    // SAFETY: flock on an fd we own.
    if unsafe { libc::flock(f.as_raw_fd(), how) } != 0 {
        let err = std::io::Error::last_os_error();
        if how & libc::LOCK_NB != 0 && err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        return Err(PropelError::io("lock", path, err));
    }
    Ok(Some(f))
}

/// [`write_atomic`] of `v` as pretty JSON with a trailing newline.
pub fn write_json(path: &Path, v: &impl serde::Serialize, mode: u32) -> Result<()> {
    let mut b = serde_json::to_vec_pretty(v).map_err(PropelError::internal)?;
    b.push(b'\n');
    write_atomic(path, &b, mode)
}

/// Publishes `bytes` at `path` with `mode`: written to a temp sibling, fsynced, renamed over
/// `path`, then the directory fsynced. Readers see the old file or the new one, never a torn
/// one, and the new one survives a crash once this returns.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = parent_dir(path);
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("mkdir", dir, e))?;
    let tmp = temp_sibling(path);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(bytes)
    })();
    let guard = RemoveOnDrop::new(&tmp);
    result.map_err(|e| PropelError::io("write", path, e))?;
    publish(&tmp, path, mode)?;
    guard.disarm();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_publishes_with_the_mode_and_leaves_no_temp() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub/f.json");
        write_atomic(&p, b"one", 0o640).unwrap();
        write_atomic(&p, b"two", 0o644).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        let names: Vec<_> = std::fs::read_dir(d.path().join("sub"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["f.json"]);
    }

    #[test]
    fn a_failed_write_names_the_target_and_cleans_up() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("dir");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("x"), b"").unwrap();
        // Renaming a file over a non-empty directory fails after the temp file exists.
        let e = write_atomic(&p, b"x", 0o644).unwrap_err();
        assert!(e.to_string().contains(&format!("to {}", p.display())), "{e}");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
        assert!(chmod(&d.path().join("missing"), 0o644).is_err());
    }

    #[test]
    fn symlinked_ancestors_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path();
        std::fs::create_dir(base.join("plugins")).unwrap();
        check_no_symlinks(base, Path::new("plugins/a/b.jar")).unwrap();
        std::os::unix::fs::symlink("/tmp", base.join("world")).unwrap();
        let e = check_no_symlinks(base, Path::new("world/level.dat")).unwrap_err();
        assert!(e.to_string().contains("is a symlink"), "{e}");
        std::os::unix::fs::symlink("/etc/passwd", base.join("plugins/x.jar")).unwrap();
        assert!(check_no_symlinks(base, Path::new("plugins/x.jar")).is_err());
    }

    #[test]
    fn lock_file_is_exclusive_across_handles() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("locks/a.lock");
        let held = lock_file(&p, false).unwrap().expect("free");
        assert!(lock_file(&p, false).unwrap().is_none(), "flock is per open file");
        drop(held);
        assert!(lock_file(&p, true).unwrap().is_some());
        std::fs::create_dir(d.path().join("dir.lock")).unwrap();
        assert!(lock_file(&d.path().join("dir.lock"), false).is_err());
    }

    #[test]
    fn publish_remove_any_and_the_drop_guard() {
        let d = tempfile::tempdir().unwrap();
        let (tmp, dst) = (d.path().join(".x.tmp"), d.path().join("sub/x"));
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(&tmp, b"v").unwrap();
        publish(&tmp, &dst, 0o444).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"v");
        assert_eq!(
            std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert!(!tmp.exists());
        assert!(publish(&tmp, &dst, 0o444).is_err(), "a missing temp file");
        // remove_any: a file, a tree, a symlink (its target survives), and nothing at all.
        let tree = d.path().join("t");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::os::unix::fs::symlink(&dst, d.path().join("l")).unwrap();
        for p in [tree.clone(), d.path().join("l"), d.path().join("missing")] {
            remove_any(&p).unwrap();
            assert!(std::fs::symlink_metadata(&p).is_err());
        }
        assert!(dst.exists(), "a symlink is removed, not followed");
        drop(RemoveOnDrop::new(&dst));
        assert!(!dst.exists());
        std::fs::write(&dst, b"").unwrap();
        RemoveOnDrop::new(&dst).disarm();
        assert!(dst.exists());
        assert!(sync_dir(&d.path().join("missing")).is_err());
        write_json(&d.path().join("j.json"), &serde_json::json!({"a": 1}), 0o644).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("j.json")).unwrap(),
            "{\n  \"a\": 1\n}\n"
        );
    }

    #[test]
    fn temp_siblings_are_unique_and_hidden() {
        let a = temp_sibling(Path::new("/x/y.toml"));
        let b = temp_sibling(Path::new("/x/y.toml"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(Path::new("/x")));
        assert!(a.file_name().unwrap().to_str().unwrap().starts_with(".y.toml."));
        assert!(is_temp_sibling(a.file_name().unwrap().to_str().unwrap()));
        assert!(!is_temp_sibling("y.toml") && !is_temp_sibling(".hidden"));
        assert_eq!(parent_dir(Path::new("f")), Path::new("."));
    }
}
