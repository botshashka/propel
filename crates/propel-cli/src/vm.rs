//! `propel vm start|stop|status|shell|destroy|config|upgrade` (spec §5.1, §5.5): managing
//! `propel-vm`, the Lima VM the daemon runs in on macOS; plus the bridge's rows of `propel doctor`
//! and the rendering of `propel setup` on macOS.

use crate::cli::VmCmd;
use crate::lima::{
    Bridge, IdleTimeout, LimaInstance, PAYLOAD_FILE, Policy, RENDERED, SetupReport, VM, VmStatus,
};
use crate::ui::Spinner;
use crate::{Out, emit_json, line};
use propel_core::daemon::listen::TOKEN_FILE;
use propel_core::doctor::{Check, Status};
use propel_core::{PropelError, Result};
use propel_proto::api::Instance;
use std::io::Write;
use std::time::Duration;

pub fn run(b: &Bridge, c: &VmCmd, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    // On a terminal, what takes a while (starting the VM, an upgrade's `propel --quiet setup`
    // and restart) is a live spinner phase with a timer; elsewhere, one line per message.
    // `vm shell` hands the terminal over: no spinner there.
    let shell = matches!(c, VmCmd::Shell { .. });
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json || shell, Duration::ZERO);
    run_on(&mut sp, b, c, o, out, err)
}

/// [`run`] on spinner `sp` (tests inject a live one drawing into a buffer).
pub(crate) fn run_on(
    sp: &mut Spinner<'_>,
    b: &Bridge,
    c: &VmCmd,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let r = run_with(b, c, &mut |m: &str| {
        if sp.is_live() {
            progress(sp, m);
        } else if !o.quiet {
            let _ = writeln!(err, "{m}");
        }
    });
    // A failed phase isn't shown as done: the error follows it.
    if r.is_ok() {
        sp.finish_phase(None);
    }
    sp.clear();
    match r? {
        Done::Status(s) => show(&s, o, out),
        Done::Destroyed(d) => show_destroyed(&d, o, out),
        Done::Rendered => Ok(()),
    }
}

/// What [`run_with`] leaves to render once the spinner is gone.
enum Done {
    /// The VM's status once the command is done.
    Status(VmStatus),
    Destroyed(Destroyed),
    /// `vm shell`: rendered by the shell itself.
    Rendered,
}

/// A `say` message on a live spinner: one ending in `…` is the next phase (the previous one
/// finished), a `✓ …` or `warning: …` line is printed as it is, anything else is printed above
/// the spinner (and ends the phase it reports on).
pub fn progress(sp: &mut Spinner<'_>, m: &str) {
    if m.ends_with('…') || m.starts_with("✓ ") || m.starts_with("warning: ") {
        sp.step(m);
    } else {
        sp.finish_phase(None);
        sp.println(m);
    }
}

/// [`run`] without the rendering ([`Done`]).
fn run_with(b: &Bridge, c: &VmCmd, say: &mut dyn FnMut(&str)) -> Result<Done> {
    let mut say = say;
    // What changes the VM waits for any start, upgrade or setup in flight (`vm start` locks
    // inside `ensure`; `status` changes nothing).
    let _lock = match c {
        VmCmd::Stop { .. } | VmCmd::Destroy { .. } | VmCmd::Config { .. } | VmCmd::Upgrade { .. } => {
            Some(b.lock()?)
        }
        VmCmd::Start | VmCmd::Status | VmCmd::Shell { .. } => None,
    };
    match c {
        VmCmd::Start => {
            b.ensure(Policy::Strict, &mut say)?;
        }
        VmCmd::Stop { force } => stop(b, *force, &mut say)?,
        VmCmd::Status => {}
        VmCmd::Shell { command } => return shell(b, command, &mut say).map(|()| Done::Rendered),
        VmCmd::Destroy { force } => return destroy(b, *force, &mut say).map(Done::Destroyed),
        VmCmd::Config {
            cpus,
            memory,
            disk,
            idle_timeout,
        } => config(b, *cpus, *memory, *disk, *idle_timeout, &mut say)?,
        VmCmd::Upgrade { force } => upgrade(b, *force, &mut say)?,
    }
    b.status().map(Done::Status)
}

fn not_set_up() -> PropelError {
    PropelError::NotFound {
        kind: "Lima VM".into(),
        id: format!("{VM} (run `propel setup` to create it)"),
    }
}

fn existing(b: &Bridge) -> Result<LimaInstance> {
    b.instance()?.ok_or_else(not_set_up)
}

/// What a running daemon is busy with: its instance ids, how many builds, and how many disk
/// tiers it is still writing (a stopped VM loses the hot tier in `/run` they are written from,
/// and with it the snapshot) and pushes it still has pending — what keeps it from idling out too.
fn busy(b: &Bridge) -> Option<String> {
    let h = b.health().ok()?;
    let disk = h.disk_tiers_pending.unwrap_or(0);
    let pushes = h.pushes_pending();
    if !propel_core::daemon::busy_with(
        h.instances as usize,
        h.prepares_in_flight as usize,
        h.background_jobs(),
    ) {
        return None;
    }
    let ids = b
        .client()
        .with_timeout(b.timing.probe)
        .get::<Vec<Instance>>("/v1/instances")
        .map(|v| v.into_iter().map(|i| i.id).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    Some(format!(
        "{} instance(s) and {} build(s){}{}{}",
        h.instances,
        h.prepares_in_flight,
        if disk > 0 {
            format!(", writing {disk} disk tier(s)")
        } else {
            String::new()
        },
        if pushes > 0 {
            format!(", pushing {pushes} snapshot(s)")
        } else {
            String::new()
        },
        if ids.is_empty() {
            String::new()
        } else {
            format!(" ({ids})")
        }
    ))
}

fn stop(b: &Bridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<()> {
    let i = existing(b)?;
    if !i.running() {
        return Ok(());
    }
    if !force && let Some(what) = busy(b) {
        return Err(PropelError::InvalidArgument(format!(
            "{VM} runs {what}; stopping it ends them: `propel vm stop --force`"
        )));
    }
    say(&format!("Stopping {VM}…"));
    b.limactl.run(&["stop", VM]).map(drop)
}

fn shell(b: &Bridge, command: &[String], say: &mut dyn FnMut(&str)) -> Result<()> {
    {
        // Held while starting only: the session itself may last for hours.
        let _lock = b.lock()?;
        if !existing(b)?.running() {
            say(&format!("Starting {VM}…"));
            b.limactl.run(&["start", "--tty=false", VM])?;
        }
    }
    let mut args = vec!["shell", "--workdir", "/", VM];
    args.extend(command.iter().map(String::as_str));
    match b.limactl.attach(&args)? {
        0 => Ok(()),
        n => Err(PropelError::Internal(format!(
            "`limactl {}` exited with status {n}",
            args.join(" ")
        ))),
    }
}

#[derive(Debug, serde::Serialize)]
struct Destroyed {
    name: &'static str,
    deleted: bool,
}

fn destroy(b: &Bridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<Destroyed> {
    if !force {
        return Err(PropelError::InvalidArgument(format!(
            "this deletes {VM} with every snapshot, image and instance in it, with no undo: `propel vm destroy --force`"
        )));
    }
    let deleted = b.instance()?.is_some();
    if deleted {
        say(&format!("Deleting {VM}…"));
        b.limactl.run(&["delete", "--force", VM])?;
    }
    for p in [
        b.home.join(TOKEN_FILE),
        b.home.join(PAYLOAD_FILE),
        b.lima_home.join(RENDERED),
    ] {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(PropelError::io("remove", &p, e)),
        }
    }
    Ok(Destroyed { name: VM, deleted })
}

fn show_destroyed(d: &Destroyed, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, d);
    }
    if o.quiet {
        return Ok(());
    }
    line(
        out,
        if d.deleted {
            format!("Deleted {VM}. `propel setup` creates it again.")
        } else {
            format!("{VM} doesn't exist; nothing to delete.")
        },
    )
}

/// `vm config`: a new shape (Lima changes a stopped VM, so an idle running one is stopped first
/// and starts again with the next command), then the idle timeout (applied inside the VM, which
/// is started for it).
fn config(
    b: &Bridge,
    cpus: Option<u32>,
    memory: Option<u32>,
    disk: Option<u32>,
    idle: Option<IdleTimeout>,
    say: &mut dyn FnMut(&str),
) -> Result<()> {
    let i = existing(b)?;
    if cpus.is_some() || memory.is_some() || disk.is_some() {
        reshape(b, &i, cpus, memory, disk, say)?;
    }
    match idle {
        Some(t) => set_idle(b, t, say),
        None => Ok(()),
    }
}

fn reshape(
    b: &Bridge,
    i: &LimaInstance,
    cpus: Option<u32>,
    memory: Option<u32>,
    disk: Option<u32>,
    say: &mut dyn FnMut(&str),
) -> Result<()> {
    let current = i.disk.map(|d| d >> 30);
    if let (Some(want), Some(have)) = (disk, current)
        && u64::from(want) < have
    {
        return Err(PropelError::InvalidArgument(format!(
            "{VM}'s disk is {have} GiB and Lima disks only grow: --disk {want} is too small"
        )));
    }
    let values: Vec<(&str, String)> = [("--cpus", cpus), ("--memory", memory), ("--disk", disk)]
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v.to_string())))
        .collect();
    let mut args = vec!["edit", "--tty=false", VM];
    for (k, v) in &values {
        args.push(k);
        args.push(v);
    }
    if i.running() {
        if let Some(what) = busy(b) {
            return Err(PropelError::InvalidArgument(format!(
                "{VM} runs {what}; Lima changes a stopped VM, and stopping it ends them: let them finish or `propel kill --all`, then this again"
            )));
        }
        say(&format!("Stopping {VM} to reconfigure it…"));
        b.limactl.run(&["stop", VM])?;
    }
    say(&format!(
        "Reconfiguring {VM} (it starts again with the next command)…"
    ));
    b.limactl.run(&args).map(drop)
}

/// Writes the idle timeout into the VM (started for it) and restarts its daemon on it: refused
/// while instances or builds run, as the restart would end them.
fn set_idle(b: &Bridge, t: IdleTimeout, say: &mut dyn FnMut(&str)) -> Result<()> {
    if !existing(b)?.running() {
        say(&format!("Starting {VM}…"));
        b.limactl.run(&["start", "--tty=false", VM])?;
    }
    if let Some(what) = busy(b) {
        return Err(PropelError::InvalidArgument(format!(
            "{VM} runs {what}; a new idle timeout restarts its daemon and ends them: let them finish or `propel kill --all`, then this again"
        )));
    }
    say(&match t {
        IdleTimeout::Off => format!("Turning {VM}'s idle timeout off (it runs until `propel vm stop`)…"),
        IdleTimeout::After(d) => format!("Setting {VM} to power off after {d} unused…"),
    });
    b.set_idle_timeout(t)
}

/// `vm upgrade`: this build's daemon, installed and restarted. Without `--force` the daemon must
/// answer first (a stopped VM is started, a crashed daemon is reported within seconds, see
/// [`Bridge::reach`]) and be idle. `--force` is also the repair: it never waits on a daemon
/// that doesn't answer — a stopped VM is started, then this build is reinstalled at once, which
/// resets systemd's failed units and restarts the daemon.
fn upgrade(b: &Bridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<()> {
    b.payload.require()?;
    let current =
        |h: &propel_proto::api::Health| h.build_id == b.build_id && h.api == propel_proto::API_VERSION;
    let from = if force {
        if !existing(b)?.running() {
            say(&format!("Starting {VM}…"));
            b.start_vm()?;
        }
        match b.health() {
            Ok(h) if current(&h) => None,
            Ok(h) => Some(Some(h.build_id)),
            Err(_) => Some(None),
        }
    } else {
        let h = b.reach(say)?;
        if current(&h) {
            None
        } else if let Some(what) = busy(b) {
            return Err(PropelError::VersionMismatch {
                client: b.build_id.clone(),
                daemon: h.build_id,
                remedy: Some(format!(
                    "{VM} runs {what}; upgrading restarts the daemon and ends them: `propel vm upgrade --force`"
                )),
            });
        } else {
            Some(Some(h.build_id))
        }
    };
    let Some(from) = from else {
        say(&format!("The daemon in {VM} already runs build {}.", b.build_id));
        return Ok(());
    };
    say(&crate::lima::upgrading(from.as_deref(), &b.build_id));
    b.upgrade(say).map(drop)
}

/// `vm status` (and what the other `vm` commands print when done).
pub fn status_lines(s: &VmStatus) -> Vec<String> {
    if s.status == "absent" {
        return vec![format!("{VM} is not set up: `propel setup` creates it.")];
    }
    let shape = match (s.cpus, s.memory_gib, s.disk_gib) {
        (Some(c), Some(m), Some(d)) => format!("  ·  {c} CPUs, {m} GiB memory, {d} GiB disk"),
        _ => String::new(),
    };
    let mut v = vec![format!("{VM}  {}{shape}", s.status)];
    match (&s.daemon, &s.daemon_error) {
        (Some(d), _) => v.push(format!(
            "  daemon  propel {} (build {}{}), {} instance(s), {} build(s) running",
            d.version,
            d.build_id,
            if d.current { "" } else { ", not this build's" },
            d.instances,
            d.prepares_in_flight
        )),
        (None, Some(e)) => v.push(format!("  daemon  not answering: {e}")),
        (None, None) => v.push("  daemon  starts with the VM (any propel command starts it)".into()),
    }
    v.push(format!("  socket  {}", s.socket.display()));
    v
}

fn show(s: &VmStatus, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, s);
    }
    if o.quiet {
        return Ok(());
    }
    status_lines(s).into_iter().try_for_each(|l| line(out, l))
}

/// The bridge's rows of `propel doctor` on macOS: the embedded daemon, the VM and its daemon.
/// No side effects: nothing is started.
pub fn doctor_checks(b: &Bridge, lima_ok: bool) -> Vec<Check> {
    let mut v = vec![match b.payload.sha256 {
        Some(sha) if b.payload.present() => Check::new(
            "linux_daemon",
            "Linux daemon",
            Status::Pass,
            format!("embedded (sha256 {})", &sha[..12.min(sha.len())]),
        ),
        _ if b.payload.present() => Check::new("linux_daemon", "Linux daemon", Status::Pass, "embedded"),
        _ => Check::new(
            "linux_daemon",
            "Linux daemon",
            Status::Warn,
            "dev build: no linux-aarch64 daemon embedded, so setup and upgrades can't install one",
        )
        .fix("cargo xtask dist --target aarch64-apple-darwin"),
    }];
    if !lima_ok {
        v.push(Check::new(VM, "Lima VM", Status::Skip, "needs Lima (above)"));
        v.push(Check::new("daemon", "Daemon", Status::Skip, "needs the Lima VM"));
        return v;
    }
    let s = match b.status() {
        Ok(s) => s,
        Err(e) => {
            v.push(Check::new(VM, "Lima VM", Status::Fail, e.to_string()));
            return v;
        }
    };
    v.push(match s.status.as_str() {
        "absent" => {
            Check::new(VM, "Lima VM", Status::Warn, format!("{VM} is not set up")).fix("propel setup")
        }
        "running" => Check::new(VM, "Lima VM", Status::Pass, status_lines(&s)[0].clone()),
        "stopped" => Check::new(
            VM,
            "Lima VM",
            Status::Pass,
            format!("{} (asleep: the next command starts it)", status_lines(&s)[0]),
        ),
        other => Check::new(VM, "Lima VM", Status::Fail, format!("{VM} is {other}"))
            .fix("propel vm stop --force && propel vm start"),
    });
    v.push(match (&s.daemon, &s.daemon_error) {
        (Some(d), _) if d.current => Check::new(
            "daemon",
            "Daemon",
            Status::Pass,
            format!("build {}, {} instance(s)", d.build_id, d.instances),
        ),
        (Some(d), _) => Check::new(
            "daemon",
            "Daemon",
            Status::Warn,
            format!(
                "build {}, not this propel's {} (upgraded automatically once idle)",
                d.build_id, b.build_id
            ),
        )
        .fix("propel vm upgrade"),
        (None, Some(e)) => Check::new("daemon", "Daemon", Status::Fail, format!("not answering: {e}"))
            .fix("propel vm stop --force && propel vm start"),
        (None, None) => Check::new("daemon", "Daemon", Status::Skip, "starts with the VM"),
    });
    v
}

/// `propel setup` on macOS, for humans.
pub fn setup_lines(r: &SetupReport, st: crate::ui::Style) -> Vec<String> {
    let vm = match (r.created, r.started) {
        (true, _) => "created and started",
        (false, true) => "started",
        (false, false) => "already running",
    };
    let shape = match (r.vm.cpus, r.vm.memory_gib, r.vm.disk_gib) {
        (Some(c), Some(m), Some(d)) => format!(" ({c} CPUs, {m} GiB memory, {d} GiB disk)"),
        _ => String::new(),
    };
    let rows = [
        (VM, format!("{vm}{shape}")),
        (
            "Daemon",
            if r.installed {
                format!("build {} installed and running", r.build_id)
            } else {
                format!("already build {}", r.build_id)
            },
        ),
        (
            "API token",
            format!("{} (for http://127.0.0.1:7171)", r.token.display()),
        ),
    ];
    let width = rows.iter().map(|(t, _)| t.len()).max().unwrap_or(0);
    let mut v: Vec<String> = rows
        .iter()
        .map(|(t, s)| format!("{} {t:<width$}  {s}", st.ok("✓")))
        .collect();
    v.push(String::new());
    v.push(format!(
        "{} in {}  {} {}",
        st.ok("Setup complete"),
        st.ok(format!("{:.1}s", r.elapsed_ms as f64 / 1e3)),
        st.dim("next:"),
        st.accent("propel init --accept-eula && propel build && propel spawn")
    ));
    v
}

#[cfg(test)]
mod tests;
