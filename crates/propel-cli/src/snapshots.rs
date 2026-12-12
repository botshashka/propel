//! `propel snapshots ls|inspect|rm|prune|warm`: clients of the daemon's `/v1/snapshots`
//! routes. `--json` prints the daemon's answer as it is.

use crate::cli::SnapshotsCmd;
use crate::client::{Client, seg};
use crate::ui::{self, Cell, Paint, Spinner, Style};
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

/// `paper 26.3 #273` → `Paper 26.3` (the build only with `verbose`).
pub fn server_label(server: &str, verbose: bool) -> String {
    if server.is_empty() {
        return "–".into();
    }
    let s = if verbose {
        server
    } else {
        server.split(" #").next().unwrap_or(server)
    };
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Where a snapshot's memory is: `hot/disk`, `hot`, `disk` (evicted, restorable from the disk
/// tier), `evicted` — or its state when it isn't ready.
pub fn tier(r: &Row) -> (String, Paint) {
    if r.state != SnapshotState::Ready.as_str() {
        return (r.state.clone(), Paint::Error);
    }
    let disk = r.disk.as_ref().is_some_and(|d| d.as_str() == "ready");
    match (r.hot, disk) {
        (HotState::Present, true) => ("hot/disk".into(), Paint::Ok),
        (HotState::Present, false) => ("hot".into(), Paint::Ok),
        (_, true) => ("disk".into(), Paint::Plain),
        (_, false) => ("evicted".into(), Paint::Warn),
    }
}

/// The snapshot table: name (or short id), server, tier, size, time to expiry. The full id,
/// memory, eligibility and timestamps with `verbose`.
pub fn ls_lines(rows: &[Row], s: Style, verbose: bool, now: jiff::Timestamp) -> Vec<String> {
    if rows.is_empty() {
        return vec![format!("No snapshots. {} makes one.", s.accent("propel build"))];
    }
    let cells: Vec<Vec<Cell>> = rows
        .iter()
        .map(|r| {
            let (tier, paint) = tier(r);
            let size = match r.disk_bytes {
                Some(b) => human_bytes(b),
                None if r.memory_mib > 0 => human_bytes(u64::from(r.memory_mib) << 20),
                None => "–".into(),
            };
            let expires = if let Some(e) = &r.error {
                Cell::new(e, Paint::Error)
            } else if r.state == SnapshotState::Ready.as_str() && !r.eligible {
                Cell::new(format!("stale ({})", r.ineligible.join(", ")), Paint::Warn)
            } else if verbose {
                Cell::plain(r.expires_at.strftime("%Y-%m-%d %H:%M").to_string())
            } else {
                let u = ui::until(r.expires_at, now);
                let p = if u == "expired" { Paint::Warn } else { Paint::Dim };
                Cell::new(u, p)
            };
            let name = r
                .name
                .as_deref()
                .unwrap_or_else(|| crate::instances::short_id(&r.id));
            let mut v = Vec::new();
            if verbose {
                v.push(Cell::new(&r.id, Paint::Dim));
                v.push(Cell::new(r.name.as_deref().unwrap_or("–"), Paint::Strong));
            } else {
                v.push(Cell::new(name, Paint::Strong));
            }
            v.push(Cell::plain(server_label(&r.server, verbose)));
            v.push(Cell::new(tier, paint));
            v.push(Cell::plain(size));
            if verbose {
                v.push(Cell::plain(if r.memory_mib == 0 {
                    "–".to_owned()
                } else {
                    format!("{}M", r.memory_mib)
                }));
            }
            v.push(expires);
            v
        })
        .collect();
    let header: &[&str] = if verbose {
        &["ID", "NAME", "SERVER", "TIER", "SIZE", "MEM", "EXPIRES"]
    } else {
        &["NAME", "SERVER", "TIER", "SIZE", "EXPIRES"]
    };
    ui::table(s, header, &cells)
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

/// `warm`'s text: `✓ lp-demo  warmed  3 chunks → hugetlbfs  120 ms`. The hot file's path only
/// with `verbose`.
pub fn warm_line(shown: &str, r: &WarmReport, s: Style, verbose: bool) -> String {
    let warm = r
        .timings_ms
        .get("warm")
        .map(|ms| format!("  {}", s.ok(ui::ms(*ms))))
        .unwrap_or_default();
    let at = if verbose {
        format!(" {}", r.hot.path)
    } else {
        String::new()
    };
    let what = if r.rehydrated { "warmed" } else { "already hot" };
    format!(
        "{} {}  {what}  {} chunks verified · {}{at}{warm}",
        s.ok("✓"),
        s.strong(shown),
        r.verified_chunks,
        r.hot.kind
    )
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
            ls_lines(&rows, o.style(), o.verbose > 0, jiff::Timestamp::now())
                .into_iter()
                .try_for_each(|l| line(out, l))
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
            let s = o.style();
            r.removed.iter().try_for_each(|id| {
                line(
                    out,
                    format!(
                        "{} Removed {} ({})",
                        s.ok("✓"),
                        s.strong(id),
                        human_bytes(r.freed_bytes)
                    ),
                )
            })
        }
        SnapshotsCmd::Prune {
            keep_expired,
            keep_stale,
            expired: _,
            stale: _,
            keep_last,
            dry_run,
            verify,
        } => {
            let req = PruneRequest {
                keep_last: *keep_last,
                dry_run: *dry_run,
                verify: *verify,
                ..PruneRequest::new(*keep_expired, *keep_stale)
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
            // Verifying and rehydrating gigabytes takes seconds.
            let mut sp = Spinner::transient(o.ui, o.quiet || o.json, crate::instances::SLOW);
            sp.set_phase(&format!("Warming {snapshot}"), "verifying chunks");
            let v: Value = c.call::<(), _>("POST", &format!("/v1/snapshots/{}/warm", seg(snapshot)), None)?;
            sp.clear();
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return Ok(());
            }
            line(out, warm_line(snapshot, &parse(v)?, o.style(), o.verbose > 0))
        }
    }
}

#[cfg(test)]
mod tests;
