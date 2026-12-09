//! `[world] path = "…"`: a directory packed into a deterministic tar blob, extracted as
//! `<level-name>/` in the server dir before the bake.
//!
//! Deterministic: entries in byte order of their relative path, directories before their
//! contents, mtime 0, uid/gid 0, no owner names, permission bits kept (`& 0o7777`). Only regular
//! files, directories and symlinks are allowed. The same tree always yields the same bytes, so the
//! world's sha256 — and through it `recipe_hash` — only changes when the content does.

use crate::{PropelError, Result};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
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
        h.set_mode(m.permissions().mode() & 0o7777);
        let ft = m.file_type();
        if ft.is_dir() {
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            b.append_data(&mut h, &rel, std::io::empty())
                .map_err(|e| io(&full, e))?;
        } else if ft.is_file() {
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(m.len());
            let f = std::fs::File::open(&full).map_err(|e| io(&full, e))?;
            b.append_data(&mut h, &rel, f).map_err(|e| io(&full, e))?;
        } else if ft.is_symlink() {
            let target = std::fs::read_link(&full).map_err(|e| io(&full, e))?;
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            b.append_link(&mut h, &rel, &target).map_err(|e| io(&full, e))?;
        } else {
            return Err(PropelError::recipe_invalid(
                None,
                format!(
                    "world.path: {} is not a file, directory or symlink",
                    full.display()
                ),
            ));
        }
    }
    b.into_inner()
        .and_then(|mut w| w.flush())
        .map_err(|e| io(root, e))
}

/// Extracts a world tar into `dst` (created). The tar crate refuses entries that climb out.
pub fn unpack(tar_path: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).map_err(|e| PropelError::io("create", dst, e))?;
    let f = std::fs::File::open(tar_path).map_err(|e| PropelError::io("read", tar_path, e))?;
    let mut a = tar::Archive::new(f);
    a.set_preserve_permissions(true);
    a.set_preserve_mtime(false);
    a.set_overwrite(true);
    a.unpack(dst).map_err(|e| PropelError::io("unpack", tar_path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("region")).unwrap();
        std::fs::create_dir_all(root.join("data/sub")).unwrap();
        std::fs::write(root.join("level.dat"), b"lvl").unwrap();
        std::fs::write(root.join("region/r.0.0.mca"), vec![7u8; 5000]).unwrap();
        std::fs::write(root.join("data/sub/x"), b"x").unwrap();
        std::os::unix::fs::symlink("level.dat", root.join("link")).unwrap();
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
        std::os::unix::fs::symlink("level.dat", b.join("link")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::create_dir_all(b.join("region")).unwrap();
        std::fs::write(b.join("region/r.0.0.mca"), vec![7u8; 5000]).unwrap();
        std::fs::write(b.join("level.dat"), b"lvl").unwrap();
        assert_eq!(packed(&a), packed(&b));
        std::fs::write(b.join("level.dat"), b"LVL").unwrap();
        assert_ne!(packed(&a), packed(&b));
        std::fs::write(b.join("level.dat"), b"lvl").unwrap();
        std::fs::set_permissions(b.join("level.dat"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_ne!(packed(&a), packed(&b), "modes are content");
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
        assert_eq!(
            std::fs::read_link(out.join("link")).unwrap(),
            Path::new("level.dat")
        );
        // And re-packing the extracted copy gives the same bytes.
        assert_eq!(packed(&out), packed(&src));
        assert!(unpack(&d.path().join("missing.tar"), &out).is_err());
    }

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
        assert!(e.to_string().contains("not a file, directory or symlink"), "{e}");
    }
}
