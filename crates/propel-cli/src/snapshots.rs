//! `propel snapshots ls|inspect|rm|prune|warm`: clients of the daemon's `/v1/snapshots`
//! routes. `--json` prints the daemon's answer as it is.

use crate::cli::SnapshotsCmd;
use crate::client::{Client, seg};
use crate::{Ctx, Out, emit_json, line};
use propel_core::assets::installed::InstalledAssets;
use propel_core::manifest::{Manifest, SnapshotState};
use propel_core::snapshots::{HotState, PruneReport, Row, WarmReport};
use propel_core::{PropelError, Result};
use propel_proto::api::{PruneRequest, PruneResponse, Snapshot};
use serde_json::Value;
use std::io::Write;

/// The installed runtime assets, or how to get them.
pub fn installed_assets(ctx: &Ctx) -> Result<InstalledAssets> {
    let store = propel_core::assets::AssetStore::new(&ctx.propel_home);
    InstalledAssets::read(&store).ok_or_else(|| PropelError::EnvUnsupported {
        message: format!("no runtime assets under {}", store.runtime.display()),
        remedy: Some("sudo propel setup".into()),
    })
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
            (HotState::Present, Some(k)) => k.to_string(),
            (HotState::Missing, _) => "evicted".to_owned(),
            _ => "–".to_owned(),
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
            // The daemon's view: the hot file is on its host.
            match s.hot_state.as_deref() {
                Some("present") => "present",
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

/// The daemon's answer as `T` (the prune and warm reports are JSON objects on the wire).
fn parse<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| PropelError::Internal(format!("the daemon's answer: {e}")))
}

pub fn run(c: &Client, cmd: &SnapshotsCmd, o: Out, out: &mut dyn Write) -> Result<()> {
    match cmd {
        SnapshotsCmd::Ls => {
            let v: Vec<Snapshot> = c.get("/v1/snapshots")?;
            if o.json {
                return emit_json(out, &v);
            }
            let rows: Vec<Row> = v.iter().map(Row::from_api).collect();
            ls_lines(&rows).into_iter().try_for_each(|l| line(out, l))
        }
        SnapshotsCmd::Inspect { snapshot } => {
            let v: Snapshot = c.get(&format!("/v1/snapshots/{}", seg(snapshot)))?;
            if o.json {
                return emit_json(out, &v);
            }
            let s: Snapshot<Manifest> = parse(serde_json::to_value(&v).map_err(PropelError::internal)?)?;
            inspect_lines(&s, o.verbose > 0)
                .into_iter()
                .try_for_each(|l| line(out, l))
        }
        // Refused (`in_use`) while live instances restore from it; `--force` kills them first.
        SnapshotsCmd::Rm { snapshot, force } => {
            let path = format!(
                "/v1/snapshots/{}{}",
                seg(snapshot),
                if *force { "?force=true" } else { "" }
            );
            let r: PruneResponse = c.call::<(), _>("DELETE", &path, None)?;
            if o.json {
                return emit_json(out, &r);
            }
            if o.quiet {
                return Ok(());
            }
            r.removed
                .iter()
                .try_for_each(|id| line(out, format!("Removed {id} ({})", human_bytes(r.freed_bytes))))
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
            let v: Value = c.call("POST", "/v1/snapshots/prune", Some(&req))?;
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return Ok(());
            }
            prune_lines(&parse(v)?).into_iter().try_for_each(|l| line(out, l))
        }
        SnapshotsCmd::Warm { snapshot } => {
            let v: Value = c.call::<(), _>("POST", &format!("/v1/snapshots/{}/warm", seg(snapshot)), None)?;
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return Ok(());
            }
            line(out, warm_line(&parse(v)?, o.verbose > 0))
        }
    }
}

#[cfg(test)]
mod tests;
