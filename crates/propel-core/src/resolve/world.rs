//! `[world] path = "…"`: a directory packed into a deterministic tar blob, extracted as
//! `<level-name>/` in the server dir before the bake.
//!
//! Deterministic: entries in byte order of their relative path, directories before their
//! contents, mtime 0, uid/gid 0, no owner names, and normalized modes (directories 0755; files
//! 0755 when owner-executable, else 0644). Only regular files and directories are allowed — a
//! symlink could point the root-run unpack anywhere. The same tree always yields the same bytes,
//! so the world's sha256 — and through it `recipe_hash` — only changes when the content does.

use crate::{PropelError, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Every entry under `root` as relative paths, sorted component-wise (so a directory precedes
/// its contents). Symlinks are entries, never followed.
fn entries(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(rel) = dirs.pop() {
        let dir = root.join(&rel);
        for e in std::fs::read_dir(&dir).map_err(|e| PropelError::io("read", &dir, e))? {
            let e = e.map_err(|e| PropelError::io("read", &dir, e))?;
            let child = rel.join(e.file_name());
            if e.file_type()
                .map_err(|err| PropelError::io("stat", &e.path(), err))?
                .is_dir()
            {
                dirs.push(child.clone());
            }
            out.push(child);
        }
    }
    out.sort();
    Ok(out)
}

/// `rel` as its tar entry is named: as is on Unix; on Windows its components joined by `/`
/// (never `\`), so a world packs to the same bytes on every platform.
pub fn tar_path(rel: &Path) -> std::borrow::Cow<'_, Path> {
    if cfg!(unix) {
        return std::borrow::Cow::Borrowed(rel);
    }
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    std::borrow::Cow::Owned(PathBuf::from(parts.join("/")))
}

/// The mode a packed entry gets.
pub fn packed_mode(is_dir: bool, mode: u32) -> u32 {
    if is_dir || mode & 0o100 != 0 { 0o755 } else { 0o644 }
}

fn not_plain(full: &Path, what: &str) -> PropelError {
    PropelError::recipe_invalid(
        None,
        format!(
            "world.path: {} is {what}; a world holds only files and directories (copy the target in)",
            full.display()
        ),
    )
}

/// Counts what a reader yields.
struct Counted<R> {
    inner: R,
    n: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n += k as u64;
        Ok(k)
    }
}

/// Writes the deterministic tar of `root` into `w`.
pub fn pack(root: &Path, w: impl Write) -> Result<()> {
    let meta = std::fs::metadata(root).map_err(|e| PropelError::io("read", root, e))?;
    if !meta.is_dir() {
        return Err(PropelError::recipe_invalid(
            None,
            format!("world.path {}: not a directory", root.display()),
        ));
    }
    let mut b = tar::Builder::new(w);
    b.follow_symlinks(false);
    let io = |p: &Path, e: std::io::Error| PropelError::io("pack", p, e);
    for rel in entries(root)? {
        let full = root.join(&rel);
        let m = std::fs::symlink_metadata(&full).map_err(|e| io(&full, e))?;
        let mut h = tar::Header::new_gnu();
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        let ft = m.file_type();
        h.set_mode(packed_mode(ft.is_dir(), crate::fsx::mode_of(&m)));
        if ft.is_dir() {
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            b.append_data(&mut h, tar_path(&rel), std::io::empty())
                .map_err(|e| io(&full, e))?;
        } else if ft.is_file() {
            // The size comes from the open file, and exactly that many bytes are packed: a file
            // that changes while it is read fails the pack instead of corrupting the tar.
            let f = std::fs::File::open(&full).map_err(|e| io(&full, e))?;
            let fm = f.metadata().map_err(|e| io(&full, e))?;
            if !fm.is_file() {
                return Err(not_plain(&full, "no longer a regular file"));
            }
            let len = fm.len();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(len);
            let mut body = Counted {
                inner: f.take(len),
                n: 0,
            };
            let appended = b.append_data(&mut h, tar_path(&rel), &mut body);
            let now = body.inner.get_ref().metadata().map(|m| m.len()).ok();
            if body.n != len || now != Some(len) {
                return Err(PropelError::recipe_invalid(
                    None,
                    format!(
                        "world.path: {} changed while it was packed (stop the server writing it, then re-run)",
                        full.display()
                    ),
                ));
            }
            appended.map_err(|e| io(&full, e))?;
        } else if ft.is_symlink() {
            return Err(not_plain(&full, "a symlink"));
        } else {
            return Err(not_plain(&full, "not a file or directory"));
        }
    }
    b.into_inner()
        .and_then(|mut w| w.flush())
        .map_err(|e| io(root, e))
}

/// Extracts a world tar into `dst` (created). Only files and directories are accepted, and the
/// tar crate refuses entries that climb out.
pub fn unpack(tar_path: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).map_err(|e| PropelError::io("create", dst, e))?;
    let f = std::fs::File::open(tar_path).map_err(|e| PropelError::io("read", tar_path, e))?;
    let io = |e: std::io::Error| PropelError::io("unpack", tar_path, e);
    let mut a = tar::Archive::new(f);
    a.set_preserve_permissions(true);
    a.set_preserve_mtime(false);
    a.set_overwrite(true);
    for e in a.entries().map_err(io)? {
        let mut e = e.map_err(io)?;
        let kind = e.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            let path = e.path().map(|p| p.display().to_string()).unwrap_or_default();
            return Err(PropelError::Internal(format!(
                "{}: entry {path:?} is a {kind:?}; a world blob holds only files and directories",
                tar_path.display()
            )));
        }
        if !e.unpack_in(dst).map_err(io)? {
            let path = e.path().map(|p| p.display().to_string()).unwrap_or_default();
            return Err(PropelError::Internal(format!(
                "{}: entry {path:?} climbs out of the world directory",
                tar_path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets `p`'s mode (Windows has none to set: the packed modes are its defaults there).
    fn set_mode(p: &Path, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let _ = (p, mode);
    }

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("region")).unwrap();
        std::fs::create_dir_all(root.join("data/sub")).unwrap();
        std::fs::write(root.join("level.dat"), b"lvl").unwrap();
        std::fs::write(root.join("region/r.0.0.mca"), vec![7u8; 5000]).unwrap();
        std::fs::write(root.join("data/sub/x"), b"x").unwrap();
        std::fs::write(root.join("run.sh"), b"#!/bin/sh").unwrap();
        set_mode(&root.join("run.sh"), 0o744);
    }

    fn packed(root: &Path) -> Vec<u8> {
        let mut v = Vec::new();
        pack(root, &mut v).unwrap();
        v
    }

    #[test]
    fn packing_is_deterministic_and_content_sensitive() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        tree(&a);
        // The same tree created in another order, at another time.
        std::fs::create_dir_all(b.join("data/sub")).unwrap();
        std::fs::write(b.join("data/sub/x"), b"x").unwrap();
        std::fs::write(b.join("run.sh"), b"#!/bin/sh").unwrap();
        set_mode(&b.join("run.sh"), 0o700);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::create_dir_all(b.join("region")).unwrap();
        std::fs::write(b.join("region/r.0.0.mca"), vec![7u8; 5000]).unwrap();
        std::fs::write(b.join("level.dat"), b"lvl").unwrap();
        assert_eq!(packed(&a), packed(&b));
        std::fs::write(b.join("level.dat"), b"LVL").unwrap();
        assert_ne!(packed(&a), packed(&b));
        std::fs::write(b.join("level.dat"), b"lvl").unwrap();
        set_mode(&b.join("level.dat"), 0o600);
        assert_eq!(packed(&a), packed(&b), "modes are normalized: 0600 packs as 0644");
        set_mode(&b.join("level.dat"), 0o700);
        if cfg!(unix) {
            assert_ne!(packed(&a), packed(&b), "owner-exec is content");
        }
        assert_eq!(
            (
                packed_mode(true, 0o700),
                packed_mode(false, 0o4755),
                packed_mode(false, 0o600)
            ),
            (0o755, 0o755, 0o644)
        );
    }

    #[test]
    fn tar_paths_use_forward_slashes() {
        let rel = Path::new("region").join("r.0.0.mca");
        assert_eq!(tar_path(&rel).to_str(), Some("region/r.0.0.mca"));
        assert_eq!(tar_path(Path::new("level.dat")).to_str(), Some("level.dat"));
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let names: Vec<String> = tar::Archive::new(std::io::Cursor::new(packed(d.path())))
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_str().unwrap().to_owned())
            .collect();
        assert!(names.contains(&"data/sub/x".to_owned()), "{names:?}");
        assert!(names.iter().all(|n| !n.contains('\\')), "{names:?}");
    }

    #[test]
    fn unpack_restores_the_tree() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("w");
        tree(&src);
        let t = d.path().join("w.tar");
        std::fs::write(&t, packed(&src)).unwrap();
        let out = d.path().join("server/world");
        unpack(&t, &out).unwrap();
        assert_eq!(std::fs::read(out.join("level.dat")).unwrap(), b"lvl");
        assert_eq!(std::fs::read(out.join("region/r.0.0.mca")).unwrap().len(), 5000);
        assert_eq!(std::fs::read(out.join("data/sub/x")).unwrap(), b"x");
        let mode = |p: &str| crate::fsx::mode_of(&std::fs::metadata(out.join(p)).unwrap()) & 0o7777;
        assert_eq!(
            (mode("run.sh"), mode("level.dat"), mode("data")),
            (if cfg!(unix) { 0o755 } else { 0o644 }, 0o644, 0o755)
        );
        // And re-packing the extracted copy gives the same bytes.
        assert_eq!(packed(&out), packed(&src));
        assert!(unpack(&d.path().join("missing.tar"), &out).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_directories_of_plain_entries_pack() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f"), b"").unwrap();
        let e = pack(&d.path().join("f"), Vec::new()).unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");
        assert!(pack(&d.path().join("missing"), Vec::new()).is_err());
        let w = d.path().join("w");
        std::fs::create_dir(&w).unwrap();
        let fifo = w.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path we own.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        let e = pack(&w, Vec::new()).unwrap_err();
        assert!(e.to_string().contains("not a file or directory"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_never_pack_or_unpack() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        std::fs::create_dir(&w).unwrap();
        std::os::unix::fs::symlink("/etc", w.join("plugins")).unwrap();
        let e = pack(&w, Vec::new()).unwrap_err();
        assert!(e.to_string().contains("is a symlink"), "{e}");

        // A blob made by something else: the unpack refuses the link before writing through it.
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "escape", "/etc").unwrap();
        let t = d.path().join("evil.tar");
        std::fs::write(&t, b.into_inner().unwrap()).unwrap();
        let out = d.path().join("out");
        let e = unpack(&t, &out).unwrap_err();
        assert!(e.to_string().contains("only files and directories"), "{e}");
        assert!(std::fs::symlink_metadata(out.join("escape")).is_err());
    }

    #[test]
    fn a_file_that_changes_while_packed_fails_the_pack() {
        struct Grow(PathBuf, bool);
        impl Write for Grow {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if !self.1 {
                    // The header went out; the file grows before its body is read.
                    self.1 = true;
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(&self.0)?
                        .write_all(b"more")?;
                }
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        std::fs::create_dir(&w).unwrap();
        std::fs::write(w.join("level.dat"), b"lvl").unwrap();
        let e = pack(&w, Grow(w.join("level.dat"), false)).unwrap_err();
        assert!(e.to_string().contains("changed while it was packed"), "{e}");
    }
}
