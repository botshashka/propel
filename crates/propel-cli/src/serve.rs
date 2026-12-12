//! `propel serve` (spec §3.2, §5.2): decides the memory backing once, starts the supervisor
//! (reconcile, slot pool, background disk tiers) and serves the API until SIGTERM/SIGINT or
//! `--idle-exit` — after which `--idle-poweroff` powers the machine off (spec §5.5: the Lima VM
//! sleeps when unused).

use crate::cli::{HttpListen, MemoryBackingArg, ServeArgs};
use crate::ctx::{Ctx, HostSnapshot, ProbeDepth};
use propel_core::backing::{self, BackingDecision, BackingInput, BackingRequest};
use propel_core::daemon::listen::ExitReason;
use propel_core::probe::{self, HostFacts};
use propel_core::setup::Runner;
use propel_core::{PropelError, Result};
use propel_proto::api::HostSummary;

pub fn backing_request(a: MemoryBackingArg) -> BackingRequest {
    match a {
        MemoryBackingArg::Auto => BackingRequest::Auto,
        MemoryBackingArg::Hugetlb => BackingRequest::Hugetlb,
        MemoryBackingArg::Uffd => BackingRequest::Uffd,
        MemoryBackingArg::File4k => BackingRequest::File4k,
    }
}

/// The host and the backing every restore will use, decided before anything starts: a host or
/// request with no safe backing is refused (spec §6.2, IT-12).
pub fn decide(ctx: &Ctx, a: &ServeArgs) -> Result<(Box<HostFacts>, BackingDecision)> {
    let req = backing_request(a.memory_backing);
    // Only hugetlb-2m depends on the pool's size, so only it pays for the trial.
    let depth = match req {
        BackingRequest::Auto | BackingRequest::Hugetlb => ProbeDepth::Backing,
        BackingRequest::Uffd | BackingRequest::File4k => ProbeDepth::Quick,
    };
    let HostSnapshot::Linux(mut f) = ctx.probe(depth) else {
        return Err(PropelError::EnvUnsupported {
            message: "`propel serve` runs Firecracker microVMs, which needs Linux with KVM".into(),
            remedy: Some("on macOS the Lima bridge runs the daemon (`propel vm start`)".into()),
        });
    };
    if depth == ProbeDepth::Backing
        && ctx.is_root
        && let Some((free, want)) = headroom_short(&f)
        && !make_headroom(ctx, free, want).is_empty()
        && let HostSnapshot::Linux(again) = ctx.probe(depth)
    {
        f = again;
    }
    let c = probe::classify(&f);
    let d = backing::decide(req, &BackingInput::from_facts(&f, &c))?;
    Ok((f, d))
}

/// `(free, want)` when the probe's trial could free fewer pages than one instance needs
/// ([`backing::instance_pool_pages`]) beyond what Propel's hot snapshots hold, though the host
/// passes counting them: a restart with hot snapshots in place, on a host whose memory they
/// fill. `None` without a trial or hot pages, or on a host short anyway.
pub fn headroom_short(f: &HostFacts) -> Option<(u64, u64)> {
    let h = &f.hugetlb;
    let t = h.trial.as_ref().filter(|_| h.trial_error.is_none())?;
    let want = backing::instance_pool_pages();
    let hot = h.propel_hot_pages.unwrap_or(0);
    // A host short even counting its hot snapshots is refused either way: evicting them
    // wouldn't change that, only cost their hot tiers.
    let enough = t.free_after + hot >= backing::min_pool_pages();
    (hot > 0 && enough && t.free_after < want).then_some((t.free_after, want))
}

/// Evicts the oldest hot tiers that have a ready disk tier until `want` pages are free
/// ([`propel_core::snapshots::make_hot_headroom`]), so Propel's own hot cache never keeps the
/// daemon (or an instance) from starting; each is re-warmed from its disk tier on demand.
/// Only while no other daemon runs (`run/daemon.lock`, held meanwhile); best effort: a start
/// still short after it is logged.
pub fn make_headroom(ctx: &Ctx, free: u64, want: u64) -> Vec<propel_core::snapshots::Evictable> {
    let store = ctx.store();
    let Ok(Some(_daemon)) = propel_core::fsx::lock_file(&store.daemon_lock(), false) else {
        return Vec::new();
    };
    #[cfg(target_os = "linux")]
    let env = propel_core::snapshots::hot::SystemHot { store: store.clone() };
    #[cfg(not(target_os = "linux"))]
    let env = propel_core::snapshots::hot::PlainDirs;
    match propel_core::snapshots::make_hot_headroom(&store, free, want, &env) {
        Ok(evicted) => {
            for e in &evicted {
                propel_core::logln!(
                    "propel serve: evicted the hot tier of {} ({} 2 MiB pages; re-warmed from its disk tier on demand): only {free} of the {want} pages an instance needs were free",
                    e.id,
                    e.pages
                );
            }
            let have = free + evicted.iter().map(|e| e.pages).sum::<u64>();
            if have < want {
                propel_core::logln!(
                    "propel serve: warning: only {have} of the {want} 2 MiB pages an instance needs are free; the rest is held by hot tiers that can't be evicted (memory-only, in use, or without a ready disk tier): spawns are refused until `propel snapshots rm` frees them"
                );
            }
            evicted
        }
        Err(e) => {
            propel_core::logln!("propel serve: warning: no hot tier evicted ({e})");
            Vec::new()
        }
    }
}

/// The `Health.host` summary of probed facts.
pub fn summary(f: &HostFacts) -> HostSummary {
    HostSummary {
        arch: f.arch.to_string(),
        env: probe::classify(f).env,
        kernel: f.kernel_release.clone(),
        cpu: f.cpu_model.clone().unwrap_or_default(),
        kvm: f.kvm.access == probe::KvmAccess::Ok,
    }
}

/// The instance cap when `--max-instances` isn't given (spec §3.3: `min(slots, 8)`; ≤ 6 ×
/// 2-vCPU Paper VMs were clean on both clouds).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_MAX_INSTANCES: u32 = 8;

/// The daemon's instance cap: `--max-instances`, else `min(--slots, 8)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn max_instances(a: &ServeArgs) -> u32 {
    a.max_instances
        .unwrap_or_else(|| a.slots.min(DEFAULT_MAX_INSTANCES))
}

/// Where the daemon listens.
pub fn listen_config(
    ctx: &Ctx,
    a: &ServeArgs,
    group: Option<u32>,
) -> Result<propel_core::daemon::listen::ListenConfig> {
    let crate::cli::Host::Unix(unix) = &a.listen else {
        return Err(PropelError::InvalidArgument("--listen takes unix:PATH".into()));
    };
    Ok(propel_core::daemon::listen::ListenConfig {
        unix: unix.clone(),
        http: match a.http {
            HttpListen::Off => None,
            HttpListen::On(addr) => Some(addr),
        },
        token_path: ctx.propel_home.join(propel_core::daemon::listen::TOKEN_FILE),
        group,
        idle_exit: a
            .idle_exit
            .map(|d| std::time::Duration::from_millis(d.as_millis())),
        activation: !a.session,
    })
}

/// What a daemon starts with, decided before anything is touched.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Plan {
    pub decision: BackingDecision,
    /// userfaultfd works here: durable wakes page their memory from the disk tier's chunks.
    pub uffd: bool,
    pub summary: HostSummary,
    pub assets: propel_core::assets::installed::InstalledAssets,
    pub listen: propel_core::daemon::listen::ListenConfig,
}

/// Every check that needs no VM, in order: arguments, the backing guard, root, the runtime
/// assets.
pub fn plan(ctx: &Ctx, a: &ServeArgs) -> Result<Plan> {
    a.validate().map_err(PropelError::InvalidArgument)?;
    let (facts, decision) = decide(ctx, a)?;
    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "`propel serve` needs root (it runs microVMs in network namespaces)".into(),
            remedy: Some("sudo systemctl start propel.socket (installed by `sudo propel setup`)".into()),
        });
    }
    let uffd =
        BackingInput::from_facts(&facts, &probe::classify(&facts)).uffd != backing::UffdUse::Unavailable;
    Ok(Plan {
        uffd,
        assets: crate::snapshots::installed_assets(ctx)?,
        summary: summary(&facts),
        listen: listen_config(ctx, a, propel_core::daemon::listen::propel_gid())?,
        decision,
    })
}

/// What `--idle-poweroff` runs: asynchronous, so the daemon exits before systemd stops it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const POWEROFF: &[&str] = &["systemctl", "poweroff", "--no-block"];

/// What follows the daemon's run: its error as is; after an idle exit with `--idle-poweroff`,
/// [`POWEROFF`] through `runner`. [`propel_core::daemon::listen::run`] returns only once the
/// backend's shutdown finished (instances reaped, hugepages handed back, slots and the socket
/// gone), and an idle exit happens only while nothing runs — so nothing is cut short. A signal
/// (`systemctl stop`, Ctrl-C) or an error never powers off.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn after_exit(ended: Result<ExitReason>, a: &ServeArgs, runner: &dyn Runner) -> Result<()> {
    match ended? {
        ExitReason::Idle if a.idle_poweroff => {
            propel_core::logln!("propel serve: idle; powering off (--idle-poweroff)");
            runner.run(POWEROFF)
        }
        ExitReason::Idle | ExitReason::Signal => Ok(()),
    }
}

pub fn serve(ctx: &Ctx, a: &ServeArgs) -> Result<()> {
    // Before the supervisor's threads start talking to VMs (reconcile re-binds gateways).
    propel_core::daemon::listen::ignore_sigpipe();
    let p = plan(ctx, a)?;
    for w in &p.decision.warnings {
        propel_core::logln!("propel serve: warning: {w}");
    }
    run(ctx, a, p)
}

#[cfg(not(target_os = "linux"))]
fn run(_: &Ctx, _: &ServeArgs, _: Plan) -> Result<()> {
    Err(PropelError::EnvUnsupported {
        message: "`propel serve` runs Firecracker microVMs, which needs Linux with KVM".into(),
        remedy: Some("run it on a Linux host with KVM (`propel doctor` checks one)".into()),
    })
}

#[cfg(target_os = "linux")]
fn run(ctx: &Ctx, a: &ServeArgs, p: Plan) -> Result<()> {
    use propel_core::daemon::supervisor::{DaemonConfig, Supervisor};
    use std::sync::Arc;
    let host = propel_core::hostfp::current(&p.assets)?;
    propel_core::logln!(
        "propel serve: {} memory backing ({})",
        p.decision.mode,
        p.decision.reason
    );
    let sup = Supervisor::start(DaemonConfig {
        store: ctx.store(),
        assets: p.assets,
        host,
        summary: p.summary,
        backing: p.decision,
        static_hugepages: a.hugepages == crate::cli::HugepagesArg::Static,
        max_instances: max_instances(a),
        max_asleep: a.max_asleep,
        net: propel_core::net::slots::SlotNet {
            port_base: a.port_base,
            ..propel_core::net::slots::SlotNet::default()
        },
        transport: ctx.transport.clone(),
        version: propel_core::VERSION.to_owned(),
        build_id: env!("PROPEL_BUILD_ID_RESOLVED").to_owned(),
        cgroup: true,
        uffd: p.uffd,
    })?;
    after_exit(
        propel_core::daemon::listen::run(Arc::new(sup), &p.listen),
        a,
        ctx.runner.as_ref(),
    )
}
