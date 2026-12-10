//! `propel spawn | reset | ls | kill | exec | logs` and `ping <INSTANCE>` (spec §5.1, §6.4): thin
//! clients of the daemon's `/v1/instances` routes. The daemon resolves instance and snapshot
//! arguments, holds every instance and does the retries; these commands render what it answers.

use crate::cli::{ExecArgs, KillArgs, LogsArgs, LsArgs, ResetArgs, SpawnArgs, WaitArg};
use crate::client::{Client, Target, seg};
use crate::{Out, emit_json, line};
use propel_core::{PropelError, Result};
use propel_proto::api::{
    CreateInstanceRequest, DeleteInstanceResponse, ExecRequest, ExecResponse, Instance, InstanceState,
    LogEvent, ResetRequest, ShellExecResponse, Snapshot, WaitMode,
};
use serde_json::Value;
use std::io::Write;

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

/// One line per instance for humans. The memory backing (a VMM internal) only with `verbose`.
pub fn ls_lines(v: &[Instance], verbose: bool) -> Vec<String> {
    if v.is_empty() {
        return vec!["No instances. `propel spawn` restores one.".into()];
    }
    let backing = |s: &str| {
        if verbose {
            format!(" {s:<11}")
        } else {
            String::new()
        }
    };
    let mut out = vec![format!(
        "{:<30} {:<16} {:<8}{} {:<21} SNAPSHOT",
        "ID",
        "NAME",
        "STATE",
        backing("BACKING"),
        "ADDRESS"
    )];
    for i in v {
        out.push(format!(
            "{:<30} {:<16} {:<8}{} {:<21} {}",
            i.id,
            i.name.as_deref().unwrap_or("–"),
            i.state.as_str(),
            backing(i.memory_backing.as_str()),
            address(i),
            i.snapshot
        ));
    }
    out
}

/// A spawned (or reset) instance for humans: where to connect and how long it took; the restore
/// breakdown, backing and slot with `verbose`.
pub fn spawned_lines(i: &Instance, verbose: bool) -> Vec<String> {
    let t = &i.timings_ms;
    let name = i.name.as_deref().map(|n| format!(" ({n})")).unwrap_or_default();
    let took = t
        .api_to_ready
        .map(|ms| format!(" in {ms:.0} ms"))
        .unwrap_or_default();
    let mut v = vec![if i.state == InstanceState::Starting {
        format!(
            "✓ Restored {}{name}: Minecraft on {} (still starting; --wait ready waits for it)",
            i.id,
            address(i)
        )
    } else {
        format!("✓ Spawned {}{name}{took}: Minecraft on {}", i.id, address(i))
    }];
    for p in i.ports.iter().skip(1) {
        v.push(format!(
            "  port {} → {}",
            p.guest,
            p.host.as_deref().unwrap_or("–")
        ));
    }
    if let Some(c) = &i.clock
        && c.offset_ms != 0
    {
        v.push(format!(
            "  clock {:+} ms ({} step{}, {:+} ms from target)",
            c.offset_ms,
            c.steps,
            if c.steps == 1 { "" } else { "s" },
            c.guest_wall_delta_ms
        ));
    }
    if verbose {
        v.push(format!(
            "  {} · slot {} · load→SLP {} · load {} · step {} · api→ready {}{}",
            i.memory_backing,
            i.slot.map_or_else(|| "–".to_owned(), |s| s.to_string()),
            ms(t.load_to_slp),
            ms(t.load),
            ms(t.step),
            ms(t.api_to_ready),
            t.warm.map(|w| format!(" · warm {w:.0} ms")).unwrap_or_default()
        ));
    }
    v
}

/// What to do next with what was spawned.
pub fn hint(v: &[Instance]) -> Option<String> {
    match v {
        [] => None,
        [one] => {
            let r = one.name.as_deref().unwrap_or(&one.id);
            Some(format!("  logs: propel logs {r}  ·  stop: propel kill {r}"))
        }
        many => Some(format!(
            "  list: propel ls  ·  stop: propel kill --snapshot {}",
            many[0].snapshot
        )),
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

fn emit_spawned(v: &[Instance], many: bool, o: Out, out: &mut dyn Write) -> Result<()> {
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
    v.iter()
        .flat_map(|i| spawned_lines(i, o.verbose > 0))
        .chain(hint(v))
        .try_for_each(|l| line(out, l))
}

/// The snapshot `spawn` restores when none is named: the one `<dir>/propel.toml` builds (by
/// its `name`).
pub fn default_snapshot(dir: &std::path::Path) -> Result<String> {
    let path = dir.join(propel_core::recipe::RECIPE_FILE);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        PropelError::InvalidArgument(format!(
            "no SNAPSHOT given and no {} ({e}); name a snapshot or run from a recipe directory",
            path.display()
        ))
    })?;
    let r = propel_core::recipe::Recipe::from_toml(&text, Some(&path.display().to_string()))?;
    r.name.ok_or_else(|| {
        PropelError::InvalidArgument(format!(
            "{} has no `name`, so its snapshots are unnamed: pass the snapshot id",
            path.display()
        ))
    })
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

/// The spawn request, checked locally before the daemon is reached (on macOS, reaching it may
/// start a VM).
pub fn spawn_plan(a: &SpawnArgs) -> Result<CreateInstanceRequest> {
    if let Some(n) = &a.name {
        propel_core::build::check_name(n)?;
    }
    let snapshot = match &a.snapshot {
        Some(s) => s.clone(),
        None => default_snapshot(std::path::Path::new("."))?,
    };
    Ok(spawn_request(a, snapshot))
}

pub fn spawn(c: &Client, req: &CreateInstanceRequest, o: Out, out: &mut dyn Write) -> Result<()> {
    let v: Value = c
        .patient(spawn_budget(req))
        .call("POST", "/v1/instances", Some(req))?;
    let many = v.is_array();
    let v: Vec<Instance> = if many {
        serde_json::from_value(v)
    } else {
        serde_json::from_value(v).map(|i| vec![i])
    }
    .map_err(bad_answer)?;
    emit_spawned(&for_client(c, v), many, o, out)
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
    if o.json {
        return emit_json(out, &v);
    }
    ls_lines(&v, o.verbose > 0)
        .into_iter()
        .try_for_each(|l| line(out, l))
}

/// The only running instance (what `reset` without an argument means).
pub fn sole(v: &[Instance]) -> Result<&Instance> {
    let live: Vec<&Instance> = v.iter().filter(|i| is_live(i)).collect();
    match live.as_slice() {
        [one] => Ok(one),
        [] => Err(PropelError::NotFound {
            kind: "instance".into(),
            id: "any running instance (`propel spawn` restores one)".into(),
        }),
        many => Err(PropelError::InvalidArgument(format!(
            "{} instances are running ({}); name the one to reset",
            many.len(),
            many.iter().map(|i| i.id.as_str()).collect::<Vec<_>>().join(", ")
        ))),
    }
}

pub fn reset(c: &Client, a: &ResetArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let id = match &a.instance {
        Some(i) => i.clone(),
        None => sole(&list(c, false)?)?.id.clone(),
    };
    let req = ResetRequest {
        timeout_ms: a.timeout.as_millis().max(1),
    };
    let i: Instance = c.patient(std::time::Duration::from_millis(req.timeout_ms)).call(
        "POST",
        &format!("/v1/instances/{}/reset", seg(&id)),
        Some(&req),
    )?;
    emit_spawned(&for_client(c, vec![i]), false, o, out)
}

/// The exec request a command line asks for.
pub fn exec_request(a: &ExecArgs) -> ExecRequest {
    let r = &a.run;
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
        line: r.line.clone(),
        expect: r.expect.clone(),
        idle_ms: Some(r.idle.as_millis()),
        timeout_ms,
        ..ExecRequest::default()
    }
}

pub fn exec(c: &Client, a: &ExecArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let path = format!("/v1/instances/{}/exec", seg(&a.instance));
    let req = exec_request(a);
    let v: Value = c
        .patient(std::time::Duration::from_millis(req.timeout_ms.unwrap_or(0)))
        .call("POST", &path, Some(&req))?;
    if a.run.shell {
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
                a.run.argv.join(" "),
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

/// The logs route with the command line's query.
pub fn logs_path(a: &LogsArgs) -> String {
    let mut q = vec![];
    if let Some(f) = a.from {
        q.push(format!("from={f}"));
    }
    if a.follow {
        q.push("follow=true".to_owned());
    }
    let path = format!("/v1/instances/{}/logs", seg(&a.instance));
    if q.is_empty() {
        path
    } else {
        format!("{path}?{}", q.join("&"))
    }
}

/// The Paper log: the text of each line, or with `--json` each line's [`LogEvent`].
pub fn logs(c: &Client, a: &LogsArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    c.stream::<()>("GET", &logs_path(a), None, |l| {
        if o.json {
            return write_or_stop(out, l);
        }
        let e: LogEvent = serde_json::from_str(l)
            .map_err(|e| PropelError::Internal(format!("the daemon's log stream: {e}")))?;
        write_or_stop(out, &e.text)
    })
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
    let mut targets: Vec<String> = Vec::new();
    let mut add = |id: &str| {
        if !targets.iter().any(|t| t == id) {
            targets.push(id.to_owned());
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
            .for_each(|i| add(&i.id));
    }
    a.instances.iter().for_each(|i| add(i));
    // Every target is tried; the first failure is the result, after what did go is reported.
    let mut done: Vec<DeleteInstanceResponse> = Vec::new();
    let mut failed = None;
    for t in &targets {
        match c.call::<(), DeleteInstanceResponse>("DELETE", &format!("/v1/instances/{}", seg(t)), None) {
            Ok(r) => done.push(r),
            Err(e) if a.ignore_missing && e.code() == propel_proto::ErrorCode::NotFound => {}
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    let shown = if o.json {
        // One JSON document: the error, when there is one.
        match failed {
            Some(e) => return Err(e),
            None => emit_json(out, &done),
        }
    } else if o.quiet {
        Ok(())
    } else if done.is_empty() && failed.is_none() {
        line(out, "No instances to kill.")
    } else {
        done.iter()
            .try_for_each(|d| line(out, format!("Killed {}", d.id)))
    };
    match failed {
        Some(e) => Err(e),
        None => shown,
    }
}
