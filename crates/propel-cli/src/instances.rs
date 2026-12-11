//! `propel spawn | reset | ls | kill | exec | logs` and `ping <INSTANCE>` (spec §5.1, §6.4): thin
//! clients of the daemon's `/v1/instances` routes. The daemon resolves instance and snapshot
//! arguments, holds every instance and does the retries; these commands render what it answers.
//!
//! An instance argument left out means the only running instance ([`pick`]); with none or
//! several running, the error says which names there are.

use crate::cli::{ExecArgs, KillArgs, LogsArgs, LsArgs, ResetArgs, SpawnArgs, WaitArg};
use crate::client::{Client, Target, seg};
use crate::logfilter::NoiseFilter;
use crate::ui::{self, Cell, Paint, Spinner, Style};
use crate::{Out, emit_json, hinted, line};
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::{
    CreateInstanceRequest, DeleteInstanceResponse, ExecRequest, ExecResponse, Instance, InstanceState,
    LogEvent, ResetRequest, ShellExecResponse, Snapshot, WaitMode,
};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// How long a spawn or reset may take before a spinner appears (a restore is ~70 ms; a Lima
/// wake, a disk-tier rehydration or a `--rebuild-stale` takes seconds).
pub const SLOW: Duration = Duration::from_millis(400);

fn ms(v: Option<f64>) -> String {
    v.map_or_else(|| "–".to_owned(), |v| format!("{v:.1} ms"))
}

/// The instance's Minecraft address (its first port's host side).
fn address(i: &Instance) -> &str {
    i.ports.first().and_then(|p| p.host.as_deref()).unwrap_or("–")
}

fn is_live(i: &Instance) -> bool {
    matches!(i.state, InstanceState::Ready | InstanceState::Starting)
}

/// What a human calls an instance: its name, else its id.
pub fn handle(i: &Instance) -> &str {
    i.name.as_deref().unwrap_or(&i.id)
}

/// A snapshot id cut to what reads as one (`snp_01JF7Q3XKZ8T`).
pub fn short_id(id: &str) -> &str {
    id.get(..16).unwrap_or(id)
}

/// The snapshot an instance restores from, as a human names it.
fn snapshot_label(i: &Instance) -> &str {
    i.snapshot_name
        .as_deref()
        .unwrap_or_else(|| short_id(&i.snapshot))
}

fn state_paint(s: InstanceState) -> Paint {
    match s {
        InstanceState::Ready => Paint::Ok,
        InstanceState::Starting => Paint::Warn,
        _ => Paint::Error,
    }
}

/// The instance table. The id and memory backing (a VMM internal) only with `verbose`.
pub fn ls_lines(v: &[Instance], s: Style, verbose: bool, now: jiff::Timestamp) -> Vec<String> {
    if v.is_empty() {
        return vec![format!(
            "No instances. {} restores one.",
            s.accent("propel spawn")
        )];
    }
    let rows: Vec<Vec<Cell>> = v
        .iter()
        .map(|i| {
            let uptime = if is_live(i) {
                ui::since(&i.created_at, now)
            } else {
                "–".to_owned()
            };
            let mut r = Vec::new();
            if verbose {
                r.push(Cell::new(&i.id, Paint::Dim));
                r.push(Cell::new(i.name.as_deref().unwrap_or("–"), Paint::Strong));
            } else {
                r.push(Cell::new(handle(i), Paint::Strong));
            }
            r.push(Cell::new(i.state.as_str(), state_paint(i.state)));
            if verbose {
                r.push(Cell::plain(i.memory_backing.as_str()));
            }
            r.push(Cell::new(address(i), Paint::Accent));
            r.push(Cell::plain(if verbose {
                i.snapshot.as_str()
            } else {
                snapshot_label(i)
            }));
            r.push(Cell::new(uptime, Paint::Dim));
            r
        })
        .collect();
    let header: &[&str] = if verbose {
        &["ID", "NAME", "STATE", "BACKING", "ADDRESS", "SNAPSHOT", "UPTIME"]
    } else {
        &["NAME", "STATE", "ADDRESS", "SNAPSHOT", "UPTIME"]
    };
    ui::table(s, header, &rows)
}

/// Spawned (or, with `reset`, reset) instances for humans: one aligned row each — name,
/// address, time to ready — then extra ports and clock offsets; the restore breakdown, backing,
/// slot and full id with `verbose`.
pub fn spawned_lines(v: &[Instance], s: Style, verbose: bool, reset: bool) -> Vec<String> {
    let wn = v.iter().map(|i| ui::cols(handle(i))).max().unwrap_or(0);
    let wa = v.iter().map(|i| ui::cols(address(i))).max().unwrap_or(0);
    let mut out = Vec::new();
    for i in v {
        let t = &i.timings_ms;
        let mark = if reset { s.accent("⟳") } else { s.ok("✓") };
        let mut row = format!(
            "{mark} {}   {}",
            s.pad(Paint::Strong, handle(i), wn),
            s.pad(Paint::Accent, address(i), wa)
        );
        if i.state == InstanceState::Starting {
            row.push_str(&format!("   {}", s.warn("starting")));
        } else if let Some(ms) = t.api_to_ready {
            row.push_str(&format!("   {}", s.ok(ui::ms(ms))));
        }
        if reset {
            row.push_str(&format!("   {}", s.dim("rolled back")));
            if let Some(n @ 1..) = i.transferred {
                let players = if n == 1 { "player" } else { "players" };
                row.push_str(&s.dim(format!(" · {n} {players} kept (/transfer)")));
            }
        }
        out.push(row.trim_end().to_owned());
        for p in i.ports.iter().skip(1) {
            out.push(format!(
                "  {} {} → {}",
                s.dim("port"),
                p.guest,
                s.accent(p.host.as_deref().unwrap_or("–"))
            ));
        }
        if let Some(c) = &i.clock
            && c.offset_ms != 0
        {
            out.push(s.dim(format!(
                "  clock {:+} ms ({} step{}, {:+} ms from target)",
                c.offset_ms,
                c.steps,
                if c.steps == 1 { "" } else { "s" },
                c.guest_wall_delta_ms
            )));
        }
        if verbose {
            out.push(s.dim(format!(
                "  {} · {} · slot {} · load→SLP {} · load {} · step {} · api→ready {}{}",
                i.id,
                i.memory_backing,
                i.slot.map_or_else(|| "–".to_owned(), |s| s.to_string()),
                ms(t.load_to_slp),
                ms(t.load),
                ms(t.step),
                ms(t.api_to_ready),
                t.warm.map(|w| format!(" · warm {w:.0} ms")).unwrap_or_default()
                    + &t.drain.map(|d| format!(" · drain {d:.0} ms")).unwrap_or_default()
            )));
        }
    }
    out
}

/// What to do next with what was spawned. One instance that is the only one running needs no
/// name in the commands (`sole`); otherwise they name it.
pub fn hint(v: &[Instance], sole: bool, s: Style) -> Option<String> {
    match v {
        [] => None,
        [_] if sole => Some(s.hints(&[
            ("logs", "propel logs -f"),
            ("reset", "propel reset"),
            ("stop", "propel kill"),
        ])),
        [one] => {
            let h = handle(one);
            Some(s.hints(&[
                ("logs", &format!("propel logs -f {h}")),
                ("reset", &format!("propel reset {h}")),
                ("stop", &format!("propel kill {h}")),
            ]))
        }
        many => Some(s.hints(&[
            ("list", "propel ls"),
            (
                "stop",
                &format!("propel kill --snapshot {}", snapshot_label(&many[0])),
            ),
        ])),
    }
}

/// Instances as this client may use them: through the macOS bridge, `direct` addresses are
/// inside the Lima VM, so they are dropped (spec §5.5); `host` works unchanged.
pub fn for_client(c: &Client, mut v: Vec<Instance>) -> Vec<Instance> {
    if c.bridged {
        for p in v.iter_mut().flat_map(|i| i.ports.iter_mut()) {
            p.direct = None;
        }
    }
    v
}

/// The snapshot `spawn` restores when none is named, from `<dir>/propel.toml`: its `name`, else
/// the name its directory gives (what `propel build` names it). `None` without a recipe there
/// (the daemon's only snapshot is used then).
pub fn default_snapshot(dir: &Path) -> Result<Option<String>> {
    let path = dir.join(propel_core::recipe::RECIPE_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PropelError::io("read", &path, e)),
    };
    let r = propel_core::recipe::Recipe::from_toml(&text, Some(&path.display().to_string()))?;
    match r.name {
        Some(n) => Ok(Some(n)),
        None => crate::build::dir_name(dir).map(Some).ok_or_else(|| {
            PropelError::InvalidArgument(format!(
                "{} has no `name` and its directory gives none: pass the snapshot",
                path.display()
            ))
        }),
    }
}

/// The only snapshot the daemon can spawn (ready and eligible), for `spawn` without a snapshot
/// or recipe.
pub fn only_snapshot(c: &Client) -> Result<String> {
    let all: Vec<Snapshot> = c.get("/v1/snapshots")?;
    let field = |x: &Snapshot, k: &str| x.manifest.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut labels: Vec<String> = Vec::new();
    for s in all
        .iter()
        .filter(|s| s.eligible && field(s, "state").as_deref() == Some("ready"))
    {
        // Every snapshot of a name is one choice: spawning by name takes the newest.
        if let Some(l) = field(s, "name").or_else(|| field(s, "id"))
            && !labels.contains(&l)
        {
            labels.push(l);
        }
    }
    match labels.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(hinted(
            ErrorCode::NotFound,
            "no snapshot to spawn here (and no propel.toml in this directory)",
            "propel init && propel build",
            json!({"kind": "snapshot"}),
        )),
        many => Err(hinted(
            ErrorCode::InvalidArgument,
            format!("{} snapshots could be spawned: {}", many.len(), many.join(", ")),
            "propel spawn <name>",
            json!({"snapshots": many}),
        )),
    }
}

/// The spawn request a command line asks for.
pub fn spawn_request(a: &SpawnArgs, snapshot: String) -> CreateInstanceRequest {
    CreateInstanceRequest {
        name: a.name.clone(),
        count: a.count,
        clock_offset_ms: a.clock_offset.map_or(0, |d| d.as_millis()),
        wait: match a.wait {
            WaitArg::Ready => WaitMode::Ready,
            WaitArg::None => WaitMode::None,
        },
        timeout_ms: a.timeout.as_millis().max(1),
        wait_capacity_ms: a.wait_capacity.map_or(0, |d| d.as_millis()),
        rebuild_stale: a.rebuild_stale,
        replace: a.replace,
        inject_entropy: !a.no_inject_entropy,
        auto_name: a.name.is_none(),
        ..CreateInstanceRequest::new(snapshot)
    }
}

/// How long a stale snapshot's rebuild (`--rebuild-stale`) may add to a spawn: a bake and a
/// snapshot, downloads included.
pub const REBUILD_BUDGET: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long the daemon may take to answer spawn request `r`: every restore's ready timeout (in
/// turn, the worst case), the capacity wait, and a rebuild when one is allowed.
pub fn spawn_budget(r: &CreateInstanceRequest) -> std::time::Duration {
    let ms = r
        .timeout_ms
        .saturating_mul(u64::from(r.count))
        .saturating_add(r.wait_capacity_ms);
    let d = std::time::Duration::from_millis(ms);
    if r.rebuild_stale {
        d.saturating_add(REBUILD_BUDGET)
    } else {
        d
    }
}

fn bad_answer(e: serde_json::Error) -> PropelError {
    PropelError::Internal(format!("the daemon's answer: {e}"))
}

/// What `spawn` checks before the daemon is reached (on macOS, reaching it may start a VM): the
/// name, and the snapshot — the argument, else `<dir>/propel.toml`'s; `None` asks the daemon.
pub fn spawn_plan(a: &SpawnArgs, dir: &Path) -> Result<Option<String>> {
    if let Some(n) = &a.name {
        propel_core::build::check_name(n)?;
    }
    match &a.snapshot {
        Some(s) => Ok(Some(s.clone())),
        None => default_snapshot(dir),
    }
}

/// The count of running instances, when the daemon says (for the next-step hint).
fn live_count(c: &Client) -> Option<usize> {
    list(c, false)
        .ok()
        .map(|v| v.iter().filter(|i| is_live(i)).count())
}

fn emit_spawned(
    c: &Client,
    v: &[Instance],
    many: bool,
    reset: bool,
    o: Out,
    out: &mut dyn Write,
) -> Result<()> {
    if o.json {
        return if many {
            emit_json(out, &v)
        } else {
            emit_json(out, &v[0])
        };
    }
    if o.quiet {
        return v.iter().try_for_each(|i| line(out, &i.id));
    }
    let s = o.style();
    let next = if reset {
        None
    } else {
        hint(v, v.len() == 1 && live_count(c) == Some(1), s)
    };
    spawned_lines(v, s, o.verbose > 0, reset)
        .into_iter()
        .chain(next)
        .try_for_each(|l| line(out, l))
}

pub fn spawn(c: &Client, a: &SpawnArgs, snapshot: Option<String>, o: Out, out: &mut dyn Write) -> Result<()> {
    let snapshot = match snapshot {
        Some(s) => s,
        None => only_snapshot(c)?,
    };
    let req = spawn_request(a, snapshot);
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json, SLOW);
    let what = if req.count > 1 {
        format!("{} × {}", req.snapshot, req.count)
    } else {
        req.snapshot.clone()
    };
    sp.set_phase(
        &format!("Spawning {what}"),
        if req.rebuild_stale {
            "rebuilds it first if it is stale"
        } else {
            ""
        },
    );
    let v: Value = c
        .patient(spawn_budget(&req))
        .call("POST", "/v1/instances", Some(&req))?;
    sp.clear();
    let many = v.is_array();
    let v: Vec<Instance> = if many {
        serde_json::from_value(v)
    } else {
        serde_json::from_value(v).map(|i| vec![i])
    }
    .map_err(bad_answer)?;
    emit_spawned(c, &for_client(c, v), many, false, o, out)
}

/// Live instances (and the exited ones with `all`).
fn list(c: &Client, all: bool) -> Result<Vec<Instance>> {
    c.get(if all {
        "/v1/instances?all=true"
    } else {
        "/v1/instances"
    })
}

/// The snapshot ids argument `s` (an id, a unique id prefix or a name) stands for: every
/// snapshot of a name, not only the newest.
fn snapshot_ids(c: &Client, s: &str) -> Result<Vec<String>> {
    let all: Vec<Snapshot> = c.get("/v1/snapshots")?;
    let field = |x: &Snapshot, k: &str| x.manifest.get(k).and_then(Value::as_str).map(str::to_owned);
    let ids: Vec<String> = all
        .iter()
        .filter(|x| field(x, "id").as_deref() == Some(s) || field(x, "name").as_deref() == Some(s))
        .filter_map(|x| field(x, "id"))
        .collect();
    if !ids.is_empty() {
        return Ok(ids);
    }
    // An id prefix: the daemon resolves it (ambiguity and all).
    let one: Snapshot = c.get(&format!("/v1/snapshots/{}", seg(s)))?;
    Ok(field(&one, "id").into_iter().collect())
}

pub fn ls(c: &Client, a: &LsArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let mut v = for_client(c, list(c, a.all)?);
    if let Some(s) = &a.snapshot {
        let ids = snapshot_ids(c, s)?;
        v.retain(|i| ids.contains(&i.snapshot));
    }
    emit_ls(&v, o, out)
}

/// What `ls` prints for `v` (also with the macOS VM asleep, where `v` is empty).
pub fn emit_ls(v: &[Instance], o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, &v);
    }
    ls_lines(v, o.style(), o.verbose > 0, jiff::Timestamp::now())
        .into_iter()
        .try_for_each(|l| line(out, l))
}

/// `name` can't be found because the macOS VM sleeps: no instance runs in a stopped VM.
pub fn asleep_not_found(kind: &str, name: &str) -> PropelError {
    PropelError::NotFound {
        kind: kind.into(),
        id: format!("{name} ({} is asleep, so no instance runs)", crate::lima::VM),
    }
}

/// `kill` with the macOS VM asleep, answered without waking it: nothing runs, so nothing to
/// kill; a named instance is `not_found` unless `--ignore-missing`.
pub fn kill_asleep(a: &KillArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    if !a.ignore_missing
        && let Some(name) = a.instances.first()
    {
        return Err(asleep_not_found("instance", name));
    }
    if o.json {
        emit_json(out, &Vec::<DeleteInstanceResponse>::new())
    } else if o.quiet {
        Ok(())
    } else {
        line(out, "No running instances.")
    }
}

/// The only running instance, for a command run without an instance argument. `usage` is the
/// command with a `<name>` placeholder, for the hint when several run.
pub fn sole<'a>(v: &'a [Instance], usage: &str) -> Result<&'a Instance> {
    let live: Vec<&Instance> = v.iter().filter(|i| is_live(i)).collect();
    match live.as_slice() {
        [one] => Ok(one),
        [] => Err(hinted(
            ErrorCode::NotFound,
            "no running instance",
            "propel spawn",
            json!({"kind": "instance"}),
        )),
        many => {
            let names: Vec<&str> = many.iter().map(|i| handle(i)).collect();
            Err(hinted(
                ErrorCode::InvalidArgument,
                format!(
                    "{} instances are running: {}; name one",
                    many.len(),
                    names.join(", ")
                ),
                usage,
                json!({"instances": names}),
            ))
        }
    }
}

/// The instance argument to send: `arg`, else the only running instance's name (or id).
pub fn pick(c: &Client, arg: Option<&str>, usage: &str) -> Result<String> {
    match arg {
        Some(a) => Ok(a.to_owned()),
        None => Ok(handle(sole(&list(c, false)?, usage)?).to_owned()),
    }
}

pub fn reset(c: &Client, a: &ResetArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let target = pick(c, a.instance.as_deref(), "propel reset <name>")?;
    let req = ResetRequest {
        timeout_ms: a.timeout.as_millis().max(1),
    };
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json, SLOW);
    sp.set_phase(&format!("Resetting {target}"), "");
    let i: Instance = c.patient(std::time::Duration::from_millis(req.timeout_ms)).call(
        "POST",
        &format!("/v1/instances/{}/reset", seg(&target)),
        Some(&req),
    )?;
    sp.clear();
    emit_spawned(c, &for_client(c, vec![i]), false, true, o, out)
}

/// The exec request a command line asks for (`line`: the console line, `None` with --shell).
pub fn exec_request(a: &ExecArgs, line: Option<&str>) -> ExecRequest {
    let r = &a.flags;
    let timeout_ms = Some(r.timeout.as_millis().max(1));
    if r.shell {
        return ExecRequest {
            shell: true,
            argv: Some(r.argv.clone()),
            timeout_ms,
            ..ExecRequest::default()
        };
    }
    ExecRequest {
        line: line.map(str::to_owned),
        expect: r.expect.clone(),
        idle_ms: Some(r.idle.as_millis()),
        timeout_ms,
        ..ExecRequest::default()
    }
}

pub fn exec(c: &Client, a: &ExecArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let (instance, console) = a.target().map_err(PropelError::InvalidArgument)?;
    let usage = if a.flags.shell {
        "propel exec <name> --shell -- ARGV…"
    } else {
        "propel exec <name> LINE"
    };
    let target = pick(c, instance, usage)?;
    let path = format!("/v1/instances/{}/exec", seg(&target));
    let req = exec_request(a, console);
    let v: Value = c
        .patient(std::time::Duration::from_millis(req.timeout_ms.unwrap_or(0)))
        .call("POST", &path, Some(&req))?;
    if a.flags.shell {
        let r: ShellExecResponse = serde_json::from_value(v).map_err(bad_answer)?;
        if o.json {
            emit_json(out, &r)?;
        } else {
            write!(out, "{}", r.stdout).map_err(PropelError::internal)?;
            write!(err, "{}", r.stderr).map_err(PropelError::internal)?;
        }
        if r.status != 0 {
            return Err(PropelError::Internal(format!(
                "`{}` exited with status {}",
                a.flags.argv.join(" "),
                r.status
            )));
        }
        return Ok(());
    }
    let r: ExecResponse = serde_json::from_value(v).map_err(bad_answer)?;
    if o.json {
        return emit_json(out, &r);
    }
    r.lines.iter().try_for_each(|l| line(out, l))
}

/// A line to stdout; `false` once its reader is gone (`propel logs -f x | head`), which ends
/// the stream quietly.
pub fn write_or_stop(out: &mut dyn Write, s: &str) -> Result<bool> {
    match writeln!(out, "{s}").and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(PropelError::internal(e)),
    }
}

/// The logs route of `instance` with the command line's query.
pub fn logs_path(instance: &str, a: &LogsArgs) -> String {
    let mut q = vec![];
    if let Some(f) = a.from {
        q.push(format!("from={f}"));
    }
    if a.follow {
        q.push("follow=true".to_owned());
    }
    let path = format!("/v1/instances/{}/logs", seg(instance));
    if q.is_empty() {
        path
    } else {
        format!("{path}?{}", q.join("&"))
    }
}

/// The Paper log: the text of each line, or with `--json` each line's [`LogEvent`]. Humans don't
/// see an offline server's Mojang-discovery retries ([`NoiseFilter`]) unless `--raw` or `-v`.
pub fn logs(c: &Client, a: &LogsArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let target = pick(c, a.instance.as_deref(), "propel logs <name>")?;
    let mut filter = (!o.json && !a.raw && o.verbose == 0).then(NoiseFilter::new);
    let mut open = true;
    c.stream::<()>("GET", &logs_path(&target, a), None, |l| {
        if o.json {
            open = write_or_stop(out, l)?;
            return Ok(open);
        }
        let e: LogEvent = serde_json::from_str(l)
            .map_err(|e| PropelError::Internal(format!("the daemon's log stream: {e}")))?;
        let lines = match &mut filter {
            Some(f) => f.push(&e.text),
            None => vec![e.text],
        };
        for x in &lines {
            open = write_or_stop(out, x)?;
            if !open {
                break;
            }
        }
        Ok(open)
    })?;
    if open && let Some(held) = filter.as_mut().and_then(NoiseFilter::finish) {
        write_or_stop(out, &held)?;
    }
    Ok(())
}

/// `ping <INSTANCE>`: a running instance's forwarded game port. Through a daemon on another host
/// (`--host http://HOST:PORT`), its loopback address is on that host.
pub fn ping_target(c: &Client, arg: &str) -> Result<Vec<std::net::SocketAddr>> {
    let i: Instance = c.get(&format!("/v1/instances/{}", seg(arg)))?;
    let gone = || PropelError::NotFound {
        kind: "running instance".into(),
        id: format!("{} ({})", i.id, i.state),
    };
    if !is_live(&i) {
        return Err(gone());
    }
    let addr = i.ports.first().and_then(|p| p.host.as_deref()).ok_or_else(gone)?;
    let a: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| PropelError::Internal(format!("{addr}: {e}")))?;
    if let Target::Tcp { addr: daemon, .. } = &c.target
        && a.ip().is_loopback()
    {
        let host = daemon.rsplit_once(':').map_or(daemon.as_str(), |(h, _)| h);
        return propel_core::mc::slp::resolve(&format!("{host}:{}", a.port()))
            .map_err(PropelError::InvalidArgument);
    }
    Ok(vec![a])
}

pub fn kill(c: &Client, a: &KillArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    // (what to send, what to call it)
    let mut targets: Vec<(String, String)> = Vec::new();
    let mut add = |id: &str, shown: &str| {
        if !targets.iter().any(|(t, _)| t == id) {
            targets.push((id.to_owned(), shown.to_owned()));
        }
    };
    if a.all || a.snapshot.is_some() {
        // Exited ones too: killing one forgets its record.
        let v = list(c, true)?;
        let ids = match &a.snapshot {
            Some(s) => Some(snapshot_ids(c, s)?),
            None => None,
        };
        v.iter()
            .filter(|i| a.all || ids.as_ref().is_some_and(|ids| ids.contains(&i.snapshot)))
            .for_each(|i| add(&i.id, handle(i)));
    } else if a.instances.is_empty() {
        // `propel kill`: the only running instance; none running is nothing to do.
        let v = list(c, false)?;
        if v.iter().any(is_live) {
            let one = sole(&v, "propel kill <name>  or  propel kill --all")?;
            add(&one.id, handle(one));
        } else if o.json {
            return emit_json(out, &Vec::<DeleteInstanceResponse>::new());
        } else {
            return if o.quiet {
                Ok(())
            } else {
                line(out, "No running instances.")
            };
        }
    }
    a.instances.iter().for_each(|i| add(i, i));
    // Every target is tried; the first failure is the result, after what did go is reported.
    let mut done: Vec<(DeleteInstanceResponse, String)> = Vec::new();
    let mut failed = None;
    for (t, shown) in &targets {
        match c.call::<(), DeleteInstanceResponse>("DELETE", &format!("/v1/instances/{}", seg(t)), None) {
            Ok(r) => done.push((r, shown.clone())),
            Err(e) if a.ignore_missing && e.code() == ErrorCode::NotFound => {}
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    let s = o.style();
    let shown = if o.json {
        // One JSON document: the error, when there is one.
        match failed {
            Some(e) => return Err(e),
            None => emit_json(out, &done.iter().map(|(r, _)| r).collect::<Vec<_>>()),
        }
    } else if o.quiet {
        Ok(())
    } else if done.is_empty() && failed.is_none() {
        line(out, "No instances to kill.")
    } else {
        done.iter()
            .try_for_each(|(_, shown)| line(out, format!("{} Stopped {}", s.ok("✓"), s.strong(shown))))
    };
    match failed {
        Some(e) => Err(e),
        None => shown,
    }
}
