//! The guest root filesystem (spec §2.4 steps 2–5): OCI layers extracted with ownership
//! preserved, Temurin at `/opt/jdk`, Propel's guest payload on top, then `mke2fs -d` — no loop
//! mount, no Docker, no debootstrap.
//!
//! Every path is resolved *inside* the build root: symlinks are followed as the guest would follow
//! them (an absolute target restarts at the build root), so neither a hostile layer nor Debian's
//! merged-`/usr` links (`sbin -> usr/sbin`) can write outside it.

use super::GuestPayload;
use crate::PropelError;
use crate::digest::Digest;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// A file Propel writes into every rootfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootfsFile {
    /// Path inside the guest, relative to `/`.
    pub path: &'static str,
    pub mode: u32,
    pub bytes: &'static [u8],
}

/// `guest/rootfs/`, embedded. `/etc/hosts` is mandatory: without it Paper's `getLocalHost`
/// stalls for minutes offline [A f9]. `java.security.override` sets the positive *and* negative
/// DNS cache TTL to 0 (`-Dsun.net.inetaddr.negative.ttl` is silently ignored [B]).
pub const ROOTFS_FILES: &[RootfsFile] = &[
    RootfsFile {
        path: "etc/hosts",
        mode: 0o644,
        bytes: include_bytes!("../../../../guest/rootfs/etc/hosts"),
    },
    RootfsFile {
        path: "etc/hostname",
        mode: 0o644,
        bytes: include_bytes!("../../../../guest/rootfs/etc/hostname"),
    },
    RootfsFile {
        path: "opt/propel/java.security.override",
        mode: 0o644,
        bytes: include_bytes!("../../../../guest/rootfs/opt/propel/java.security.override"),
    },
];

pub const GUEST_INIT_PATH: &str = "sbin/propel-guest-init";
pub const AGENT_PATH: &str = "opt/propel/propel-guard-agent.jar";
pub const JDK_DIR: &str = "opt/jdk";
/// `/etc/resolv.conf` → `/run/resolv.conf`, which the guest init writes per boot (§4.2).
pub const RESOLV_TARGET: &str = "/run/resolv.conf";
/// Mount points the guest init needs on the read-only root (§4.1), with their modes.
pub const MOUNT_POINTS: &[(&str, u32)] = &[
    ("proc", 0o555),
    ("sys", 0o555),
    ("dev", 0o755),
    ("run", 0o755),
    ("tmp", 0o1777),
    ("srv/paper", 0o755),
    ("srv/server", 0o755),
];
/// Headroom on top of the tree size (spec §2.4 step 4: du + 200 MiB).
pub const HEADROOM_MIB: u64 = 200;

fn io_err(what: &str, p: &Path, e: std::io::Error) -> PropelError {
    PropelError::Internal(format!("{what} {}: {e}", p.display()))
}

/// Splits a tar/guest path into normal components; `None` for `..`, which a layer never needs.
fn components(rel: &Path) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(n) => out.push(PathBuf::from(n)),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Resolves `rel` (relative to the guest `/`) to a host path under `root`, following symlinks
/// in every component *except the last* the way the guest would: an absolute target restarts at
/// `root`, and `..` never climbs above it.
pub fn resolve_in_root(root: &Path, rel: &Path) -> crate::Result<PathBuf> {
    let bad = || PropelError::Internal(format!("unsafe path {:?} in the rootfs", rel.display()));
    let parent = std::ffi::OsStr::new("..");
    let mut todo: Vec<std::ffi::OsString> = components(rel)
        .ok_or_else(bad)?
        .into_iter()
        .rev()
        .map(PathBuf::into_os_string)
        .collect();
    let mut cur: Vec<std::ffi::OsString> = Vec::new();
    let mut hops = 0;
    let host = |cur: &[std::ffi::OsString]| -> PathBuf {
        std::iter::once(root.as_os_str())
            .chain(cur.iter().map(|c| c.as_os_str()))
            .collect()
    };
    while let Some(c) = todo.pop() {
        if c == parent {
            cur.pop();
            continue;
        }
        if todo.is_empty() {
            cur.push(c);
            break;
        }
        cur.push(c);
        let candidate = host(&cur);
        if fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_symlink()) {
            hops += 1;
            if hops > 40 {
                return Err(PropelError::Internal(format!(
                    "symlink loop resolving {}",
                    rel.display()
                )));
            }
            let target = fs::read_link(&candidate).map_err(|e| io_err("readlink", &candidate, e))?;
            cur.pop();
            if target.is_absolute() {
                cur.clear();
            }
            for t in target.components().rev() {
                match t {
                    Component::Normal(n) => todo.push(n.to_os_string()),
                    Component::ParentDir => todo.push(parent.to_os_string()),
                    _ => {}
                }
            }
        }
    }
    Ok(host(&cur))
}

/// Removes whatever is at `p` (file, link or tree); absent is fine.
fn remove_any(p: &Path) -> crate::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p).map_err(|e| io_err("remove", p, e)),
        Ok(_) => fs::remove_file(p).map_err(|e| io_err("remove", p, e)),
        Err(_) => Ok(()),
    }
}

/// How a tarball maps onto the guest tree.
#[derive(Debug, Clone, Copy)]
pub struct TarMapping<'a> {
    /// Strip this leading directory (Temurin's `jdk-25…/`); entries outside it are skipped.
    pub strip: Option<&'a str>,
    /// Then place under this guest directory.
    pub prefix: Option<&'a str>,
    /// Apply OCI whiteouts (`.wh.NAME`, `.wh..wh..opq`).
    pub whiteouts: bool,
    /// Keep the archive's uid/gid (needs root); otherwise files belong to the extracting user.
    pub preserve_owner: bool,
}

fn map_path(m: &TarMapping, raw: &Path) -> Option<PathBuf> {
    let parts = components(raw)?;
    let parts = match m.strip {
        Some(s) => {
            let (first, rest) = parts.split_first()?;
            if first.as_os_str() != s {
                return None;
            }
            rest.to_vec()
        }
        None => parts,
    };
    let mut out: PathBuf = m.prefix.map(PathBuf::from).unwrap_or_default();
    out.extend(parts);
    Some(out)
}

/// Extracts a tar stream into the guest tree at `root`. Returns the number of entries applied.
pub fn apply_tar(root: &Path, reader: impl Read, m: &TarMapping) -> crate::Result<u64> {
    let mut ar = tar::Archive::new(reader);
    ar.set_preserve_ownerships(m.preserve_owner);
    let mut n = 0;
    let entries = ar.entries().map_err(|e| io_err("read tar", root, e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| io_err("read tar entry in", root, e))?;
        let raw = entry
            .path()
            .map_err(|e| io_err("tar path in", root, e))?
            .into_owned();
        let Some(rel) = map_path(m, &raw) else {
            if components(&raw).is_none() {
                return Err(PropelError::Internal(format!(
                    "tar entry {} escapes the root",
                    raw.display()
                )));
            }
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue; // the archive's own top directory, when nothing prefixes it
        }
        let name = rel.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if m.whiteouts && name.starts_with(".wh.") {
            // The whiteout's own path, unresolved in its last component: its parent is the dir.
            let wh = resolve_in_root(root, &rel)?;
            let dir = wh.parent().unwrap_or(root).to_path_buf();
            if name == ".wh..wh..opq" {
                if let Ok(rd) = fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        remove_any(&e.path())?;
                    }
                }
            } else {
                remove_any(&dir.join(&name[4..]))?;
            }
            n += 1;
            continue;
        }
        let dst = resolve_in_root(root, &rel)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("mkdir", parent, e))?;
        }
        let kind = entry.header().entry_type();
        match fs::symlink_metadata(&dst) {
            Ok(meta) if meta.is_dir() && kind.is_dir() => {}
            Ok(_) => remove_any(&dst)?,
            Err(_) => {}
        }
        if kind.is_hard_link() {
            let target = entry
                .link_name()
                .map_err(|e| io_err("tar link in", root, e))?
                .ok_or_else(|| PropelError::Internal(format!("hard link {} has no target", raw.display())))?
                .into_owned();
            let target_rel = map_path(m, &target).ok_or_else(|| {
                PropelError::Internal(format!(
                    "hard link target {} is outside the archive root",
                    target.display()
                ))
            })?;
            let src = resolve_in_root(root, &target_rel)?;
            fs::hard_link(&src, &dst).map_err(|e| io_err("link", &dst, e))?;
        } else {
            entry.set_preserve_permissions(true);
            entry.set_preserve_mtime(true);
            entry.set_unpack_xattrs(false);
            entry.unpack(&dst).map_err(|e| io_err("unpack", &dst, e))?;
        }
        n += 1;
    }
    Ok(n)
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) -> crate::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| io_err("chmod", p, e))
}

#[cfg(unix)]
fn chown_root(p: &Path, enabled: bool) -> crate::Result<()> {
    if enabled {
        std::os::unix::fs::lchown(p, Some(0), Some(0)).map_err(|e| io_err("chown", p, e))?;
    }
    Ok(())
}

/// Writes one payload file (parents created 0755, owned by root when `as_root`).
fn put_file(root: &Path, rel: &str, bytes: &[u8], mode: u32, as_root: bool) -> crate::Result<()> {
    let dst = resolve_in_root(root, Path::new(rel))?;
    if let Some(parent) = dst.parent() {
        mkdirs(root, parent, as_root)?;
    }
    remove_any(&dst)?;
    fs::write(&dst, bytes).map_err(|e| io_err("write", &dst, e))?;
    chmod(&dst, mode)?;
    chown_root(&dst, as_root)
}

fn mkdirs(root: &Path, dir: &Path, as_root: bool) -> crate::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(p) = dir.parent().filter(|p| p.starts_with(root)) {
        mkdirs(root, p, as_root)?;
    }
    fs::create_dir(dir).map_err(|e| io_err("mkdir", dir, e))?;
    chmod(dir, 0o755)?;
    chown_root(dir, as_root)
}

/// Step 3: Propel's payload over the extracted base + JDK.
pub fn overlay_payload(root: &Path, payload: &GuestPayload, as_root: bool) -> crate::Result<()> {
    put_file(root, GUEST_INIT_PATH, &payload.guest_init, 0o755, as_root)?;
    put_file(root, AGENT_PATH, &payload.agent_jar, 0o644, as_root)?;
    for f in ROOTFS_FILES {
        put_file(root, f.path, f.bytes, f.mode, as_root)?;
    }
    let resolv = resolve_in_root(root, Path::new("etc/resolv.conf"))?;
    remove_any(&resolv)?;
    std::os::unix::fs::symlink(RESOLV_TARGET, &resolv).map_err(|e| io_err("symlink", &resolv, e))?;
    chown_root(&resolv, as_root)?;
    for (dir, mode) in MOUNT_POINTS {
        let d = resolve_in_root(root, Path::new(dir))?;
        mkdirs(root, &d, as_root)?;
        chmod(&d, *mode)?;
    }
    for debris in [".dockerenv", ".dockerinit"] {
        remove_any(&root.join(debris))?;
    }
    Ok(())
}

/// Bytes the tree occupies, rounded up per inode to 4 KiB blocks (an ext4 `du`).
pub fn tree_bytes(dir: &Path) -> crate::Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        total += 4096;
        for e in fs::read_dir(&d).map_err(|e| io_err("read", &d, e))? {
            let e = e.map_err(|e| io_err("read", &d, e))?;
            let m = fs::symlink_metadata(e.path()).map_err(|er| io_err("stat", &e.path(), er))?;
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len().div_ceil(4096).max(1) * 4096;
            }
        }
    }
    Ok(total)
}

/// Image size: tree + headroom, in MiB.
pub fn image_mib(tree_bytes: u64) -> u64 {
    tree_bytes.div_ceil(1 << 20) + HEADROOM_MIB
}

/// A filesystem UUID derived from `assets_hash` (RFC 4122 variant, version 8 "custom"), so a
/// given asset set always carries the same UUID.
pub fn uuid_for(assets_hash: &Digest) -> String {
    let mut b = [0u8; 16];
    b.copy_from_slice(&assets_hash.0[..16]);
    b[6] = (b[6] & 0x0f) | 0x80;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// The `mke2fs` invocation for step 4.
pub fn mke2fs_args(dir: &Path, img: &Path, assets_hash: &Digest, size_mib: u64) -> Vec<String> {
    let uuid = uuid_for(assets_hash);
    vec![
        "-q".into(),
        "-F".into(),
        "-t".into(),
        "ext4".into(),
        "-L".into(),
        "propel-root".into(),
        "-U".into(),
        uuid.clone(),
        "-m".into(),
        "0".into(),
        "-E".into(),
        format!("root_owner=0:0,hash_seed={uuid}"),
        "-d".into(),
        dir.display().to_string(),
        img.display().to_string(),
        format!("{size_mib}M"),
    ]
}

/// `mke2fs` from `PATH`, or the sbin directories `sudo` may leave out.
pub fn find_mke2fs() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|d| d.join("mke2fs"))
        .find(|p| p.is_file())
}

/// Step 4: packs `dir` into an ext4 image at `img`.
pub fn mke2fs(dir: &Path, img: &Path, assets_hash: &Digest) -> crate::Result<u64> {
    let bin = find_mke2fs().ok_or_else(|| PropelError::EnvUnsupported {
        message: "mke2fs not found".into(),
        remedy: Some("install e2fsprogs (`sudo apt-get install e2fsprogs`)".into()),
    })?;
    let size = image_mib(tree_bytes(dir)?);
    let out = Command::new(&bin)
        .args(mke2fs_args(dir, img, assets_hash, size))
        .output()
        .map_err(|e| io_err("run", &bin, e))?;
    if !out.status.success() {
        return Err(PropelError::Internal(format!(
            "mke2fs failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(size)
}

#[cfg(test)]
pub(crate) mod tests;
