//! `propel build` (spec §5.4): the client checks the recipe, uploads its local inputs and asks
//! the daemon to build, rendering the progress it streams; it writes the `propel.lock` the
//! daemon resolved next to the recipe.

use crate::cli::{BuildArgs, StoreArg};
use crate::client::Client;
use crate::{Out, emit_json};
use propel_core::lock::{LOCK_FILE, Lock};
use propel_core::manifest::Manifest;
use propel_core::recipe::Recipe;
use propel_core::resolve::uploads::LocalInputs;
use propel_core::{PropelError, Result};
use propel_proto::api::{BuildEvent, CreateSnapshotRequest, Snapshot, Store, UploadedInputs};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The recipe and its lock, as read from disk.
#[derive(Debug)]
pub struct Loaded {
    pub recipe: Recipe,
    pub dir: PathBuf,
    pub origin: String,
    pub lock_path: PathBuf,
    pub lock: Option<Lock>,
}

/// Reads `propel.lock` next to the recipe, when there is one.
pub fn read_lock(path: &Path) -> Result<Option<Lock>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Lock::from_toml(&text, Some(&path.display().to_string())).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(PropelError::io("read", path, e)),
    }
}

/// `propel.lock`, given the recipe directory's owner so a `sudo propel build` leaves a lock the
/// user can commit and edit. The lock is written either way; a failed chown is returned as a
/// warning (the build itself succeeded).
pub fn write_lock(path: &Path, lock: &Lock) -> Result<Option<String>> {
    propel_core::fsx::write_atomic(path, lock.to_toml().as_bytes(), 0o644)?;
    let dir = propel_core::fsx::parent_dir(path);
    if let Ok(md) = std::fs::metadata(dir) {
        use std::os::unix::fs::MetadataExt;
        let ours = std::fs::metadata(path).map(|f| (f.uid(), f.gid())).ok();
        if md.uid() != 0
            && ours != Some((md.uid(), md.gid()))
            && let Err(e) = std::os::unix::fs::chown(path, Some(md.uid()), Some(md.gid()))
        {
            return Ok(Some(format!(
                "{} is owned by root ({e}); `sudo chown {}:{} {}` hands it back",
                path.display(),
                md.uid(),
                md.gid(),
                path.display()
            )));
        }
    }
    Ok(None)
}

pub fn load(a: &BuildArgs) -> Result<Loaded> {
    let path = crate::recipe_path(&a.recipe_arg());
    let recipe = crate::check_recipe(&path, a.name.as_deref())?;
    let dir = propel_core::fsx::parent_dir(&path).to_path_buf();
    let lock_path = dir.join(LOCK_FILE);
    let lock = read_lock(&lock_path)?;
    Ok(Loaded {
        origin: path.display().to_string(),
        recipe,
        dir,
        lock_path,
        lock,
    })
}

/// Human summary of a build. The hot file's path only with `verbose`.
pub fn summary(m: &Manifest, cached: bool, lock_written: Option<&Path>, verbose: bool) -> Vec<String> {
    let mut v = Vec::new();
    let name = m.name.as_deref().map(|n| format!(" ({n})")).unwrap_or_default();
    if cached {
        v.push(format!("{}{name} is up to date (cached; --force rebuilds)", m.id));
    } else {
        let s = |k: &str| m.stats.get(k).and_then(serde_json::Value::as_f64);
        let secs = |k: &str| s(k).map_or("–".to_owned(), |ms| format!("{:.1} s", ms / 1e3));
        v.push(format!("Built {}{name}", m.id));
        v.push(format!(
            "  bake {}  ·  boot→ready {}  ·  snapshot path {}",
            if m.stats.contains_key("bake_ms") {
                secs("bake_ms")
            } else {
                "cached".to_owned()
            },
            secs("boot_to_ready_ms"),
            secs("critical_path_ms"),
        ));
    }
    let mem = &m.artifacts.mem;
    let hot = mem.tiers.hot.as_ref().map_or("none".to_owned(), |h| {
        if verbose {
            format!("{} {}", h.kind, h.path)
        } else {
            h.kind.to_string()
        }
    });
    v.push(format!(
        "  memory {} MiB ({} MiB non-zero)  ·  hot {hot}",
        mem.bytes >> 20,
        mem.nonzero_bytes >> 20
    ));
    v.push(match &mem.tiers.disk {
        Some(d) => format!("  disk tier {} · {} MiB ({})", d.state, d.bytes >> 20, d.format),
        None => "  disk tier none (--store memory: lost on reboot)".to_owned(),
    });
    if let Some(p) = lock_written {
        v.push(format!("Wrote {}", p.display()));
    }
    v
}

/// The build request a command line asks for, with the recipe as JSON (shorthand expanded) and
/// the lock the client has.
pub fn request(a: &BuildArgs, l: &Loaded, inputs: Option<UploadedInputs>) -> Result<CreateSnapshotRequest> {
    Ok(CreateSnapshotRequest {
        recipe: to_json(&l.recipe)?,
        name: a.name.clone(),
        store: match a.store {
            StoreArg::Disk => Store::Disk,
            StoreArg::Memory => Store::Memory,
        },
        force: a.force,
        max_age_s: a.max_age.map(|d| d.as_secs()),
        locked: a.locked,
        lock: l.lock.as_ref().map(to_json).transpose()?,
        origin: Some(l.origin.clone()),
        inputs,
    })
}

fn to_json<T: serde::Serialize>(v: &T) -> Result<serde_json::Value> {
    serde_json::to_value(v).map_err(PropelError::internal)
}

/// Uploads the blobs the daemon lacks (`HEAD` first, so a rebuild uploads nothing).
fn upload(c: &Client, local: &LocalInputs, o: Out, err: &mut dyn Write) -> Result<()> {
    for u in &local.uploads {
        let sha = u.sha256.to_string();
        if c.has_blob(&sha)? {
            continue;
        }
        if !o.quiet && !o.json {
            let _ = writeln!(
                err,
                "[upload] {} ({})",
                u.what,
                crate::snapshots::human_bytes(u.bytes)
            );
        }
        c.put_blob(&sha, &u.path, u.bytes)?;
    }
    Ok(())
}

/// One line of the build's NDJSON stream: progress to stderr, the result or the error kept.
pub(crate) fn on_event(
    l: &str,
    o: Out,
    err: &mut dyn Write,
    end: &mut Option<Result<Snapshot>>,
) -> Result<bool> {
    let ev: BuildEvent = serde_json::from_str(l)
        .map_err(|e| PropelError::Internal(format!("the daemon's build stream: {e}")))?;
    match ev {
        BuildEvent::Progress { phase, msg, .. } => {
            // A progress line without a message is a keepalive.
            if let Some(m) = msg
                && !o.quiet
            {
                let _ = writeln!(err, "[{}] {m}", phase.as_str());
            }
            Ok(true)
        }
        BuildEvent::Result { snapshot } => {
            *end = Some(Ok(snapshot));
            Ok(false)
        }
        BuildEvent::Error { error } => {
            *end = Some(Err(PropelError::Reported(error)));
            Ok(false)
        }
    }
}

/// `propel build` of a recipe already [`load`]ed (checked before the daemon is reached: on macOS
/// reaching it may start a VM).
pub fn build(
    c: &Client,
    a: &BuildArgs,
    loaded: Loaded,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let local = propel_core::resolve::uploads::local_inputs(
        &loaded.recipe,
        &loaded.dir,
        Some(&loaded.origin),
        &std::env::temp_dir(),
    )?;
    upload(c, &local, o, err)?;
    let req = request(a, &loaded, (!local.is_empty()).then(|| local.inputs.clone()))?;
    let mut end = None;
    c.stream("POST", "/v1/snapshots", Some(&req), |l| {
        on_event(l, o, err, &mut end)
    })?;
    let s = end.unwrap_or_else(|| {
        Err(PropelError::DaemonUnreachable {
            host: c.target.to_string(),
            message: "the build stream ended without a result (did the daemon stop?)".into(),
        })
    })?;
    finish(&loaded, s, o, out, err)
}

/// Writes the lock the daemon resolved (when it changed) and prints the result.
pub fn finish(l: &Loaded, s: Snapshot, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let lock_written = match (&s.lock, s.lock_changed) {
        (Some(v), true) => {
            let lock: Lock = serde_json::from_value(v.clone())
                .map_err(|e| PropelError::Internal(format!("the daemon's lock: {e}")))?;
            if let Some(w) = write_lock(&l.lock_path, &lock)? {
                writeln!(err, "warning: {w}").map_err(PropelError::internal)?;
            }
            Some(l.lock_path.clone())
        }
        _ => None,
    };
    if o.json {
        return emit_json(out, &s);
    }
    let m: Manifest = serde_json::from_value(serde_json::Value::Object(s.manifest.clone()))
        .map_err(|e| PropelError::Internal(format!("the daemon's snapshot: {e}")))?;
    if o.quiet {
        return writeln!(out, "{}", m.id).map_err(PropelError::internal);
    }
    for line in summary(&m, s.cached, lock_written.as_deref(), o.verbose > 0) {
        writeln!(out, "{line}").map_err(PropelError::internal)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
