//! `propel-engine vm start|stop|status|shell|destroy|config|upgrade` (spec §5.1, §5.5, §5.6):
//! managing the VM the daemon runs in — `propel-vm` (Lima) on macOS, the `propel` WSL2 distro on
//! Windows — through its [`VmBridge`]; plus the bridge's rows of `propel-engine doctor` and the
//! rendering of `propel-engine setup` there.

use crate::bridge::{IdleTimeout, Machine, Policy, SetupReport, VmBridge, VmStatus};
use crate::cli::VmCmd;
use crate::ui::Spinner;
use crate::{Out, emit_json, line};
use propel_core::doctor::{Check, Status};
use propel_core::{PropelError, Result};
use propel_proto::api::Instance;
use std::io::Write;
use std::time::Duration;

pub fn run(b: &dyn VmBridge, c: &VmCmd, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    // On a terminal, what takes a while (starting the VM, an upgrade's `propel-engine --quiet
    // setup` and restart) is a live spinner phase with a timer; elsewhere, one line per message.
    // `vm shell` hands the terminal over: no spinner there.
    let shell = matches!(c, VmCmd::Shell { .. });
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json || shell, Duration::ZERO);
    run_on(&mut sp, b, c, o, out, err)
}

/// [`run`] on spinner `sp` (tests inject a live one drawing into a buffer).
pub(crate) fn run_on(
    sp: &mut Spinner<'_>,
    b: &dyn VmBridge,
    c: &VmCmd,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    match with_progress(sp, o, err, |say| run_with(b, c, say))? {
        Done::Status(s) => show(&s, o, out),
        Done::Destroyed(d) => show_destroyed(&d, o, out),
        Done::Rendered => Ok(()),
    }
}

/// What [`run_with`] leaves to render once the spinner is gone.
enum Done {
    /// The VM's status once the command is done.
    Status(Box<VmStatus>),
    Destroyed(Destroyed),
    /// `vm shell`: rendered by the shell itself.
    Rendered,
}

/// A `say` message on a live spinner: one ending in `…` is the next phase (the previous one
/// finished), a `✓ …` or `warning: …` line is printed as it is, anything else is printed above
/// the spinner (and ends the phase it reports on).
/// `f` with its progress lines on `sp` when it is live (a terminal), else as lines on `err`
/// (none when quiet); the spinner cleared after, its phase shown done only when `f` succeeded
/// (a failed one's error follows it). `vm`, `uninstall`.
pub(crate) fn with_progress<T>(
    sp: &mut Spinner<'_>,
    o: Out,
    err: &mut dyn Write,
    f: impl FnOnce(&mut dyn FnMut(&str)) -> Result<T>,
) -> Result<T> {
    let r = f(&mut |m: &str| {
        if sp.is_live() {
            progress(sp, m);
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

pub fn progress(sp: &mut Spinner<'_>, m: &str) {
    if m.ends_with('…') || m.starts_with("✓ ") || m.starts_with("warning: ") {
        sp.step(m);
    } else {
        sp.finish_phase(None);
        sp.println(m);
    }
}

/// [`run`] without the rendering ([`Done`]).
fn run_with(b: &dyn VmBridge, c: &VmCmd, say: &mut dyn FnMut(&str)) -> Result<Done> {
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
    b.status().map(|s| Done::Status(Box::new(s)))
}

fn not_set_up(b: &dyn VmBridge) -> PropelError {
    PropelError::NotFound {
        kind: b.kind().into(),
        id: format!("{} (run `propel-engine setup` to create it)", b.name()),
    }
}

fn existing(b: &dyn VmBridge) -> Result<Machine> {
    b.machine()?.ok_or_else(|| not_set_up(b))
}

/// What a running daemon is busy with: its instance ids, how many builds, and how many disk
/// tiers it is still writing (a stopped VM loses the hot tier in `/run` they are written from,
/// and with it the snapshot) and pushes it still has pending — what keeps it from idling out too.
pub fn busy(b: &dyn VmBridge) -> Option<String> {
    let h = b.health().ok()?;
    busy_of(&h, &b.client().with_timeout(b.timing().probe))
}

/// What the daemon whose health is `h` is busy with ([`busy`]; `None` when it isn't, by its own
/// answer: [`propel_proto::api::Health::is_busy`]), its instance ids asked of `c`.
pub fn busy_of(h: &propel_proto::api::Health, c: &crate::client::Client) -> Option<String> {
    let disk = h.disk_tiers_pending.unwrap_or(0);
    let pushes = h.pushes_pending();
    if !h.is_busy() {
        return None;
    }
    // Busy with nothing counted: what holds it up has no count in health.
    let uncounted = h.instances == 0 && h.prepares_in_flight == 0 && h.background_jobs() == 0;
    let ids = c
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
        } else if uncounted {
            ", and holds a network group, a wake or a push or pull in flight".to_owned()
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

fn stop(b: &dyn VmBridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<()> {
    let vm = b.name();
    let i = existing(b)?;
    if !i.running {
        return b.reap_vm();
    }
    if !force && let Some(what) = busy(b) {
        return Err(PropelError::InvalidArgument(format!(
            "{vm} runs {what}; stopping it ends them: `propel-engine vm stop --force`"
        )));
    }
    say(&format!("Stopping {vm}…"));
    b.stop_vm()
}

fn shell(b: &dyn VmBridge, command: &[String], say: &mut dyn FnMut(&str)) -> Result<()> {
    {
        // Held while starting only: the session itself may last for hours.
        let _lock = b.lock()?;
        if !existing(b)?.running {
            say(&format!("Starting {}…", b.name()));
            b.start_vm()?;
        }
    }
    b.shell(command)
}

#[derive(Debug, serde::Serialize)]
struct Destroyed {
    name: &'static str,
    deleted: bool,
}

fn destroy(b: &dyn VmBridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<Destroyed> {
    let vm = b.name();
    if !force {
        return Err(PropelError::InvalidArgument(format!(
            "this deletes {vm} with every snapshot, image and instance in it, with no undo: `propel-engine vm destroy --force`"
        )));
    }
    let deleted = b.machine()?.is_some();
    delete(b, deleted, say)?;
    Ok(Destroyed { name: vm, deleted })
}

/// Deletes the VM if it `exists` (as [`VmBridge::machine`] just listed it), then the files this
/// client keeps for it ([`VmBridge::local_files`]): the files removed. `vm destroy`, `uninstall`.
pub(crate) fn delete(
    b: &dyn VmBridge,
    exists: bool,
    say: &mut dyn FnMut(&str),
) -> Result<Vec<std::path::PathBuf>> {
    if exists {
        say(&format!("Deleting {}…", b.name()));
        b.delete_vm()?;
    }
    let mut removed = Vec::new();
    for p in b.local_files() {
        if propel_core::fsx::remove_existing(&p)? {
            removed.push(p);
        }
    }
    Ok(removed)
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
            format!("Deleted {}. `propel-engine setup` creates it again.", d.name)
        } else {
            format!("{} doesn't exist; nothing to delete.", d.name)
        },
    )
}

/// `vm config`: a new shape (Lima changes a stopped VM, so an idle running one is stopped first
/// and starts again with the next command), then the idle timeout (applied inside the VM, which
/// is started for it).
fn config(
    b: &dyn VmBridge,
    cpus: Option<u32>,
    memory: Option<u32>,
    disk: Option<u32>,
    idle: Option<IdleTimeout>,
    say: &mut dyn FnMut(&str),
) -> Result<()> {
    let i = existing(b)?;
    if cpus.is_some() || memory.is_some() || disk.is_some() {
        b.reshape(&i, cpus, memory, disk, say)?;
    }
    match idle {
        Some(t) => set_idle(b, t, say),
        None => Ok(()),
    }
}

/// Writes the idle timeout into the VM (started for it) and restarts its daemon on it: refused
/// while instances or builds run, as the restart would end them. A daemon of another build is
/// upgraded first ([`Policy::Strict`]).
fn set_idle(b: &dyn VmBridge, t: IdleTimeout, say: &mut dyn FnMut(&str)) -> Result<()> {
    let vm = b.name();
    if !existing(b)?.running {
        say(&format!("Starting {vm}…"));
        b.start_vm()?;
    }
    // The drop-in names this build's daemon binary, which a daemon of another build may predate
    // (`propel-engine` replaced `propel`): it is upgraded first when idle and refused when busy,
    // as under any daemon command (the handshake alone: `run_with` holds the bridge's lock), so
    // the restart never runs a binary the VM doesn't have.
    if let Ok(h) = b.health()
        && !b.current(&h)
    {
        b.handshake(h, Policy::Strict, say)?;
    }
    if let Some(what) = busy(b) {
        return Err(PropelError::InvalidArgument(format!(
            "{vm} runs {what}; a new idle timeout restarts its daemon and ends them: let them finish or `propel-engine kill --all`, then this again"
        )));
    }
    say(&match t {
        IdleTimeout::Off => {
            format!("Turning {vm}'s idle timeout off (it runs until `propel-engine vm stop`)…")
        }
        IdleTimeout::After(d) => format!("Setting {vm} to {} after {d} unused…", b.idle_end()),
    });
    b.set_idle_timeout(t)
}

/// `vm upgrade`: this build's daemon, installed and restarted. Without `--force` the daemon must
/// answer first (a stopped VM is started, a crashed daemon is reported within seconds, see
/// [`VmBridge::reach`]) and be idle. `--force` is also the repair: it never waits on a daemon
/// that doesn't answer — a stopped VM is started, then this build is reinstalled at once, which
/// resets systemd's failed units and restarts the daemon.
fn upgrade(b: &dyn VmBridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<()> {
    b.require_payload()?;
    let vm = b.name();
    let current = |h: &propel_proto::api::Health| b.current(h);
    let from = if force {
        if !existing(b)?.running {
            say(&format!("Starting {vm}…"));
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
                client: b.build_id().to_owned(),
                daemon: h.build_id,
                remedy: Some(format!(
                    "{vm} runs {what}; upgrading restarts the daemon and ends them: `propel-engine vm upgrade --force`"
                )),
            });
        } else {
            Some(Some(h.build_id))
        }
    };
    let Some(from) = from else {
        say(&format!(
            "The daemon in {vm} already runs build {}.",
            b.build_id()
        ));
        return Ok(());
    };
    say(&b.upgrading(from.as_deref(), b.build_id()));
    b.upgrade(say).map(drop)
}

/// `vm status` (and what the other `vm` commands print when done).
pub fn status_lines(s: &VmStatus) -> Vec<String> {
    if s.status == "absent" {
        return vec![format!(
            "{} is not set up: `propel-engine setup` creates it.",
            s.name
        )];
    }
    let shape = match (s.cpus, s.memory_gib, s.disk_gib) {
        (Some(c), Some(m), Some(d)) => format!("  ·  {c} CPUs, {m} GiB memory, {d} GiB disk"),
        _ => String::new(),
    };
    let mut v = vec![format!("{}  {}{shape}", s.name, s.status)];
    match (&s.daemon, &s.daemon_error) {
        (Some(d), _) => v.push(format!(
            "  daemon  propel-engine {} (build {}{}), {} instance(s), {} build(s) running",
            d.version,
            d.build_id,
            if d.current { "" } else { ", not this build's" },
            d.instances,
            d.prepares_in_flight
        )),
        (None, Some(e)) => v.push(format!("  daemon  not answering: {e}")),
        (None, None) => v.push("  daemon  starts with the VM (any propel command starts it)".into()),
    }
    if let Some(b) = s.daemon.as_ref().and_then(|d| d.backend.as_deref()) {
        v.push(format!("  backend {}", backend_line(b)));
    }
    if let Some(p) = &s.socket {
        v.push(format!("  socket  {}", p.display()));
    }
    if let Some(a) = &s.api {
        v.push(format!("  api     {a}"));
    }
    v
}

/// What runs instances in a WSL2 distro, for humans: KVM there means Windows gave WSL2 nested
/// virtualization.
pub fn backend_line(b: &str) -> String {
    match b {
        "firecracker" => "firecracker (KVM in WSL2: nested virtualization is on)".into(),
        "gvisor" => format!("gvisor (no /dev/kvm in WSL2; {NESTED_HINT} for Firecracker)"),
        other => other.to_owned(),
    }
}

/// How Windows gives WSL2 `/dev/kvm`.
pub const NESTED_HINT: &str =
    "set `nestedVirtualization=true` under [wsl2] in %UserProfile%\\.wslconfig, then `wsl --shutdown`";

fn show(s: &VmStatus, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, s);
    }
    if o.quiet {
        return Ok(());
    }
    status_lines(s).into_iter().try_for_each(|l| line(out, l))
}

/// The bridge's rows of `propel-engine doctor` on macOS and Windows: the embedded daemon, the VM
/// and its daemon (and, on WSL2, the backend it chose). No side effects: nothing is started.
pub fn doctor_checks(b: &dyn VmBridge, tool_ok: bool) -> Vec<Check> {
    let (vm, kind, payload) = (b.name(), b.kind(), b.payload());
    let mut v = vec![match payload.sha256 {
        Some(sha) if payload.present() => Check::new(
            "linux_daemon",
            "Linux daemon",
            Status::Pass,
            format!("embedded (sha256 {})", &sha[..12.min(sha.len())]),
        ),
        _ if payload.present() => Check::new("linux_daemon", "Linux daemon", Status::Pass, "embedded"),
        _ => Check::new(
            "linux_daemon",
            "Linux daemon",
            Status::Warn,
            format!(
                "dev build: no {} daemon embedded, so setup and upgrades can't install one",
                b.arch()
            ),
        )
        .fix(format!("cargo xtask dist --target {}", b.dist_target())),
    }];
    if !tool_ok {
        v.push(Check::new(
            vm,
            kind,
            Status::Skip,
            format!("needs {} (above)", b.tool()),
        ));
        v.push(Check::new(
            "daemon",
            "Daemon",
            Status::Skip,
            format!("needs the {kind}"),
        ));
        return v;
    }
    let s = match b.status() {
        Ok(s) => s,
        Err(e) => {
            v.push(Check::new(vm, kind, Status::Fail, e.to_string()));
            return v;
        }
    };
    v.push(match s.status.as_str() {
        "absent" => {
            Check::new(vm, kind, Status::Warn, format!("{vm} is not set up")).fix("propel-engine setup")
        }
        "running" => Check::new(vm, kind, Status::Pass, status_lines(&s)[0].clone()),
        "stopped" => Check::new(
            vm,
            kind,
            Status::Pass,
            format!("{} (asleep: the next command starts it)", status_lines(&s)[0]),
        ),
        other => Check::new(vm, kind, Status::Fail, format!("{vm} is {other}"))
            .fix("propel-engine vm stop --force && propel-engine vm start"),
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
                "build {}, not this propel-engine's {} (upgraded automatically once idle)",
                d.build_id,
                b.build_id()
            ),
        )
        .fix("propel-engine vm upgrade"),
        (None, Some(e)) => Check::new("daemon", "Daemon", Status::Fail, format!("not answering: {e}"))
            .fix("propel-engine vm stop --force && propel-engine vm start"),
        (None, None) => Check::new("daemon", "Daemon", Status::Skip, "starts with the VM"),
    });
    match s.daemon.as_ref().and_then(|d| d.backend.as_deref()) {
        Some("gvisor") => v.push(
            Check::new("backend", "Backend", Status::Warn, backend_line("gvisor"))
                .detail("gVisor has no page sharing (~1.5 GiB per Paper instance, each admitted at its whole memory) and restores in ~230–400 ms; Firecracker needs /dev/kvm in the distro.")
                .fix(NESTED_HINT),
        ),
        Some(other) => v.push(Check::new("backend", "Backend", Status::Pass, backend_line(other))),
        None => {}
    }
    v
}

/// `propel-engine setup` on macOS and Windows, for humans.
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
        (r.vm.name, format!("{vm}{shape}")),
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
    let mut rows = rows.to_vec();
    if let Some(b) = r.vm.daemon.as_ref().and_then(|d| d.backend.as_deref()) {
        rows.insert(2, ("Backend", backend_line(b)));
    }
    let width = rows.iter().map(|(t, _)| t.chars().count()).max().unwrap_or(0);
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
        st.accent("propel-engine init --accept-eula && propel-engine build && propel-engine spawn")
    ));
    v
}

#[cfg(all(test, unix))]
mod tests;
