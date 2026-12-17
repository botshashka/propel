//! `propel uninstall [--force] [--purge]` (docs/api-v1.md, "Machine CLI"): the reverse of
//! `propel setup` on this host (`--host` doesn't apply: it removes this host's daemon).
//!
//! - **Linux** (root): refused while the daemon runs instances, builds or background jobs
//!   unless `--force` (asked without waking it, [`crate::connect::awake_local`]); then
//!   [`propel_core::setup::remove`]: the units stopped, disabled and removed, the udev rule, the
//!   modprobe option and the root-owned copy of the binary. `/var/lib/propel` (snapshots,
//!   images, volumes) stays unless `--purge`, which also removes it and `/run/propel`.
//! - **macOS, Windows** (a [`VmBridge`]): refused while the VM's daemon is busy unless
//!   `--force`; then the VM (Lima's `propel-vm`, the `propel` WSL2 distro) is deleted with
//!   everything in it, as `vm destroy --force` does, along with the mirrored API token and the
//!   bridge's files and lock. `--purge` also removes the bridge's state directories (Lima's home,
//!   the distro's directory, the rootfs cache).
//!
//! Each run removes what is there, so a second one finds nothing and succeeds.

use crate::bridge::VmBridge;
use crate::cli::UninstallArgs;
use crate::ctx::Ctx;
use crate::{Out, emit_json, line};
use propel_core::setup::{RemoveOptions, RemoveReport};
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;

/// What `propel uninstall --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Uninstalled {
    pub schema: &'static str,
    /// The bridge's VM (macOS, Windows); `null` on Linux.
    pub vm: Option<VmRemoved>,
    /// The systemd units stopped, disabled and removed (Linux).
    pub units: Vec<String>,
    /// Every file and directory removed.
    pub removed: Vec<PathBuf>,
    /// The data directories removed by `--purge`.
    pub purged: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmRemoved {
    pub name: &'static str,
    /// It existed and was deleted.
    pub deleted: bool,
}

pub fn run(ctx: &Ctx, a: &UninstallArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let r = match &ctx.bridge {
        Some(b) => {
            let mut sp = crate::ui::Spinner::transient(o.ui, o.quiet || o.json, std::time::Duration::ZERO);
            let r = bridged(b.as_ref(), a, &mut |m: &str| {
                if sp.is_live() {
                    crate::vm::progress(&mut sp, m);
                } else if !o.quiet {
                    let _ = writeln!(err, "{m}");
                }
            });
            if r.is_ok() {
                sp.finish_phase(None);
            }
            sp.clear();
            r?
        }
        None => linux(ctx, a)?,
    };
    show(&r, a, o, out)
}

/// The `in_use` refusal of an uninstall that would end what `what` runs; `hint` forces it.
fn busy(name: &str, what: &str, hint: &str) -> PropelError {
    crate::hinted(
        ErrorCode::InUse,
        format!("{name} runs {what}; uninstalling ends them"),
        hint,
        serde_json::json!({ "kind": "daemon", "id": name }),
    )
}

fn linux(ctx: &Ctx, a: &UninstallArgs) -> Result<Uninstalled> {
    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "propel uninstall removes systemd units and files under /etc, so it needs root".into(),
            remedy: Some(format!(
                "sudo propel uninstall{}{}",
                if a.force { " --force" } else { "" },
                if a.purge { " --purge" } else { "" }
            )),
        });
    }
    if !a.force
        && let Some((h, c)) = crate::connect::awake_local(ctx, None)?
        && let Some(what) = crate::vm::busy_of(&h, &c.with_timeout(crate::connect::PROBE_TIMEOUT))
    {
        return Err(busy(
            "the propel daemon",
            &what,
            &format!(
                "sudo propel uninstall --force{}",
                if a.purge { " --purge" } else { "" }
            ),
        ));
    }
    let purge = if a.purge {
        vec![ctx.propel_home.clone(), ctx.run_dir.clone()]
    } else {
        Vec::new()
    };
    let RemoveReport {
        units,
        removed,
        purged,
    } = propel_core::setup::remove(&ctx.system, ctx.runner.as_ref(), &RemoveOptions { purge })?;
    Ok(Uninstalled {
        schema: "propel.uninstall/v1",
        vm: None,
        units,
        removed,
        purged,
    })
}

/// [`crate::vm`]'s delete of the VM and its files, then the bridge's lock (once released) and,
/// with `--purge`, its state directories.
fn bridged(b: &dyn VmBridge, a: &UninstallArgs, say: &mut dyn FnMut(&str)) -> Result<Uninstalled> {
    // Taking the lock creates its file: it is reported removed only when an earlier run left it.
    let had_lock = b.lock_path().exists();
    let lock = b.lock()?;
    let running = b.machine()?.is_some_and(|m| m.running);
    if !a.force
        && running
        && let Some(what) = crate::vm::busy(b)
    {
        return Err(busy(
            b.name(),
            &what,
            &format!(
                "propel uninstall --force{}",
                if a.purge { " --purge" } else { "" }
            ),
        ));
    }
    let (deleted, mut removed) = crate::vm::delete(b, say)?;
    drop(lock);
    let lock = b.lock_path();
    if remove_file(&lock)? && had_lock {
        removed.push(lock);
    }
    let mut purged = Vec::new();
    if a.purge {
        for d in b.state_dirs() {
            if d.symlink_metadata().is_ok() {
                propel_core::fsx::remove_any(&d)?;
                purged.push(d);
            }
        }
    }
    Ok(Uninstalled {
        schema: "propel.uninstall/v1",
        vm: Some(VmRemoved {
            name: b.name(),
            deleted,
        }),
        units: Vec::new(),
        removed,
        purged,
    })
}

/// Removes file `p`: whether it was there.
pub(crate) fn remove_file(p: &std::path::Path) -> Result<bool> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(PropelError::io("remove", p, e)),
    }
}

fn show(r: &Uninstalled, a: &UninstallArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, r);
    }
    if o.quiet {
        return Ok(());
    }
    if let Some(vm) = &r.vm {
        line(
            out,
            if vm.deleted {
                format!("Deleted {} with everything in it.", vm.name)
            } else {
                format!("{} doesn't exist; nothing to delete.", vm.name)
            },
        )?;
    }
    if !r.units.is_empty() {
        line(out, format!("Stopped and disabled {}.", r.units.join(", ")))?;
    }
    for p in &r.removed {
        line(out, format!("  removed {}", p.display()))?;
    }
    for p in &r.purged {
        line(out, format!("  purged  {}", p.display()))?;
    }
    if r.vm.is_none() && r.units.is_empty() && r.removed.is_empty() && r.purged.is_empty() {
        line(out, "Nothing to remove: propel isn't set up here.")?;
    }
    if r.vm.is_none() && !a.purge {
        line(
            out,
            "Kept the daemon's data (snapshots, images, volumes): `propel uninstall --purge` removes it.",
        )?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
