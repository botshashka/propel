//! `propel spawn | reset | ls | kill | exec | logs` and `ping <INSTANCE>` (spec §5.1, §6.4).
//!
//! Until the daemon (M4), each instance is held by its own detached holder process
//! (`propel debug hold`, [`propel_core::instance`]); these commands find instances through their
//! directories under `/run/propel/instances`.

#[cfg(target_os = "linux")]
use crate::cli::WaitArg;
use crate::cli::{ExecArgs, KillArgs, LogsArgs, LsArgs, MemoryBackingArg, ResetArgs, SpawnArgs};
use crate::ctx::Ctx;
use crate::{Out, emit_json, line};
use propel_core::backing::BackingRequest;
use propel_core::instance::{self, Listed};
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::{Instance, InstanceState};
use std::io::Write;
use std::path::PathBuf;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn backing_request(a: MemoryBackingArg) -> BackingRequest {
    match a {
        MemoryBackingArg::Auto => BackingRequest::Auto,
        MemoryBackingArg::Hugetlb => BackingRequest::Hugetlb,
        MemoryBackingArg::Uffd => BackingRequest::Uffd,
        MemoryBackingArg::File4k => BackingRequest::File4k,
    }
}

/// Where spawned instances live: the store's run dir, which the hugepage accounting reads.
pub fn root(ctx: &Ctx) -> PathBuf {
    ctx.instances_dir()
}

/// The instances this command shows: live ones, plus the kept `crashed`/`failed` ones with
/// `all`, optionally only those of `snapshot` (an id or a name).
pub fn select(all: &[Listed], show_all: bool, snapshot: Option<&str>) -> Vec<Instance> {
    all.iter()
        .filter(|l| show_all || l.live)
        .filter(|l| snapshot.is_none_or(|s| l.restores_from(s)))
        .filter_map(Listed::view)
        .collect()
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn ms(v: Option<f64>) -> String {
    v.map_or_else(|| "–".to_owned(), |v| format!("{v:.1} ms"))
}

/// One line per instance for humans.
pub fn ls_lines(v: &[Instance]) -> Vec<String> {
    if v.is_empty() {
        return vec!["No instances. `propel spawn` restores one.".into()];
    }
    let mut out = vec![format!(
        "{:<30} {:<16} {:<8} {:<11} {:<21} SNAPSHOT",
        "ID", "NAME", "STATE", "BACKING", "ADDRESS"
    )];
    for i in v {
        let addr = i
            .ports
            .first()
            .and_then(|p| p.host.clone())
            .unwrap_or_else(|| "–".to_owned());
        out.push(format!(
            "{:<30} {:<16} {:<8} {:<11} {:<21} {}",
            i.id,
            i.name.as_deref().unwrap_or("–"),
            i.state.as_str(),
            i.memory_backing,
            addr,
            i.snapshot
        ));
    }
    out
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// A spawned instance for humans: where to connect and what the restore cost.
pub fn spawned_lines(i: &Instance) -> Vec<String> {
    let t = &i.timings_ms;
    let mut v = vec![format!(
        "{}{} ready on {} ({}, slot {})",
        i.id,
        i.name.as_deref().map(|n| format!(" ({n})")).unwrap_or_default(),
        i.ports.first().and_then(|p| p.host.as_deref()).unwrap_or("–"),
        i.memory_backing,
        i.slot.map_or_else(|| "–".to_owned(), |s| s.to_string()),
    )];
    if i.state == InstanceState::Starting {
        v[0] = v[0].replace(" ready on ", " restored (not yet answering) on ");
    }
    v.push(format!(
        "  load→SLP {}  ·  load {}  ·  step {}  ·  api→ready {}{}",
        ms(t.load_to_slp),
        ms(t.load),
        ms(t.step),
        ms(t.api_to_ready),
        t.warm.map(|w| format!("  ·  warm {w:.0} ms")).unwrap_or_default()
    ));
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
    for p in i.ports.iter().skip(1) {
        v.push(format!(
            "  port {} → {}",
            p.guest,
            p.host.as_deref().unwrap_or("–")
        ));
    }
    v
}

pub fn ls(ctx: &Ctx, a: &LsArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let v = select(&instance::list_here(&root(ctx)), a.all, a.snapshot.as_deref());
    if o.json {
        return emit_json(out, &v);
    }
    ls_lines(&v).into_iter().try_for_each(|l| line(out, l))
}

/// The instance an argument names (id, unique id prefix, or name); `None`: the only live one.
pub fn find(ctx: &Ctx, arg: Option<&str>) -> Result<Listed> {
    let all = instance::list_here(&root(ctx));
    match arg {
        Some(a) => instance::find(&all, a).cloned(),
        None => {
            let live: Vec<&Listed> = all.iter().filter(|l| l.live).collect();
            match live.as_slice() {
                [one] => Ok((*one).clone()),
                [] => Err(PropelError::NotFound {
                    kind: "instance".into(),
                    id: "any running instance".into(),
                }),
                many => Err(PropelError::InvalidArgument(format!(
                    "{} instances are running ({}); name one",
                    many.len(),
                    many.iter().map(|l| l.id.as_str()).collect::<Vec<_>>().join(", ")
                ))),
            }
        }
    }
}

/// A live instance's control socket.
fn uds(ctx: &Ctx, arg: &str) -> Result<PathBuf> {
    let l = find(ctx, Some(arg))?;
    if !l.live {
        return Err(PropelError::NotFound {
            kind: "running instance".into(),
            id: format!("{} ({})", l.id, l.state()),
        });
    }
    Ok(l.dir.join(propel_core::fc::config::VSOCK_UDS))
}

pub fn exec(ctx: &Ctx, a: &ExecArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let uds = uds(ctx, &a.instance)?;
    crate::debug::exec_at(&uds, &a.run, o, out, err)
}

pub fn logs(ctx: &Ctx, a: &LogsArgs, out: &mut dyn Write) -> Result<()> {
    let l = find(ctx, Some(&a.instance))?;
    // By default, only what was logged after the restore.
    let from = a
        .from
        .unwrap_or_else(|| l.record.as_ref().and_then(|r| r.instance.log_offset).unwrap_or(0));
    crate::debug::logs_at(&uds(ctx, &a.instance)?, from, a.follow, out)
}

/// `ping <INSTANCE>`: a running instance's forwarded game port (a crashed one's slot may be
/// another instance's now).
pub fn ping_target(ctx: &Ctx, arg: &str) -> Result<Vec<std::net::SocketAddr>> {
    let l = find(ctx, Some(arg))?;
    let v = l.view().filter(|_| l.live).ok_or_else(|| PropelError::NotFound {
        kind: "running instance".into(),
        id: format!("{} ({})", l.id, l.state()),
    })?;
    let addr = v
        .ports
        .first()
        .and_then(|p| p.host.as_deref())
        .ok_or_else(|| PropelError::NotFound {
            kind: "instance address".into(),
            id: format!("{} ({})", l.id, l.state()),
        })?;
    addr.parse()
        .map(|a| vec![a])
        .map_err(|e| PropelError::Internal(format!("{addr}: {e}")))
}

#[derive(Debug, serde::Serialize)]
struct KillResult {
    id: String,
    state: InstanceState,
}

pub fn kill(ctx: &Ctx, a: &KillArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let all = instance::list_here(&root(ctx));
    let mut targets: Vec<Listed> = Vec::new();
    let mut add = |l: &Listed| {
        if !targets.iter().any(|t| t.id == l.id) {
            targets.push(l.clone());
        }
    };
    if a.all {
        all.iter().for_each(&mut add);
    }
    if let Some(s) = &a.snapshot {
        all.iter().filter(|l| l.restores_from(s)).for_each(&mut add);
    }
    for arg in &a.instances {
        match instance::find(&all, arg) {
            Ok(l) => add(l),
            Err(PropelError::NotFound { .. }) if a.ignore_missing => {}
            Err(e) => return Err(e),
        }
    }
    // Every target is tried; the first failure is the result, after what did go is reported.
    let mut done = Vec::new();
    let mut failed = None;
    for t in &targets {
        match kill_one(ctx, t) {
            Ok(()) => done.push(KillResult {
                id: t.id.clone(),
                state: InstanceState::Gone,
            }),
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

#[cfg(target_os = "linux")]
pub(crate) fn kill_one(ctx: &Ctx, l: &Listed) -> Result<()> {
    require_root(ctx, "kill")?;
    instance::linux::kill(l, &ctx.run_dir, instance::linux::KILL_GRACE).map(|_| ())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn kill_one(_: &Ctx, l: &Listed) -> Result<()> {
    Err(linux_only(&format!("kill {}", l.id)))
}

/// After a failed restore: how long to wait before the next attempt, or `None` to give up.
/// `capacity_exhausted` waits for capacity until `deadline` (`--wait-capacity`);
/// `infra_kvm_entry_failed` (runner-images #15441) is retried at once, on a rebuilt slot, once.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn next_attempt(
    e: &PropelError,
    now: std::time::Instant,
    deadline: Option<std::time::Instant>,
    kvm_retried: &mut bool,
) -> Option<std::time::Duration> {
    match e.code() {
        ErrorCode::CapacityExhausted => {
            let left = deadline?.checked_duration_since(now).filter(|d| !d.is_zero())?;
            let wait = std::time::Duration::from_secs(e.retry_after_s().unwrap_or(1).into());
            Some(wait.min(left))
        }
        ErrorCode::InfraKvmEntryFailed if !*kvm_retried => {
            *kvm_retried = true;
            Some(std::time::Duration::ZERO)
        }
        _ => None,
    }
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn linux_only(what: &str) -> PropelError {
    PropelError::EnvUnsupported {
        message: format!("`propel {what}` runs Firecracker microVMs, which needs Linux with KVM"),
        remedy: Some(
            "run it on a Linux host with KVM (`propel doctor` checks one); the macOS bridge is M5".into(),
        ),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn require_root(ctx: &Ctx, what: &str) -> Result<()> {
    if ctx.is_root {
        return Ok(());
    }
    Err(PropelError::EnvUnsupported {
        message: format!("`propel {what}` needs root (it runs microVMs in network slots)"),
        remedy: Some(format!("sudo propel {what} …")),
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// The snapshot `spawn` restores when none is named: the one `./propel.toml` builds (by its
/// `name`).
pub fn default_snapshot() -> Result<String> {
    let path = std::path::Path::new(propel_core::recipe::RECIPE_FILE);
    let text = std::fs::read_to_string(path).map_err(|e| {
        PropelError::InvalidArgument(format!(
            "no SNAPSHOT given and no ./{} ({e}); name a snapshot or run from a recipe directory",
            path.display()
        ))
    })?;
    let r = propel_core::recipe::Recipe::from_toml(&text, Some(&path.display().to_string()))?;
    r.name.ok_or_else(|| {
        PropelError::InvalidArgument(format!(
            "./{} has no `name`, so its snapshots are unnamed: pass the snapshot id",
            path.display()
        ))
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// The `--name` of instance `i` of `count`: the name itself for one, `<name>-<i+1>` for several.
pub fn instance_name(name: Option<&str>, i: u32, count: u32) -> Option<String> {
    name.map(|n| {
        if count == 1 {
            n.to_owned()
        } else {
            format!("{n}-{}", i + 1)
        }
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn emit_spawned(v: &[Instance], o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return match v {
            [one] => emit_json(out, one),
            many => emit_json(out, &many),
        };
    }
    if o.quiet {
        return v.iter().try_for_each(|i| line(out, &i.id));
    }
    v.iter().flat_map(spawned_lines).try_for_each(|l| line(out, l))
}

#[cfg(not(target_os = "linux"))]
pub fn spawn(_: &Ctx, _: &SpawnArgs, _: Out, _: &mut dyn Write, _: &mut dyn Write) -> Result<()> {
    Err(linux_only("spawn"))
}

#[cfg(not(target_os = "linux"))]
pub fn reset(_: &Ctx, _: &ResetArgs, _: Out, _: &mut dyn Write, _: &mut dyn Write) -> Result<()> {
    Err(linux_only("reset"))
}

#[cfg(target_os = "linux")]
pub use self::linux::{reset, spawn};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::ctx::{HostSnapshot, ProbeDepth};
    use propel_core::backing::{BackingInput, MemoryBacking};
    use propel_core::instance::SpawnSpec;
    use propel_core::instance::linux::{Launched, launch};
    use propel_core::manifest::Manifest;
    use propel_core::snapshots::{self, HotReady, hot::SystemHot};
    use propel_core::store::StoreLock;
    use propel_proto::guest::LaunchEgress;
    use std::time::{Duration, Instant};

    /// This host's facts for the backing guards (§6.2), from the quick probe: no pool trial,
    /// which would cost every spawn a grow and a shrink.
    fn backing_input(ctx: &Ctx) -> Result<BackingInput> {
        let HostSnapshot::Linux(f) = ctx.probe(ProbeDepth::Quick) else {
            return Err(linux_only("spawn"));
        };
        Ok(BackingInput::from_facts(&f, &propel_core::probe::classify(&f)))
    }

    /// What `auto` means for snapshot `m`: the backing its hot tier was put on for, by the
    /// host's measured decision (a build's, or `snapshots warm`'s); with no hot tier, that
    /// decision made now (pool trial included). Explicit requests stay as they are.
    fn resolve_auto(ctx: &Ctx, req: BackingRequest, m: &Manifest) -> Result<BackingRequest> {
        if req != BackingRequest::Auto {
            return Ok(req);
        }
        let kind = match snapshots::hot_state(m) {
            snapshots::HotState::Present => m.artifacts.mem.tiers.hot.as_ref().map(|h| h.kind.clone()),
            _ => None,
        };
        let kind = match kind {
            Some(k) => k,
            None => crate::snapshots::hot_kind(ctx)?,
        };
        Ok(propel_core::backing::request_for_hot(&kind))
    }

    /// Everything the holders of one spawn share. It keeps the store lock (shared) and the hot
    /// tier's hold until every holder has reported: by then each has recorded the snapshot it
    /// restores from (so `snapshots rm`/`prune` see it) and mapped its memory.
    struct Plan {
        m: Manifest,
        snapshot_name: Option<String>,
        backing: MemoryBacking,
        hot: HotReady,
        firecracker: PathBuf,
        vmstate: PathBuf,
        run_dir: PathBuf,
        /// The holder binary (this one) and where instances live.
        exe: PathBuf,
        root: PathBuf,
        _store: StoreLock,
    }

    impl Plan {
        fn spec(&self, name: Option<String>, slot: Option<u16>, a: &Knobs) -> SpawnSpec {
            let m = &self.m;
            SpawnSpec {
                id: instance::instance_id(),
                name,
                snapshot: m.id.clone(),
                snapshot_name: self.snapshot_name.clone(),
                firecracker: self.firecracker.clone(),
                vmstate: self.vmstate.clone(),
                hot: self.hot.path.clone(),
                memory_backing: self.backing,
                mem_mib: u32::try_from(m.artifacts.mem.bytes >> 20).unwrap_or(u32::MAX),
                ports: m.guest.ports.iter().map(|p| p.guest).collect(),
                egress: match m.guest.egress {
                    propel_core::recipe::Egress::Nat => LaunchEgress::Nat,
                    _ => LaunchEgress::None,
                },
                slot,
                clock_offset_ms: a.clock_offset_ms,
                inject_entropy: a.inject,
                wait_ready: a.wait_ready,
                timeout_ms: a.timeout_ms,
                started_mono_ns: a.started_mono_ns,
                warm_ms: self.hot.warm_ms,
                log_offset: m
                    .stats
                    .get(propel_core::build::SNAPSHOT_LOG_OFFSET)
                    .and_then(serde_json::Value::as_u64),
                run_dir: self.run_dir.clone(),
                cgroup: true,
            }
        }
    }

    /// The per-instance knobs of a spawn or reset.
    struct Knobs {
        clock_offset_ms: i64,
        inject: bool,
        wait_ready: bool,
        timeout_ms: u64,
        started_mono_ns: i64,
        /// `--wait-capacity`: until when a capacity refusal is waited out.
        capacity_deadline: Option<Instant>,
    }

    /// Runs `f` until it succeeds or fails for good: `capacity_exhausted` is waited out until
    /// `deadline`, `infra_kvm_entry_failed` retried once ([`super::next_attempt`]).
    fn with_retries<T>(deadline: Option<Instant>, mut f: impl FnMut() -> Result<T>) -> Result<T> {
        let mut kvm_retried = false;
        loop {
            match f() {
                Err(e) => match super::next_attempt(&e, Instant::now(), deadline, &mut kvm_retried) {
                    Some(wait) => std::thread::sleep(wait),
                    None => return Err(e),
                },
                ok => return ok,
            }
        }
    }

    /// Resolves, checks and warms the snapshot `arg` for a restore with `req`.
    fn plan(
        ctx: &Ctx,
        arg: &str,
        req: BackingRequest,
        rebuild_stale: bool,
        k: &Knobs,
        err: &mut dyn Write,
        o: Out,
    ) -> Result<Plan> {
        // The guards first (§6.2, IT-12): a refused backing fails before anything is touched.
        let host_input = backing_input(ctx)?;
        propel_core::backing::decide(req, &host_input)?;
        let assets = crate::snapshots::installed_assets(ctx)?;
        let host = propel_core::hostfp::current(&assets)?;
        let store = ctx.store();
        let hot_env = SystemHot { store: store.clone() };
        let lock = store.lock_shared()?;
        let now = jiff::Timestamp::now();
        let mut m = snapshots::find(&store, arg, Some(&host), now)?;
        let el = snapshots::eligibility(&m, Some(&host), now);
        if !el.is_eligible() {
            if !rebuild_stale {
                el.into_result(&m.id)?;
            }
            m = rebuild(ctx, &assets, &host, &m, err, o)?;
        }
        let decision = propel_core::backing::decide(resolve_auto(ctx, req, &m)?, &host_input)?;
        if !o.quiet {
            for w in &decision.warnings {
                let _ = writeln!(err, "warning: {w}");
            }
        }
        // A uffd restore reads whichever tier is there; rehydrating one, it puts it where the
        // host's decision keeps hot tiers.
        let want = match propel_core::backing::hot_need(decision.mode) {
            Some(k) => Some(k),
            None if snapshots::hot_state(&m) == snapshots::HotState::Present => None,
            None => Some(crate::snapshots::hot_kind(ctx)?),
        };
        let hot = with_retries(k.capacity_deadline, || {
            snapshots::ensure_hot(&store, &mut m, want.as_ref(), &hot_env)
        })?;
        Ok(Plan {
            snapshot_name: m.name.clone(),
            vmstate: store.snapshot_dir(&m.id).join(propel_core::store::VMSTATE),
            run_dir: ctx.run_dir.clone(),
            exe: ctx.exe.clone(),
            root: root(ctx),
            m,
            backing: decision.mode,
            hot,
            firecracker: assets.firecracker.path.clone(),
            _store: lock,
        })
    }

    /// `--rebuild-stale`: a fresh snapshot of the stale one's recorded recipe, built here.
    fn rebuild(
        ctx: &Ctx,
        assets: &propel_core::assets::installed::InstalledAssets,
        host: &propel_core::eligibility::HostFacts,
        stale: &Manifest,
        err: &mut dyn Write,
        o: Out,
    ) -> Result<Manifest> {
        use propel_core::build::{Builder, E2fs};
        use propel_core::resolve::{Endpoints, Resolver};
        let store = ctx.store();
        let http = propel_core::assets::download::Http::new(ctx.transport.clone());
        let hv = propel_core::fc::vm::Firecracker {
            firecracker: assets.firecracker.path.clone(),
            kernel: assets.kernel.path.clone(),
            rootfs: assets.rootfs.path.clone(),
            net: propel_core::net::slots::SlotNet::default(),
            instances: ctx.instances_dir(),
            cgroup: true,
        };
        let hot_env = SystemHot { store: store.clone() };
        let b = Builder {
            store: &store,
            resolver: Resolver {
                http: &http,
                store: &store,
                endpoints: Endpoints::default(),
            },
            hv: &hv,
            images: &E2fs,
            rootfs: &assets.rootfs,
            host,
            hot_kind: crate::snapshots::hot_kind(ctx)?,
            hot_env: &hot_env,
        };
        if !o.quiet {
            let _ = writeln!(
                err,
                "{} is stale here; rebuilding it from its recorded recipe",
                stale.id
            );
        }
        propel_core::boot::install_stop_signals();
        let built = b.rebuild(stale, &mut |phase, msg| {
            if !o.quiet {
                let _ = writeln!(err, "[{}] {msg}", phase.as_str());
            }
        })?;
        Ok(built.manifest)
    }

    /// Starts one holder and waits for its report; queues for capacity until the deadline.
    fn restore_one(p: &Plan, name: Option<String>, slot: Option<u16>, k: &Knobs) -> Result<Instance> {
        with_retries(k.capacity_deadline, || {
            launch(&p.exe, &p.root, &p.spec(name.clone(), slot, k)).and_then(Launched::wait)
        })
    }

    fn knobs(
        a_clock: Option<propel_core::duration::SignedDuration>,
        inject: bool,
        wait: WaitArg,
        timeout: u64,
        wait_capacity: Option<Duration>,
    ) -> Knobs {
        Knobs {
            clock_offset_ms: a_clock.map_or(0, |d| d.as_millis()),
            inject,
            wait_ready: wait == WaitArg::Ready,
            timeout_ms: timeout.max(1),
            started_mono_ns: instance::mono_ns(),
            capacity_deadline: wait_capacity.map(|d| Instant::now() + d),
        }
    }

    pub fn spawn(ctx: &Ctx, a: &SpawnArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
        require_root(ctx, "spawn")?;
        let k = knobs(
            a.clock_offset,
            !a.no_inject_entropy,
            a.wait,
            a.timeout.as_millis(),
            a.wait_capacity.map(|d| Duration::from_millis(d.as_millis())),
        );
        if let Some(n) = &a.name {
            propel_core::build::check_name(n)?;
        }
        let arg = match &a.snapshot {
            Some(s) => s.clone(),
            None => default_snapshot()?,
        };
        // Names first: a conflict fails before anything is restored.
        let names: Vec<Option<String>> = (0..a.count)
            .map(|i| instance_name(a.name.as_deref(), i, a.count))
            .collect();
        let all = instance::list_here(&root(ctx));
        let taken: Vec<&Listed> = all
            .iter()
            .filter(|l| l.live && names.iter().flatten().any(|n| l.name() == Some(n.as_str())))
            .collect();
        if let Some(l) = taken.first()
            && !a.replace
        {
            return Err(PropelError::NameConflict {
                name: l.name().unwrap_or_default().to_owned(),
            });
        }
        let p = plan(
            ctx,
            &arg,
            backing_request(a.memory_backing),
            a.rebuild_stale,
            &k,
            err,
            o,
        )?;
        // `--replace`: the old instances go once the new ones can be restored.
        for l in taken {
            super::kill_one(ctx, l)?;
        }
        let results: Vec<Result<Instance>> = std::thread::scope(|s| {
            let hs: Vec<_> = names
                .iter()
                .map(|n| s.spawn(|| restore_one(&p, n.clone(), None, &k)))
                .collect();
            hs.into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(PropelError::Internal("spawn thread panicked".into())))
                })
                .collect()
        });
        if let Some(e) = results.iter().find_map(|r| r.as_ref().err()).cloned() {
            // All or nothing: the instances that did come up go again.
            let all = instance::list_here(&root(ctx));
            for i in results.iter().flatten() {
                if let Some(l) = all.iter().find(|l| l.id == i.id) {
                    let _ = super::kill_one(ctx, l);
                }
            }
            return Err(e);
        }
        let v: Vec<Instance> = results.into_iter().flatten().collect();
        emit_spawned(&v, o, out)
    }

    pub fn reset(ctx: &Ctx, a: &ResetArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
        require_root(ctx, "reset")?;
        let l = find(ctx, a.instance.as_deref())?;
        let r = l.record.clone().ok_or_else(|| PropelError::NotFound {
            kind: "instance record".into(),
            id: l.id.clone(),
        })?;
        let slot = r.instance.slot.and_then(|s| u16::try_from(s).ok());
        let req = match r.instance.memory_backing {
            MemoryBacking::Hugetlb2m => BackingRequest::Hugetlb,
            MemoryBacking::Uffd4k => BackingRequest::Uffd,
            MemoryBacking::File4k => BackingRequest::File4k,
        };
        let k = knobs(
            Some(propel_core::duration::SignedDuration::from_millis(
                r.clock_offset_ms,
            )),
            r.inject_entropy,
            WaitArg::Ready,
            a.timeout.as_millis(),
            None,
        );
        let p = plan(ctx, &r.instance.snapshot, req, false, &k, err, o)?;
        super::kill_one(ctx, &l)?;
        let i = restore_one(&p, r.instance.name.clone(), slot, &k)?;
        emit_spawned(&[i], o, out)
    }
}
