//! `propel doctor`, `propel setup`, and `propel serve`'s backing guard: the host-facing commands.
//! Human output is a checklist with one plain-English line per item and the exact fix command
//! under anything that failed; `--json` prints the core report types verbatim.

use crate::Out;
use crate::cli::{MemoryBackingArg, ServeArgs, SetupArgs};
use crate::ctx::{Ctx, HostSnapshot, ProbeDepth};
use propel_core::assets::installed::InstalledAssets;
use propel_core::assets::{
    AssetLock, AssetPlan, AssetStore, DownloadStats, Progress, ProviderKind, RuntimeAssets, provider_for,
};
use propel_core::backing::{self, BackingInput, BackingRequest};
use propel_core::digest::Digest;
use propel_core::doctor::{self, AssetsStatus, Check, DoctorReport, Os, Status};
use propel_core::manifest::Arch;
use propel_core::probe::{self, HostFacts, KvmVerdict};
use propel_core::setup::{self, IntegrateOptions, SystemReport};
use propel_core::{PropelError, Result};
use serde::Serialize;
use std::cell::RefCell;
use std::io::Write;
use std::time::Instant;

fn w(out: &mut dyn Write, s: impl AsRef<str>) -> Result<()> {
    writeln!(out, "{}", s.as_ref()).map_err(PropelError::internal)
}

fn mark(s: Status) -> &'static str {
    match s {
        Status::Pass => "✓",
        Status::Warn => "!",
        Status::Fail => "✗",
        Status::Skip => "–",
    }
}

/// The checklist, aligned. `verbose` adds each check's internals.
pub fn render_checks(out: &mut dyn Write, checks: &[Check], verbose: bool) -> Result<()> {
    let width = checks.iter().map(|c| c.title.chars().count()).max().unwrap_or(0);
    let pad = " ".repeat(width + 5);
    for c in checks {
        w(
            out,
            format!("  {} {:<width$}  {}", mark(c.status), c.title, c.summary),
        )?;
        if let Some(f) = &c.fix
            && matches!(c.status, Status::Fail | Status::Warn | Status::Skip)
        {
            w(out, format!("{pad}fix: {f}"))?;
        }
        if verbose && let Some(d) = &c.detail {
            w(out, format!("{pad}{d}"))?;
        }
    }
    Ok(())
}

pub fn render_doctor(out: &mut dyn Write, r: &DoctorReport, verbose: bool) -> Result<()> {
    let h = &r.host;
    let mut head = format!("Propel doctor — {} {}", h.os, h.arch);
    if let Some(cpu) = &h.cpu {
        head.push_str(&format!(" · {cpu}"));
    }
    if let Some(env) = h.env {
        head.push_str(&format!(" · {env}"));
    }
    w(out, head)?;
    w(out, "")?;
    render_checks(out, &r.checks, verbose)?;
    w(out, "")?;
    let fails = r.checks.iter().filter(|c| c.status == Status::Fail).count();
    if fails == 0 && h.os == Os::Macos {
        w(
            out,
            "This Mac meets Propel's requirements; the Lima bridge that runs servers arrives in M5.",
        )
    } else if fails == 0 {
        let backing = r
            .memory_backing
            .as_ref()
            .map(|b| format!(" (memory backing: {})", b.mode.as_str()))
            .unwrap_or_default();
        w(out, format!("Ready: this host can run Propel{backing}."))
    } else {
        let s = if fails == 1 { "" } else { "s" };
        w(
            out,
            format!("{fails} problem{s}: run the fix above, then `propel doctor` again."),
        )
    }
}

fn assets_status(ctx: &Ctx, f: &HostFacts) -> AssetsStatus {
    AssetsStatus::evaluate(
        &AssetStore::new(&ctx.propel_home),
        &AssetLock::embedded(),
        f.arch,
        (ctx.payload)(),
    )
}

pub fn doctor(ctx: &Ctx, o: Out, out: &mut dyn Write) -> Result<()> {
    let report = match ctx.probe(ProbeDepth::Full) {
        HostSnapshot::Linux(f) => doctor::linux_report(&f, assets_status(ctx, &f)),
        HostSnapshot::Macos(m) => doctor::macos_report(&m),
    };
    if o.json {
        crate::emit_json(out, &report)?;
    } else if !o.quiet {
        render_doctor(out, &report, o.verbose > 0)?;
    }
    match report.failure() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Setup progress lines on stderr (suppressed by `--quiet`).
struct StderrProgress<'a> {
    err: RefCell<&'a mut dyn Write>,
    quiet: bool,
}

impl Progress for StderrProgress<'_> {
    fn step(&self, msg: &str) {
        if !self.quiet {
            let _ = writeln!(self.err.borrow_mut(), "  • {msg}…");
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SetupResult {
    pub schema: &'static str,
    /// Assets were (re)installed by this run; `false` = already installed, nothing downloaded.
    pub fresh: bool,
    pub provider: ProviderKind,
    pub arch: Arch,
    pub assets_hash: Digest,
    pub summary: String,
    pub downloads: DownloadStats,
    pub elapsed_ms: u64,
    pub runtime: RuntimeAssets,
    pub system: SystemReport,
}

fn macos_setup(m: &propel_core::macos::MacFacts, o: Out, out: &mut dyn Write) -> Result<()> {
    let r = doctor::macos_report(m);
    if !o.json && !o.quiet {
        w(out, "Propel setup — macOS")?;
        w(out, "")?;
        render_checks(out, &r.checks, o.verbose > 0)?;
        w(out, "")?;
    }
    if let Some(e) = r.failure() {
        return Err(e);
    }
    Err(PropelError::NotImplemented {
        feature: "this Mac meets the requirements; the macOS Lima bridge (propel-vm)".into(),
        available_in: Some("M5".into()),
    })
}

/// Setup refuses a host doctor would fail on KVM: the assets would never run there.
fn require_kvm(f: &HostFacts) -> Result<()> {
    match probe::kvm_verdict(f, Some(probe::classify(f).env)) {
        KvmVerdict::Usable | KvmVerdict::RootOnly => Ok(()),
        KvmVerdict::Unusable { summary, fix } => Err(PropelError::EnvUnsupported {
            message: summary,
            remedy: fix,
        }),
    }
}

pub fn setup(ctx: &Ctx, a: &SetupArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let t0 = Instant::now();
    let facts = match ctx.probe(ProbeDepth::Quick) {
        HostSnapshot::Macos(m) => return macos_setup(&m, o, out),
        HostSnapshot::Linux(f) => f,
    };
    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: format!(
                "propel setup installs into {} and /etc, so it needs root",
                ctx.propel_home.display()
            ),
            remedy: Some(format!("sudo propel setup{}", if a.ci { " --ci" } else { "" })),
        });
    }
    // Fail before downloading anything: a dev build can't produce a bootable rootfs.
    let payload = (ctx.payload)()?;
    require_kvm(&facts)?;
    let lock = match &a.assets_lock {
        Some(p) => AssetLock::from_file(p)?,
        None => AssetLock::embedded(),
    };
    let plan = AssetPlan::new(&lock, facts.arch, payload);
    let store = AssetStore::new(&ctx.propel_home);
    let progress = StderrProgress {
        err: RefCell::new(err),
        quiet: o.quiet || o.json,
    };

    let installed = (!a.force)
        .then(|| InstalledAssets::read(&store))
        .flatten()
        .filter(|i| i.mismatch(&plan).is_none());
    let (runtime, downloads, fresh, provider_id) = match installed {
        Some(i) => (i.runtime(), DownloadStats::default(), false, i.provider),
        None => {
            if !o.json && !o.quiet {
                w(
                    out,
                    format!("Installing Propel runtime assets ({})", plan.summary()),
                )?;
            }
            let fallback;
            let provider = match &ctx.provider {
                Some(p) => p.as_ref(),
                None => {
                    fallback = provider_for(lock.provider, ctx.transport.clone());
                    fallback.as_ref()
                }
            };
            let (rt, stats) = provider.ensure(&plan, &store, &progress)?;
            InstalledAssets::new(&plan, provider.kind(), &rt).write(&store)?;
            (rt, stats, true, provider.kind())
        }
    };
    let assets_secs = t0.elapsed().as_secs_f64();

    let system = setup::integrate(
        &ctx.system,
        ctx.runner.as_ref(),
        &IntegrateOptions {
            ci: a.ci,
            exe: ctx.exe.clone(),
            member: ctx.sudo_user.clone(),
        },
    )?;
    let elapsed = t0.elapsed();
    let result = SetupResult {
        schema: "propel.setup/v1",
        fresh,
        provider: provider_id,
        arch: plan.arch,
        assets_hash: runtime.assets_hash,
        summary: plan.summary(),
        downloads,
        elapsed_ms: elapsed.as_millis() as u64,
        runtime,
        system,
    };
    if o.json {
        return crate::emit_json(out, &result);
    }
    if o.quiet {
        return Ok(());
    }
    render_setup(out, &result, assets_secs, elapsed.as_secs_f64(), o.verbose > 0)
}

fn change_word(c: setup::Change) -> &'static str {
    match c {
        setup::Change::Unchanged => "already in place",
        setup::Change::Created => "installed",
        setup::Change::Updated => "updated",
    }
}

fn render_setup(
    out: &mut dyn Write,
    r: &SetupResult,
    assets_secs: f64,
    total_secs: f64,
    verbose: bool,
) -> Result<()> {
    let assets = if r.fresh {
        let mib = r.downloads.bytes as f64 / (1 << 20) as f64;
        format!(
            "installed in {assets_secs:.1} s ({} downloads, {mib:.0} MiB) — {}",
            r.downloads.downloads, r.summary
        )
    } else {
        format!("already installed — {}", r.summary)
    };
    let group = match (&r.system.group, &r.system.member_added) {
        (g, Some(u)) => format!(
            "{}; added {u} (log out and back in to use propel without sudo)",
            if *g == setup::Change::Created {
                "created"
            } else {
                "exists"
            }
        ),
        (setup::Change::Created, None) => "created".into(),
        _ => "already in place".into(),
    };
    let mut rows = vec![("Runtime assets", assets), ("propel group", group)];
    if let Some(u) = r.system.udev_rule {
        rows.push((
            "KVM access",
            format!("udev rule {} (every user can open /dev/kvm)", change_word(u)),
        ));
    }
    if let Some(m) = r.system.kvm_msr_reports {
        rows.push((
            "KVM MSR reports",
            format!(
                "{}; modprobe.d option {} (keeps restores off a busy console)",
                match m.runtime {
                    setup::Change::Unchanged => "already off",
                    _ => "turned off",
                },
                change_word(m.persisted)
            ),
        ));
    }
    rows.push((
        "systemd units",
        format!(
            "{} (the daemon itself arrives in M4)",
            change_word(r.system.units)
        ),
    ));
    let width = rows.iter().map(|(t, _)| t.len()).max().unwrap_or(0);
    for (t, s) in rows {
        w(out, format!("  ✓ {t:<width$}  {s}"))?;
    }
    if verbose {
        let pad = " ".repeat(width + 6);
        w(out, format!("{pad}assets_hash {}", r.assets_hash))?;
        for (role, f) in [
            ("firecracker", &r.runtime.firecracker),
            ("kernel", &r.runtime.kernel),
            ("rootfs", &r.runtime.rootfs),
        ] {
            w(
                out,
                format!("{pad}{role:<11} {} ({} bytes)", f.path.display(), f.bytes),
            )?;
        }
    }
    w(out, "")?;
    w(
        out,
        format!("Setup complete in {total_secs:.1} s. Next: propel doctor"),
    )
}

/// `propel serve --memory-backing X`: decides the backing before anything starts, refusing a
/// host or request with no safe one (spec §6.2, IT-12).
pub fn check_serve_backing(ctx: &Ctx, a: &ServeArgs) -> Result<()> {
    let req = match a.memory_backing {
        MemoryBackingArg::Auto => BackingRequest::Auto,
        MemoryBackingArg::Hugetlb => BackingRequest::Hugetlb,
        MemoryBackingArg::Uffd => BackingRequest::Uffd,
        MemoryBackingArg::File4k => BackingRequest::File4k,
    };
    // Only hugetlb-2m depends on the pool's size, so only it pays for the trial.
    let depth = match req {
        BackingRequest::Auto | BackingRequest::Hugetlb => ProbeDepth::Backing,
        BackingRequest::Uffd | BackingRequest::File4k => ProbeDepth::Quick,
    };
    let HostSnapshot::Linux(f) = ctx.probe(depth) else {
        return Ok(());
    };
    let c = probe::classify(&f);
    backing::decide(req, &BackingInput::from_facts(&f, &c)).map(|_| ())
}

#[cfg(test)]
mod tests;
