//! The gVisor backend on Linux (root): a sandbox's host resources behind one guard
//! ([`Sandbox`]), the sandbox roots, and the cleanup of what a previous daemon left.

use super::{
    CHECKPOINT_IMG, PAGES_IMG, PAGES_META_IMG, Runtime, SandboxSpec, checkpoint_args, delete_args,
    pause_args, plumb_plan, unplumb_plan,
};
use crate::net::slots::Slot;
use crate::setup::{RealRunner, Runner};
use crate::{PropelError, Result};
use std::path::{Path, PathBuf};

fn run_plan(runner: &dyn Runner, plan: &[Vec<String>]) -> Result<()> {
    for c in plan {
        let argv: Vec<&str> = c.iter().map(String::as_str).collect();
        runner.run(&argv)?;
    }
    Ok(())
}

/// Best effort: every step runs whatever failed before.
fn run_all(runner: &dyn Runner, plan: &[Vec<String>]) {
    for c in plan {
        let argv: Vec<&str> = c.iter().map(String::as_str).collect();
        let _ = runner.run(&argv);
    }
}

/// `runsc` failing is the sandbox's failure, with its own words.
fn runsc(bin: &Path, args: &[String], what: &str) -> Result<()> {
    crate::tool::run(bin, args, &[0])
        .map(drop)
        .map_err(|e| PropelError::Internal(format!("runsc {what}: {e}")))
}

/// A sandbox's host resources, from its netns on: dropping it deletes the sandbox (whatever is
/// left of it), unmounts runsc's `null-netns`, removes the sandbox netns and `gv0`, and a
/// restore's image dir. `runsc` itself is the instance's child, killed before this drops.
#[derive(Debug)]
pub struct Sandbox {
    runsc: PathBuf,
    state: PathBuf,
    id: String,
    slot: Slot,
    /// A restore's image dir: removed with the sandbox.
    pub image: Option<PathBuf>,
}

impl Sandbox {
    /// Everything before `runsc` starts: the sandbox netns rebuilt (`eth0` ↔ `gv0`), the state
    /// dir, the bundle's `config.json` and the instance's `v.sock` naming the control port.
    pub fn prepare(runsc_bin: &Path, spec: &SandboxSpec, slot: &Slot) -> Result<Sandbox> {
        let sb = Sandbox {
            runsc: runsc_bin.to_path_buf(),
            state: spec.state_dir(),
            id: spec.id.clone(),
            slot: *slot,
            image: None,
        };
        run_all(&RealRunner, &unplumb_plan(slot));
        run_plan(&RealRunner, &plumb_plan(slot))?;
        for d in [spec.state_dir(), spec.bundle_dir()] {
            std::fs::create_dir_all(&d).map_err(|e| PropelError::io("create", &d, e))?;
        }
        crate::fsx::write_json(&spec.bundle_dir().join("config.json"), &spec.oci_config(), 0o600)?;
        crate::vsock::write_tcp_endpoint(
            &spec.dir.join(propel_proto::guest::VSOCK_UDS),
            super::control_addr(slot),
        )?;
        Ok(sb)
    }

    /// `runsc pause`: the sandbox stops running; it is never resumed.
    pub fn pause(&self) -> Result<()> {
        runsc(&self.runsc, &pause_args(&self.state, &self.id), "pause")
    }

    /// `runsc checkpoint` of the paused sandbox into `dst` (uncompressed).
    pub fn checkpoint(&self, dst: &Path) -> Result<()> {
        runsc(
            &self.runsc,
            &checkpoint_args(&self.state, &self.id, dst),
            "checkpoint",
        )
    }

    /// Deletes the sandbox and undoes [`Sandbox::prepare`] (best effort).
    fn destroy(&mut self) {
        let _ = crate::tool::run(&self.runsc, &delete_args(&self.state, &self.id), &[0, 1, 128]);
        unmount_null_netns(&self.state);
        run_all(&RealRunner, &unplumb_plan(&self.slot));
        if let Some(d) = self.image.take() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// Unmounts every `null-netns` runsc left under `under` (lazily: nothing may use it).
pub fn unmount_null_netns(under: &Path) -> usize {
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut n = 0;
    for m in super::null_netns_mounts(&info, under) {
        let Ok(c) = std::ffi::CString::new(m.as_os_str().as_encoded_bytes()) else {
            continue;
        };
        // SAFETY: umount2 of a path we own, with a valid C string.
        if unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) } == 0 {
            n += 1;
        }
    }
    n
}

/// A restore's image dir for checkpoint files in `snapshot_dir` and hot pages `hot`: `dir`
/// with `checkpoint.img` and `pages_meta.img` copied and `pages.img` hard-linked to the hot
/// file (runsc opens them beneath the dir, refusing symlinks; a copy when the link can't be
/// made). Returns `dir`.
pub fn restore_image(dir: &Path, vmstate: &Path, pages_meta: &Path, hot: &Path) -> Result<PathBuf> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    let copy = |src: &Path, name: &str| {
        let dst = dir.join(name);
        std::fs::copy(src, &dst)
            .map(drop)
            .map_err(|e| PropelError::io("copy", src, e))
    };
    copy(vmstate, CHECKPOINT_IMG)?;
    copy(pages_meta, PAGES_META_IMG)?;
    let pages = dir.join(PAGES_IMG);
    if std::fs::hard_link(hot, &pages).is_err() {
        copy(hot, PAGES_IMG)?;
    }
    Ok(dir.to_path_buf())
}

fn lock(path: &Path) -> Result<std::fs::File> {
    crate::fsx::lock_file(path, true)?
        .ok_or_else(|| PropelError::Internal(format!("lock {}", path.display())))
}

/// `debugfs rdump` of image `img`'s root into the existing directory `out`.
fn rdump(img: &Path, out: &Path) -> Result<()> {
    let debugfs = crate::tool::e2fsprogs("debugfs")?;
    let o = crate::tool::run(
        &debugfs,
        &[
            "-R".into(),
            format!("rdump / {}", out.display()),
            img.display().to_string(),
        ],
        &[0],
    )?;
    // debugfs reports a failed rdump on stderr and still exits 0.
    let err = String::from_utf8_lossy(&o.stderr);
    match err.lines().find(|l| l.starts_with("rdump:")) {
        Some(l) => Err(PropelError::Internal(format!(
            "debugfs rdump {}: {l}",
            img.display()
        ))),
        None => Ok(()),
    }
}

/// Unpacks `img` into the new directory `dst` (built beside it, then renamed: present means
/// complete), dropping `lost+found`.
pub fn unpack(img: &Path, dst: &Path) -> Result<()> {
    let tmp = crate::fsx::temp_sibling(dst);
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| PropelError::io("create", &tmp, e))?;
    let guard = crate::fsx::RemoveOnDrop::new(&tmp);
    rdump(img, &tmp)?;
    let _ = std::fs::remove_dir(tmp.join("lost+found"));
    std::fs::rename(&tmp, dst).map_err(|e| PropelError::io("rename", dst, e))?;
    guard.disarm();
    Ok(())
}

/// The runtime's rootfs, unpacked once.
pub fn ensure_rootfs(rt: &Runtime) -> Result<()> {
    if rt.rootfs_dir.is_dir() {
        return Ok(());
    }
    let parent = crate::fsx::parent_dir(&rt.rootfs_dir);
    std::fs::create_dir_all(parent).map_err(|e| PropelError::io("create", parent, e))?;
    let _l = lock(&parent.join(".lock"))?;
    if rt.rootfs_dir.is_dir() {
        return Ok(());
    }
    unpack(&rt.rootfs_image, &rt.rootfs_dir)
}

/// The record beside a root naming its server image (what [`sweep_roots`] checks).
fn root_record(root: &Path) -> PathBuf {
    root.with_extension("image")
}

/// The sandbox root for server image `image`: the rootfs hard-linked (`cp -al`) with the
/// image's server dir unpacked into `srv/server`. Built once per image, beside its final name.
pub fn ensure_root(rt: &Runtime, image: &Path) -> Result<PathBuf> {
    let dir = rt.root_dir(image);
    if dir.is_dir() {
        return Ok(dir);
    }
    ensure_rootfs(rt)?;
    std::fs::create_dir_all(&rt.roots).map_err(|e| PropelError::io("create", &rt.roots, e))?;
    let _l = lock(&dir.with_extension("lock"))?;
    if dir.is_dir() {
        return Ok(dir);
    }
    let tmp = crate::fsx::temp_sibling(&dir);
    let _ = std::fs::remove_dir_all(&tmp);
    let guard = crate::fsx::RemoveOnDrop::new(&tmp);
    crate::tool::run(
        Path::new("cp"),
        &[
            "-a".into(),
            "-l".into(),
            rt.rootfs_dir.display().to_string(),
            tmp.display().to_string(),
        ],
        &[0],
    )?;
    let srv = tmp.join(propel_proto::guest::SERVER_DIR.trim_start_matches('/'));
    let _ = std::fs::remove_dir_all(&srv);
    std::fs::create_dir_all(&srv).map_err(|e| PropelError::io("create", &srv, e))?;
    rdump(image, &srv)?;
    let _ = std::fs::remove_dir(srv.join("lost+found"));
    crate::fsx::write_atomic(&root_record(&dir), image.as_os_str().as_encoded_bytes(), 0o644)?;
    std::fs::rename(&tmp, &dir).map_err(|e| PropelError::io("rename", &dir, e))?;
    guard.disarm();
    Ok(dir)
}

/// Removes the roots whose server image is gone (and leftovers of interrupted builds). Returns
/// how many.
pub fn sweep_roots(roots: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(roots) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let stale = if crate::fsx::is_temp_sibling(&name) {
            true
        } else if p.is_dir() {
            std::fs::read(root_record(&p))
                .map(|b| !Path::new(&String::from_utf8_lossy(&b).into_owned()).exists())
                .unwrap_or(true)
        } else {
            false
        };
        if stale {
            let _ = std::fs::remove_dir_all(&p);
            let _ = std::fs::remove_file(root_record(&p));
            n += 1;
        }
    }
    n
}

/// What a previous daemon's sandboxes left: every `null-netns` under `instances`, every
/// `propel-g<n>` netns. Their `runsc` processes went with their cgroups (or their parent).
pub fn sweep(instances: &Path) -> usize {
    let mut n = unmount_null_netns(instances);
    let names: Vec<String> = std::fs::read_dir(crate::net::slots::NETNS_DIR)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    for ns in super::inner_netns_names(names.iter().map(String::as_str)) {
        if RealRunner.run(&["ip", "netns", "del", &ns]).is_ok() {
            n += 1;
        }
    }
    n
}

/// Installs (`true`) or removes the host rule keeping the control port root's
/// ([`super::control_guard_rule`]); installing is idempotent.
pub fn guard_control(slots_cidr: &str, on: bool) -> Result<()> {
    let r = |op: &str| super::control_guard_rule(op, slots_cidr);
    let present = run_plan(&RealRunner, &[r("-C")]).is_ok();
    match (on, present) {
        (true, false) => run_plan(&RealRunner, &[r("-I")]),
        (false, true) => run_plan(&RealRunner, &[r("-D")]),
        _ => Ok(()),
    }
}

/// The name runsc's checkpoint gives a file, for the snapshot's files.
pub fn checkpoint_files(dst: &Path) -> (PathBuf, PathBuf, PathBuf) {
    (
        dst.join(CHECKPOINT_IMG),
        dst.join(PAGES_IMG),
        dst.join(PAGES_META_IMG),
    )
}

#[cfg(test)]
mod tests;
