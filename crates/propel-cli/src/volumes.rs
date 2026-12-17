//! `propel-engine volumes ls|create|inspect|rm`: clients of the daemon's `/v1/volumes` routes.
//! `--json` prints the daemon's answer as it is.

use crate::cli::VolumesCmd;
use crate::client::{Client, seg};
use crate::snapshots::human_bytes;
use crate::ui::{self, Cell, Paint, Style};
use crate::{Out, emit_json, line};
use propel_core::Result;
use propel_proto::api::{CreateVolumeRequest, DeleteVolumeResponse, Volume};
use std::io::Write;
use std::time::Duration;

/// How long creating a volume may take: a copy of the world, a check and a resize.
const CREATE_BUDGET: Duration = Duration::from_secs(10 * 60);

/// What a human calls a volume: its name, else its id.
pub fn handle(v: &Volume) -> &str {
    v.name.as_deref().unwrap_or(&v.id)
}

/// The volume table: name (or id), generation, size, the instance attached, the committed
/// hibernate snapshot. The full id and creation time with `verbose`.
pub fn ls_lines(v: &[Volume], s: Style, verbose: bool) -> Vec<String> {
    if v.is_empty() {
        return vec![format!(
            "No volumes. {} makes one.",
            s.accent("propel-engine spawn SNAPSHOT --volume NAME")
        )];
    }
    let rows: Vec<Vec<Cell>> = v
        .iter()
        .map(|x| {
            let mut r = Vec::new();
            if verbose {
                r.push(Cell::new(&x.id, Paint::Dim));
                r.push(Cell::new(x.name.as_deref().unwrap_or("–"), Paint::Strong));
            } else {
                r.push(Cell::new(handle(x), Paint::Strong));
            }
            r.push(Cell::plain(x.server.as_ref().map_or_else(
                || "–".to_owned(),
                |s| crate::snapshots::server_label(&format!("{} {}", s.kind, s.version), verbose),
            )));
            r.push(Cell::plain(x.generation.to_string()));
            r.push(Cell::plain(human_bytes(x.bytes)));
            r.push(match &x.instance {
                Some(i) => Cell::new(i, Paint::Accent),
                None => Cell::new("–", Paint::Dim),
            });
            r.push(Cell::new(
                x.committed_snapshot
                    .as_deref()
                    .map_or("–", |c| if verbose { c } else { crate::instances::short_id(c) }),
                Paint::Dim,
            ));
            if verbose {
                r.push(Cell::new(&x.created_at, Paint::Dim));
            }
            r
        })
        .collect();
    let header: &[&str] = if verbose {
        &[
            "ID",
            "NAME",
            "SERVER",
            "GEN",
            "SIZE",
            "INSTANCE",
            "HIBERNATE",
            "CREATED",
        ]
    } else {
        &["NAME", "SERVER", "GEN", "SIZE", "INSTANCE", "HIBERNATE"]
    };
    ui::table(s, header, &rows)
}

/// One volume, field by field.
pub fn inspect_lines(v: &Volume, s: Style) -> Vec<String> {
    let mut out = vec![
        format!("{} {}", s.strong(handle(v)), s.dim(&v.id)),
        format!("  generation  {}", v.generation),
        format!("  size        {}", human_bytes(v.bytes)),
        format!("  created     {}", v.created_at),
    ];
    if let Some(sv) = &v.server {
        out.push(format!("  server      {} {}", sv.kind, sv.version));
    }
    if let Some(c) = &v.cloned_from {
        out.push(format!("  cloned from {}", c.snapshot));
    }
    out.push(format!("  instance    {}", v.instance.as_deref().unwrap_or("–")));
    out.push(format!(
        "  lease       {}",
        v.lease
            .as_ref()
            .map_or_else(|| "–".to_owned(), |l| format!("{} since {}", l.instance, l.since))
    ));
    out.push(format!(
        "  hibernate   {}",
        v.committed_snapshot.as_deref().unwrap_or("–")
    ));
    out
}

pub fn run(c: &Client, cmd: &VolumesCmd, o: Out, out: &mut dyn Write) -> Result<()> {
    let s = o.style();
    match cmd {
        VolumesCmd::Ls => {
            let v: Vec<Volume> = c.get("/v1/volumes")?;
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return v.iter().try_for_each(|x| line(out, &x.id));
            }
            ls_lines(&v, s, o.verbose > 0)
                .into_iter()
                .try_for_each(|l| line(out, l))
        }
        VolumesCmd::Create { snapshot, name, size } => {
            let req = CreateVolumeRequest {
                from_snapshot: snapshot.clone(),
                name: name.clone(),
                size_mib: size.map(|g| u64::from(g) << 10),
            };
            let v: Volume = c.patient(CREATE_BUDGET).call("POST", "/v1/volumes", Some(&req))?;
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return line(out, &v.id);
            }
            line(
                out,
                format!(
                    "{} Created volume {} ({}) from {snapshot}",
                    s.ok("✓"),
                    s.strong(handle(&v)),
                    human_bytes(v.bytes)
                ),
            )?;
            line(
                out,
                s.hints(&[("spawn", &format!("propel-engine spawn --volume {}", handle(&v)))]),
            )
        }
        VolumesCmd::Inspect { volume } => {
            let v: Volume = c.get(&format!("/v1/volumes/{}", seg(volume)))?;
            if o.json {
                return emit_json(out, &v);
            }
            inspect_lines(&v, s).into_iter().try_for_each(|l| line(out, l))
        }
        VolumesCmd::Rm { volume, force } => {
            let path = format!(
                "/v1/volumes/{}{}",
                seg(volume),
                if *force { "?force=true" } else { "" }
            );
            let r: DeleteVolumeResponse = c.patient(CREATE_BUDGET).call::<(), _>("DELETE", &path, None)?;
            if o.json {
                return emit_json(out, &r);
            }
            if o.quiet {
                return Ok(());
            }
            for i in &r.instances_removed {
                line(out, format!("{} Stopped {}", s.ok("✓"), s.strong(i)))?;
            }
            line(out, format!("{} Deleted volume {}", s.ok("✓"), s.strong(volume)))
        }
    }
}

#[cfg(test)]
mod tests;
