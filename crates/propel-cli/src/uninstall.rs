//! `propel uninstall [--force] [--purge]` (docs/api-v1.md, "Machine CLI"): the reverse of
//! `propel setup` on this host. It removes this host's daemon, never the one `--host` /
//! `PROPEL_HOST` names: one naming another is refused (`invalid_argument`), not ignored.
//!
//! `--purge` means the same everywhere: the daemon's data (snapshots, images, volumes) goes too.
//! Without it, what holds that data stays — on macOS and Windows, the VM.
//!
//! - **Linux** (root): refused while the daemon is busy (its own answer, `Health.busy`) unless
//!   `--force`, asked without waking it ([`crate::connect::awake_local`]; one that can't be asked
//!   is `daemon_unreachable`, hinting `--force`). Then [`propel_core::setup::remove`]: the units stopped, disabled and removed,
//!   `/usr/local/lib/propel`, the udev rule and the modprobe option. The daemon's own
//!   directories (`/var/lib/propel`, `/run/propel`: [`propel_core::setup::STATE_DIR`] and
//!   [`propel_core::setup::RUNTIME_DIR`], never a `PROPEL_HOME` or `PROPEL_RUN_DIR` of the
//!   caller's environment) stay unless `--purge`, which refuses storage that isn't Propel's.
//! - **macOS, Windows** (a [`VmBridge`]): the VM holds every snapshot, image and volume, so an
//!   existing one is deleted only with `--purge` (`invalid_argument` without it), and while its
//!   daemon is busy, or can't be asked whether it is (`daemon_unreachable`: a daemon timing out
//!   mid-build is no idle one), only with `--force` too. Its daemon is asked even when the VM
//!   isn't listed as running (a listing that failed says so), and only a VM listed as running
//!   must answer: a sleeping VM runs nothing. It is deleted as `vm destroy --force` deletes
//!   it, with the mirrored token and the bridge's files, and the bridge's own state goes
//!   ([`VmBridge::purge_state`]: Lima's own state in its home; the rootfs download, and the
//!   distro's and cache directories when that empties them). With no VM
//!   (never set up, or its tool no longer installed: [`VmBridge::machine_if_tool`]) the
//!   leftovers go without `--purge`. The bridge's lock is held throughout and never unlinked
//!   after (a waiter would lock a removed file); a host never set up gets no directory for it,
//!   and is asked for a VM only where one outlives the bridge's home
//!   ([`VmBridge::vm_outlives_home`]: a WSL distro is registered machine-wide).
//!
//! Each run removes what is there, so a second one finds nothing and succeeds.

use crate::bridge::VmBridge;
use crate::cli::{Host, UninstallArgs};
use crate::ctx::Ctx;
use crate::{Out, emit_json, line};
use propel_core::setup::{DAEMON_SOCKET, RemoveOptions, RemoveReport, STATE_DIR};
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

/// [`Uninstalled::schema`].
const SCHEMA: &str = "propel.uninstall/v1";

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
    /// What `--purge` removed: the daemon's directories (Linux), the bridge's state.
    pub purged: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmRemoved {
    pub name: &'static str,
    /// It existed and was deleted.
    pub deleted: bool,
}

pub fn run(
    ctx: &Ctx,
    a: &UninstallArgs,
    host: Option<&Host>,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    // Only Linux's own daemon socket names this host's daemon; anything else is another's.
    let own = |h: &Host| ctx.bridge.is_none() && *h == Host::Unix(DAEMON_SOCKET.into());
    if let Some(h) = host.filter(|h| !own(h)) {
        return Err(PropelError::InvalidArgument(format!(
            "propel uninstall removes this host's own daemon, not the one --host / PROPEL_HOST names ({h}): unset PROPEL_HOST, or run it on that host"
        )));
    }
    let r = match &ctx.bridge {
        Some(b) => {
            let sp = crate::ui::Spinner::transient(o.ui, o.quiet || o.json, std::time::Duration::ZERO);
            shown(b.as_ref(), a, o, sp, err)?
        }
        None => linux(ctx, a)?,
    };
    // Linux's data stays without --purge: said only when there is some.
    let kept = ctx.bridge.is_none() && !a.purge && ctx.system.path(STATE_DIR).exists();
    show(&r, kept, o, out)
}

/// [`bridged`] with its progress on `sp` when it is live (a terminal), else as lines on `err`.
fn shown(
    b: &dyn VmBridge,
    a: &UninstallArgs,
    o: Out,
    mut sp: crate::ui::Spinner<'_>,
    err: &mut dyn Write,
) -> Result<Uninstalled> {
    let r = bridged(b, a, &mut |m: &str| {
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
    r
}

/// `propel uninstall` with `a`'s flags, and `--force` / `--purge` when `force` / `purge`
/// (`sudo` first on Linux): what a refusal suggests.
fn again(sudo: bool, a: &UninstallArgs, force: bool, purge: bool) -> String {
    format!(
        "{}propel uninstall{}{}",
        if sudo { "sudo " } else { "" },
        if force || a.force { " --force" } else { "" },
        if purge || a.purge { " --purge" } else { "" }
    )
}

/// The `daemon_unreachable` refusal of an uninstall that can't ask `name` whether it is busy
/// (`e`): no idle one, as far as anyone knows; `hint` forces it.
fn unasked(name: &str, e: &PropelError, hint: &str) -> PropelError {
    crate::hinted(
        ErrorCode::DaemonUnreachable,
        format!("can't tell whether {name} is busy ({e}); uninstalling ends whatever it runs"),
        hint,
        serde_json::json!({ "kind": "daemon", "id": name }),
    )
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
            remedy: Some(again(true, a, false, false)),
        });
    }
    let name = "the propel daemon";
    let force = again(true, a, true, false);
    if !a.force
        && let Some((h, c)) = crate::connect::awake_local(ctx, None).map_err(|e| unasked(name, &e, &force))?
        && let Some(what) = crate::vm::busy_of(&h, &c.with_timeout(crate::connect::PROBE_TIMEOUT))
    {
        return Err(busy(name, &what, &force));
    }
    let RemoveReport {
        units,
        removed,
        purged,
    } = propel_core::setup::remove(
        &ctx.system,
        ctx.runner.as_ref(),
        &RemoveOptions { purge: a.purge },
    )?;
    Ok(Uninstalled {
        schema: SCHEMA,
        vm: None,
        units,
        removed,
        purged,
    })
}

/// [`crate::vm`]'s delete of the VM and its files under the bridge's lock, then with `--purge`
/// the bridge's own state.
fn bridged(b: &dyn VmBridge, a: &UninstallArgs, say: &mut dyn FnMut(&str)) -> Result<Uninstalled> {
    // Never set up here: no directory to lock in, none made for it, and no VM to ask about but
    // one registered machine-wide.
    let set_up = b.lock_path().parent().is_some_and(Path::is_dir);
    let _lock = if set_up { Some(b.lock()?) } else { None };
    let vm = if set_up || b.vm_outlives_home() {
        b.machine_if_tool()?
    } else {
        None
    };
    if let Some(m) = &vm {
        if !a.purge {
            return Err(crate::hinted(
                ErrorCode::InvalidArgument,
                format!(
                    "{} holds every snapshot, image and volume (the worlds) of this host: uninstalling deletes it with them, with no undo",
                    b.name()
                ),
                &again(false, a, false, true),
                serde_json::json!({ "kind": "vm", "id": b.name() }),
            ));
        }
        if !a.force
            && let Some(what) = bridged_busy(b, m.running, a)?
        {
            return Err(busy(b.name(), &what, &again(false, a, true, false)));
        }
    }
    let removed = crate::vm::delete(b, vm.is_some(), say)?;
    let purged = if a.purge { b.purge_state()? } else { Vec::new() };
    Ok(Uninstalled {
        schema: SCHEMA,
        vm: Some(VmRemoved {
            name: b.name(),
            deleted: vm.is_some(),
        }),
        units: Vec::new(),
        removed,
        purged,
    })
}

/// What the VM's daemon is busy with. It is asked whether or not the VM is listed as `running`
/// (a listing that failed reads as stopped); one that can't be asked in a VM listed as running
/// is no idle one (`daemon_unreachable`, which `--force` overrides), in any other nothing runs.
fn bridged_busy(b: &dyn VmBridge, running: bool, a: &UninstallArgs) -> Result<Option<String>> {
    match b.health() {
        Ok(h) => Ok(crate::vm::busy_of(&h, &b.client().with_timeout(b.timing().probe))),
        Err(e) if running => Err(unasked(
            &format!("the daemon in {}", b.name()),
            &e,
            &again(false, a, true, false),
        )),
        Err(_) => Ok(None),
    }
}

/// `kept`: the daemon's data stayed (Linux, without `--purge`), and there is some.
fn show(r: &Uninstalled, kept: bool, o: Out, out: &mut dyn Write) -> Result<()> {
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
    if kept {
        line(
            out,
            format!(
                "Kept the daemon's data (snapshots, images, volumes) in /{STATE_DIR}: `sudo propel uninstall --purge` removes it."
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
