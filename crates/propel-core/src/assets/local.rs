//! [`LocalBuildProvider`] (v0.1): downloads every pinned input into `runtime/dl/` (verified,
//! cached by sha256), installs Firecracker and the kernel, and builds the rootfs on this host
//! (spec §2.4).

use super::download::{Http, Transport, fetch_verified, sha256_file};
use super::installed::InstalledFile;
use super::rootfs::{self, TarMapping};
use super::{AssetPlan, AssetProvider, AssetStore, DownloadStats, Progress, RuntimeAssets, oci};
use crate::PropelError;
use crate::digest::Sha256Hex;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug)]
pub struct LocalBuildProvider {
    pub http: Http,
    /// Keep layer uid/gid when extracting (true when running as root, which `propel setup`
    /// requires; tests run without it).
    pub preserve_owner: bool,
    /// Packs the staged tree into an image (`mke2fs -d`; tests substitute a recorder).
    pub pack: Pack,
}

/// `(tree, image, assets_hash) → image MiB`.
pub type Pack = fn(&Path, &Path, &crate::digest::Digest) -> crate::Result<u64>;

impl LocalBuildProvider {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        LocalBuildProvider {
            http: Http::new(transport),
            preserve_owner: is_root(),
            pack: rootfs::mke2fs,
        }
    }
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn io_err(what: &str, p: &Path, e: std::io::Error) -> PropelError {
    PropelError::Internal(format!("{what} {}: {e}", p.display()))
}

/// Removes a scratch directory when dropped (success or failure), and its parent `.build/` once
/// no other run's scratch is left in it.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        if let Some(parent) = self.0.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// An exclusive `flock` on `runtime/.lock`, so two concurrent `setup`s don't interleave.
struct InstallLock(#[allow(dead_code)] fs::File);
impl InstallLock {
    fn take(store: &AssetStore) -> crate::Result<InstallLock> {
        use std::os::fd::AsRawFd;
        let p = store.runtime.join(".lock");
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&p)
            .map_err(|e| io_err("open", &p, e))?;
        // SAFETY: a valid fd we own; flock blocks until the other installer finishes.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io_err("lock", &p, std::io::Error::last_os_error()));
        }
        Ok(InstallLock(f))
    }
}

fn op_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) -> crate::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| io_err("chmod", p, e))
}

fn gunzip(p: &Path) -> crate::Result<impl Read> {
    let f = fs::File::open(p).map_err(|e| io_err("open", p, e))?;
    Ok(flate2::read::MultiGzDecoder::new(
        std::io::BufReader::with_capacity(1 << 20, f),
    ))
}

impl LocalBuildProvider {
    /// A verified download cache entry for `sha256`, fetching it on a miss.
    fn input(
        &self,
        store: &AssetStore,
        what: &str,
        url: &str,
        sha256: &Sha256Hex,
        stats: &mut DownloadStats,
        p: &dyn Progress,
    ) -> crate::Result<PathBuf> {
        let dst = store.dl(sha256);
        if dst.is_file() {
            if sha256_file(&dst).is_ok_and(|h| h == *sha256) {
                stats.cached += 1;
                return Ok(dst);
            }
            fs::remove_file(&dst).map_err(|e| io_err("remove", &dst, e))?;
        }
        p.step(&format!("Downloading {what}"));
        let n = fetch_verified(&self.http, url, &[], sha256, &dst)?;
        stats.downloads += 1;
        stats.bytes += n;
        Ok(dst)
    }

    fn layer(
        &self,
        store: &AssetStore,
        plan: &AssetPlan,
        l: &super::Layer,
        stats: &mut DownloadStats,
        p: &dyn Progress,
    ) -> crate::Result<PathBuf> {
        let sha = Sha256Hex(l.digest.0);
        let dst = store.dl(&sha);
        if dst.is_file() {
            if sha256_file(&dst).is_ok_and(|h| h == sha) {
                stats.cached += 1;
                return Ok(dst);
            }
            fs::remove_file(&dst).map_err(|e| io_err("remove", &dst, e))?;
        }
        p.step(&format!(
            "Downloading {} layer {}",
            plan.base_image,
            &l.digest.to_string()[..19]
        ));
        let n = oci::fetch_blob(&self.http, &plan.sources, &l.digest, &dst)?;
        stats.downloads += 1;
        stats.bytes += n;
        Ok(dst)
    }
}

/// Copies one member out of a `.tgz` into `dst` (via `.partial`), requiring its sha256.
pub fn extract_member(
    tgz: &Path,
    member: &str,
    dst: &Path,
    sha256: &Sha256Hex,
    mode: u32,
) -> crate::Result<()> {
    let mut ar = tar::Archive::new(gunzip(tgz)?);
    let entries = ar.entries().map_err(|e| io_err("read", tgz, e))?;
    for e in entries {
        let mut e = e.map_err(|er| io_err("read", tgz, er))?;
        if e.path().ok().as_deref() != Some(Path::new(member)) {
            continue;
        }
        let parent = dst.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent).map_err(|er| io_err("mkdir", parent, er))?;
        let partial = dst.with_extension("partial");
        let mut out = fs::File::create(&partial).map_err(|er| io_err("create", &partial, er))?;
        let mut buf = Vec::new();
        e.read_to_end(&mut buf).map_err(|er| io_err("read", tgz, er))?;
        out.write_all(&buf).map_err(|er| io_err("write", &partial, er))?;
        drop(out);
        let got = Sha256Hex::of(&buf);
        if got != *sha256 {
            let _ = fs::remove_file(&partial);
            return Err(PropelError::Internal(format!(
                "{member} in {} has sha256 {got}, the lock pins {sha256}",
                tgz.display()
            )));
        }
        chmod(&partial, mode)?;
        return fs::rename(&partial, dst).map_err(|er| io_err("rename", dst, er));
    }
    Err(PropelError::Internal(format!(
        "{} has no member {member}",
        tgz.display()
    )))
}

/// Installed copy of a verified input: present with the right hash, or copied fresh.
fn install_copy(src: &Path, dst: &Path, sha256: &Sha256Hex, mode: u32) -> crate::Result<()> {
    if sha256_file(dst).is_ok_and(|h| h == *sha256) {
        return chmod(dst, mode);
    }
    let parent = dst.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| io_err("mkdir", parent, e))?;
    let partial = dst.with_extension("partial");
    let _ = fs::remove_file(&partial);
    fs::copy(src, &partial).map_err(|e| io_err("copy", &partial, e))?;
    chmod(&partial, mode)?;
    let _ = fs::remove_file(dst);
    fs::rename(&partial, dst).map_err(|e| io_err("rename", dst, e))
}

/// Steps 2–5: extracts the layers and the JDK, overlays the payload, `mke2fs -d`, publishes
/// `rootfs/sha256-<hex>.ext4` read-only.
pub fn build_rootfs(
    store: &AssetStore,
    plan: &AssetPlan,
    layers: &[PathBuf],
    jdk_tgz: &Path,
    preserve_owner: bool,
    pack: Pack,
    p: &dyn Progress,
) -> crate::Result<PathBuf> {
    let hash = plan.assets_hash();
    let img = store.rootfs(&hash);
    let op = op_id();
    let scratch = Scratch(store.build_dir().join(&op));
    let root = scratch.0.join("root");
    fs::create_dir_all(&root).map_err(|e| io_err("mkdir", &root, e))?;
    chmod(&root, 0o755)?;
    p.step(&format!(
        "Building the guest root filesystem ({})",
        plan.base_image
    ));
    for l in layers {
        rootfs::apply_tar(
            &root,
            gunzip(l)?,
            &TarMapping {
                strip: None,
                prefix: None,
                whiteouts: true,
                preserve_owner,
            },
        )?;
    }
    rootfs::apply_tar(
        &root,
        gunzip(jdk_tgz)?,
        &TarMapping {
            strip: Some(&plan.jdk.strip),
            prefix: Some(rootfs::JDK_DIR),
            whiteouts: false,
            preserve_owner: false,
        },
    )?;
    if !root.join(rootfs::JDK_DIR).join("bin/java").is_file() {
        return Err(PropelError::Internal(format!(
            "the JDK tarball has no {}/bin/java",
            plan.jdk.strip
        )));
    }
    rootfs::overlay_payload(&root, &plan.payload, preserve_owner)?;
    let dir = img.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(|e| io_err("mkdir", dir, e))?;
    let tmp = dir.join(format!(".tmp-{op}.ext4"));
    let result = pack(&root, &tmp, &hash).and_then(|_| {
        chmod(&tmp, 0o444)?;
        fs::rename(&tmp, &img).map_err(|e| io_err("rename", &img, e))
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map(|()| img)
}

impl AssetProvider for LocalBuildProvider {
    fn id(&self) -> &'static str {
        "local-build"
    }

    fn ensure(
        &self,
        plan: &AssetPlan,
        store: &AssetStore,
        p: &dyn Progress,
    ) -> crate::Result<(RuntimeAssets, DownloadStats)> {
        if plan.payload.guest_init.is_empty() {
            return Err(PropelError::EnvUnsupported {
                message: "dev build without guest init".into(),
                remedy: Some("use `cargo xtask dist`".into()),
            });
        }
        fs::create_dir_all(&store.runtime).map_err(|e| io_err("mkdir", &store.runtime, e))?;
        let _lock = InstallLock::take(store)?;
        // Crashed earlier runs leave scratch behind; nothing else uses `.build/`.
        let _ = fs::remove_dir_all(store.build_dir());
        let mut stats = DownloadStats::default();

        let fc_tgz = self.input(
            store,
            &format!("Firecracker {}", plan.firecracker_version),
            &plan.firecracker.url,
            &plan.firecracker.sha256,
            &mut stats,
            p,
        )?;
        let kernel_dl = self.input(
            store,
            &format!("guest kernel {}", plan.kernel_version),
            &plan.kernel.url,
            &plan.kernel.sha256,
            &mut stats,
            p,
        )?;
        let jdk_tgz = self.input(
            store,
            &format!("Temurin {}", plan.jdk_version),
            &plan.jdk.url,
            &plan.jdk.sha256,
            &mut stats,
            p,
        )?;
        let layers = plan
            .base
            .layers
            .iter()
            .map(|l| self.layer(store, plan, l, &mut stats, p))
            .collect::<crate::Result<Vec<_>>>()?;

        let fc = store.firecracker(&plan.firecracker_version, plan.arch);
        if !sha256_file(&fc).is_ok_and(|h| h == plan.firecracker.binary_sha256) {
            p.step(&format!("Installing Firecracker {}", plan.firecracker_version));
            extract_member(
                &fc_tgz,
                &plan.firecracker.member,
                &fc,
                &plan.firecracker.binary_sha256,
                0o755,
            )?;
        }
        let kernel = store.kernel(&plan.kernel_version, plan.arch);
        install_copy(&kernel_dl, &kernel, &plan.kernel.sha256, 0o444)?;

        let hash = plan.assets_hash();
        let mut img = store.rootfs(&hash);
        if !img.is_file() {
            img = build_rootfs(store, plan, &layers, &jdk_tgz, self.preserve_owner, self.pack, p)?;
        }
        p.step("Recording installed assets");
        Ok((
            RuntimeAssets {
                assets_hash: hash,
                firecracker: InstalledFile::record(&fc)?,
                kernel: InstalledFile::record(&kernel)?,
                rootfs: InstalledFile::record(&img)?,
            },
            stats,
        ))
    }
}

#[cfg(test)]
mod tests;
