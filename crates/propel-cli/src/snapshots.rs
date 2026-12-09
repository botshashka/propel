//! `propel snapshots ls|inspect|rm|prune|warm`, in-process against the store.

use crate::cli::SnapshotsCmd;
use crate::{Ctx, Out, emit_json, line};
use propel_core::assets::installed::InstalledAssets;
use propel_core::eligibility::HostFacts;
use propel_core::manifest::{HotKind, Manifest, SnapshotState};
use propel_core::snapshots::hot::HotEnv;
use propel_core::snapshots::{self, HotState, PruneReport, Row, WarmReport};
use propel_core::{PropelError, Result};
use propel_proto::api::{PruneRequest, PruneResponse, Snapshot};
use std::io::Write;

/// The installed runtime assets, or how to get them.
pub fn installed_assets(ctx: &Ctx) -> Result<InstalledAssets> {
    let store = propel_core::assets::AssetStore::new(&ctx.propel_home);
    InstalledAssets::read(&store).ok_or_else(|| PropelError::EnvUnsupported {
        message: format!("no runtime assets under {}", store.runtime.display()),
        remedy: Some("sudo propel setup".into()),
    })
}

/// This host's side of the fingerprint, when it can be known (Linux with assets installed).
pub fn host_facts(ctx: &Ctx) -> Option<HostFacts> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    propel_core::hostfp::current(&installed_assets(ctx).ok()?).ok()
}

/// The hot tier this host restores from: hugetlbfs for the hugetlb backing, tmpfs otherwise.
pub fn hot_kind(ctx: &Ctx) -> Result<HotKind> {
    use crate::ctx::{HostSnapshot, ProbeDepth};
    use propel_core::backing::{BackingInput, BackingRequest};
    let HostSnapshot::Linux(f) = ctx.probe(ProbeDepth::Backing) else {
        return Ok(HotKind::Tmpfs);
    };
    let c = propel_core::probe::classify(&f);
    let d = propel_core::backing::decide(BackingRequest::Auto, &BackingInput::from_facts(&f, &c))?;
    Ok(d.hot_kind())
}

/// The API view of a snapshot, with its eligibility here (an unknown host is never eligible).
pub fn api_view(m: &Manifest, host: Option<&HostFacts>) -> Snapshot<Manifest> {
    m.to_api(&snapshots::eligibility(m, host, jiff::Timestamp::now()))
}

fn hot_env(ctx: &Ctx) -> Box<dyn HotEnv> {
    #[cfg(target_os = "linux")]
    if ctx.is_root {
        return Box::new(propel_core::snapshots::hot::SystemHot { store: ctx.store() });
    }
    let _ = ctx;
    Box::new(propel_core::snapshots::hot::PlainDirs)
}

/// Bytes for humans: `512 MiB`, `1.3 GiB`.
pub fn human_bytes(b: u64) -> String {
    const MIB: f64 = (1 << 20) as f64;
    let mib = b as f64 / MIB;
    if mib >= 1024.0 {
        format!("{:.1} GiB", mib / 1024.0)
    } else if b >= 1 << 20 {
        format!("{mib:.0} MiB")
    } else {
        format!("{b} B")
    }
}

pub fn ls_lines(rows: &[Row]) -> Vec<String> {
    if rows.is_empty() {
        return vec!["No snapshots. `propel build` makes one.".into()];
    }
    let mut v = vec![format!(
        "{:<30} {:<16} {:<18} {:>6} {:<14} {:<16} {:<8} {}",
        "ID", "NAME", "SERVER", "MEM", "HOT", "DISK", "ELIGIBLE", "EXPIRES"
    )];
    for r in rows {
        let hot = match (r.hot, &r.hot_kind) {
            (HotState::Present, Some(k)) => k.clone(),
            (HotState::Missing, _) => "evicted".into(),
            _ => "–".into(),
        };
        let disk = match (&r.disk, r.disk_bytes) {
            (Some(s), Some(b)) => format!("{s} {}", human_bytes(b)),
            _ => "–".into(),
        };
        let expires = if r.error.is_some() {
            r.error.clone().unwrap_or_default()
        } else {
            r.expires_at.strftime("%Y-%m-%d %H:%M").to_string()
        };
        v.push(format!(
            "{:<30} {:<16} {:<18} {:>6} {:<14} {:<16} {:<8} {}",
            r.id,
            r.name.as_deref().unwrap_or("–"),
            if r.server.is_empty() { "–" } else { &r.server },
            if r.memory_mib == 0 {
                "–".to_owned()
            } else {
                format!("{}M", r.memory_mib)
            },
            hot,
            disk,
            if r.state == SnapshotState::Ready.as_str() {
                if r.eligible { "yes" } else { "no" }
            } else {
                r.state.as_str()
            },
            expires
        ));
    }
    v
}

/// `inspect`'s text. Host paths (hot file, images) only with `verbose`.
pub fn inspect_lines(s: &Snapshot<Manifest>, verbose: bool) -> Vec<String> {
    let m = &s.manifest;
    let mem = &m.artifacts.mem;
    let mut v = vec![format!(
        "{}{}  {}, {}",
        m.id,
        m.name.as_deref().map(|n| format!(" ({n})")).unwrap_or_default(),
        m.state,
        if s.eligible {
            "eligible"
        } else {
            "not eligible here"
        }
    )];
    let g = &m.guest.server;
    v.push(format!(
        "  server    {} {} #{} (protocol {})",
        g.kind, g.version, g.build, g.protocol
    ));
    v.push(format!(
        "  created   {}  ·  expires {}",
        m.created_at, m.expires_at
    ));
    v.push(format!(
        "  vm        {} MiB, {} vCPUs  ·  {} non-zero",
        m.fingerprint.memory_mib,
        m.fingerprint.vcpus,
        human_bytes(mem.nonzero_bytes)
    ));
    v.push(match &mem.tiers.hot {
        Some(h) => format!(
            "  hot       {}{} ({})",
            h.kind,
            if verbose {
                format!(" {}", h.path)
            } else {
                String::new()
            },
            match snapshots::hot_state(m) {
                HotState::Present => "present",
                _ => "evicted: `propel snapshots warm` restores it",
            }
        ),
        None => "  hot       none".into(),
    });
    v.push(match &mem.tiers.disk {
        Some(d) => format!(
            "  disk      {} · {} ({})",
            d.state,
            human_bytes(d.bytes),
            d.format
        ),
        None => "  disk      none (memory-only)".into(),
    });
    v.push(format!("  recipe    {}", m.fingerprint.recipe_hash));
    if verbose {
        for i in &m.artifacts.images {
            v.push(format!("  {:<9} {}", i.role.as_str(), i.path));
        }
    }
    let stats: Vec<String> = m
        .stats
        .iter()
        .filter_map(|(k, val)| Some(format!("{} {:.0} ms", k.strip_suffix("_ms")?, val.as_f64()?)))
        .collect();
    if !stats.is_empty() {
        v.push(format!("  timings   {}", stats.join(", ")));
    }
    for r in &s.ineligible_reasons {
        let fmt = |x: &Option<serde_json::Value>| x.as_ref().map_or("–".into(), ToString::to_string);
        v.push(format!(
            "  ✗ {} ({:?}): snapshot {}, host {}",
            r.field,
            r.kind,
            fmt(&r.snapshot),
            fmt(&r.host)
        ));
    }
    v
}

pub fn prune_lines(r: &PruneReport) -> Vec<String> {
    let verb = if r.dry_run { "Would remove" } else { "Removed" };
    let mut v: Vec<String> = r
        .removed
        .iter()
        .map(|p| {
            format!(
                "  {:<14} {} ({}){}",
                p.reason.as_str(),
                p.what,
                human_bytes(p.bytes),
                p.detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default()
            )
        })
        .collect();
    v.insert(
        0,
        format!(
            "{verb} {} item(s), {}; {} snapshot(s) kept",
            r.removed.len(),
            human_bytes(r.freed_bytes),
            r.kept.len()
        ),
    );
    v.extend(r.warnings.iter().map(|w| format!("  warning: {w}")));
    v
}

/// `warm`'s text. The hot file's path only with `verbose`.
pub fn warm_line(r: &WarmReport, verbose: bool) -> String {
    let warm = r
        .timings_ms
        .get("warm")
        .map(|ms| format!(" in {ms:.0} ms"))
        .unwrap_or_default();
    let at = if verbose {
        format!(" at {}", r.hot.path)
    } else {
        String::new()
    };
    if r.rehydrated {
        format!(
            "Warmed {}: {} chunks verified and written to {}{at}{warm}",
            r.id, r.verified_chunks, r.hot.kind
        )
    } else {
        format!(
            "{} is already hot ({}{at}); {} chunks verified",
            r.id, r.hot.kind, r.verified_chunks
        )
    }
}

pub fn run(ctx: &Ctx, c: &SnapshotsCmd, o: Out, out: &mut dyn Write) -> Result<()> {
    let store = ctx.store();
    match c {
        SnapshotsCmd::Ls => {
            let host = host_facts(ctx);
            let rows = snapshots::rows(&store, host.as_ref(), jiff::Timestamp::now())?;
            if o.json {
                return emit_json(out, &rows);
            }
            ls_lines(&rows).into_iter().try_for_each(|l| line(out, l))
        }
        SnapshotsCmd::Inspect { snapshot } => {
            let host = host_facts(ctx);
            let m = snapshots::find(&store, snapshot, host.as_ref(), jiff::Timestamp::now())?;
            let s = api_view(&m, host.as_ref());
            if o.json {
                return emit_json(out, &s);
            }
            inspect_lines(&s, o.verbose > 0)
                .into_iter()
                .try_for_each(|l| line(out, l))
        }
        // Refused while live instances restore from it; `--force` kills them first.
        SnapshotsCmd::Rm { snapshot, force } => {
            let host = host_facts(ctx);
            if *force {
                let m = snapshots::find(&store, snapshot, host.as_ref(), jiff::Timestamp::now())?;
                let root = crate::instances::root(ctx);
                for l in propel_core::instance::list_here(&root)
                    .iter()
                    .filter(|l| l.live && l.snapshot() == Some(m.id.as_str()))
                {
                    crate::instances::kill_one(ctx, l)?;
                }
            }
            let _lock = store.lock_exclusive()?;
            let (id, freed) = snapshots::rm(&store, snapshot, host.as_ref(), &*hot_env(ctx))?;
            if o.json {
                return emit_json(
                    out,
                    &PruneResponse {
                        removed: vec![id],
                        freed_bytes: freed,
                    },
                );
            }
            if o.quiet {
                return Ok(());
            }
            line(out, format!("Removed {id} ({})", human_bytes(freed)))
        }
        SnapshotsCmd::Prune {
            expired,
            stale,
            keep_last,
            dry_run,
            verify,
        } => {
            let req = PruneRequest {
                expired: *expired,
                stale: *stale,
                keep_last: *keep_last,
                dry_run: *dry_run,
                verify: *verify,
            };
            let host = host_facts(ctx);
            if req.stale && host.is_none() {
                return Err(PropelError::EnvUnsupported {
                    message: "--stale compares snapshots with this host's fingerprint, which needs Linux and installed runtime assets".into(),
                    remedy: Some("sudo propel setup".into()),
                });
            }
            let _lock = store.lock_exclusive()?;
            let r = snapshots::prune(
                &store,
                &req,
                host.as_ref(),
                jiff::Timestamp::now(),
                &*hot_env(ctx),
            )?;
            if o.json {
                return emit_json(out, &r);
            }
            if o.quiet {
                return Ok(());
            }
            prune_lines(&r).into_iter().try_for_each(|l| line(out, l))
        }
        SnapshotsCmd::Warm { snapshot } => {
            let host = host_facts(ctx);
            let _lock = store.lock_exclusive()?;
            let mut m = snapshots::find(&store, snapshot, host.as_ref(), jiff::Timestamp::now())?;
            // Rehydrated onto the tier this host restores from now, whatever it was built on.
            let r = snapshots::warm(&store, &mut m, &hot_kind(ctx)?, &*hot_env(ctx))?;
            if o.json {
                return emit_json(out, &r);
            }
            if o.quiet {
                return Ok(());
            }
            line(out, warm_line(&r, o.verbose > 0))
        }
    }
}

#[cfg(test)]
mod tests;
