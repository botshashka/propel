//! `propel build` (spec §5.4), run in-process: Linux, root and the installed runtime assets.

use crate::cli::{BuildArgs, StoreArg};
use crate::{Ctx, Out, emit_json};
use propel_core::lock::{LOCK_FILE, Lock};
use propel_core::manifest::Manifest;
use propel_core::recipe::Recipe;
use propel_core::{PropelError, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The recipe and its lock, as read from disk.
#[derive(Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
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

/// The core options a `propel build` command line asks for.
pub fn options(a: &BuildArgs) -> propel_core::build::BuildOptions {
    propel_core::build::BuildOptions {
        name: a.name.clone(),
        store: match a.store {
            StoreArg::Disk => propel_proto::api::Store::Disk,
            StoreArg::Memory => propel_proto::api::Store::Memory,
        },
        force: a.force,
        locked: a.locked,
        max_age_s: a.max_age.map(|d| d.as_secs()),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// The same build as a command line to run under `sudo` (sudo-rs ignores `-E`, so nothing
/// relies on the environment).
pub fn sudo_command(a: &BuildArgs) -> String {
    let quote = |s: &str| {
        if !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "/._-:=@+".contains(c))
        {
            s.to_owned()
        } else {
            format!("'{}'", s.replace('\'', r"'\''"))
        }
    };
    let mut v = vec!["sudo propel build".to_owned()];
    if let Some(r) = a.recipe.as_ref().or(a.recipe_flag.as_ref()) {
        v.push(quote(&r.display().to_string()));
    }
    if let Some(n) = &a.name {
        v.push(format!("--name {}", quote(n)));
    }
    if a.locked {
        v.push("--locked".into());
    }
    if a.force {
        v.push("--force".into());
    }
    if a.store == StoreArg::Memory {
        v.push("--store memory".into());
    }
    if let Some(d) = a.max_age {
        v.push(format!("--max-age {d}"));
    }
    v.join(" ")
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

pub fn build(ctx: &Ctx, a: &BuildArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let loaded = load(a)?;
    let (built, host) = run(ctx, a, &loaded, &options(a), o, err)?;
    let lock_written = (built.lock_changed || loaded.lock.is_none()).then(|| loaded.lock_path.clone());
    if let Some(p) = &lock_written
        && let Some(w) = write_lock(p, &built.lock)?
    {
        writeln!(err, "warning: {w}").map_err(PropelError::internal)?;
    }
    if o.json {
        let mut s = crate::snapshots::api_view(&built.manifest, Some(&host));
        s.cached = built.cached;
        return emit_json(out, &s);
    }
    if !o.quiet {
        for l in summary(
            &built.manifest,
            built.cached,
            lock_written.as_deref(),
            o.verbose > 0,
        ) {
            writeln!(out, "{l}").map_err(PropelError::internal)?;
        }
    } else {
        writeln!(out, "{}", built.manifest.id).map_err(PropelError::internal)?;
    }
    Ok(())
}

type BuildRun = (propel_core::build::Built, propel_core::eligibility::HostFacts);

#[cfg(not(target_os = "linux"))]
fn run(
    _: &Ctx,
    _: &BuildArgs,
    _: &Loaded,
    _: &propel_core::build::BuildOptions,
    _: Out,
    _: &mut dyn Write,
) -> Result<BuildRun> {
    Err(PropelError::EnvUnsupported {
        message: "`propel build` boots Firecracker microVMs, which needs Linux with KVM".into(),
        remedy: Some("run it on a Linux host with KVM (`propel doctor` checks one)".into()),
    })
}

#[cfg(target_os = "linux")]
fn run(
    ctx: &Ctx,
    a: &BuildArgs,
    l: &Loaded,
    opts: &propel_core::build::BuildOptions,
    o: Out,
    err: &mut dyn Write,
) -> Result<BuildRun> {
    use propel_core::build::{BuildInput, Builder, E2fs};
    use propel_core::resolve::{Endpoints, Resolver};
    use propel_core::snapshots::hot::SystemHot;

    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "`propel build` needs root (it boots microVMs and mounts the hot tier)".into(),
            remedy: Some(sudo_command(a)),
        });
    }
    let assets = crate::snapshots::installed_assets(ctx)?;
    let host = propel_core::hostfp::current(&assets)?;
    let hot_kind = crate::snapshots::hot_kind(ctx)?;
    let store = ctx.store();
    let http = propel_core::assets::download::Http::new(ctx.transport.clone());
    let hv = propel_core::fc::vm::Firecracker {
        firecracker: assets.firecracker.path.clone(),
        kernel: assets.kernel.path.clone(),
        rootfs: assets.rootfs.path.clone(),
        net: propel_core::net::slots::SlotNet::default(),
        instances: ctx.instances_dir.clone(),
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
        host: &host,
        hot_kind,
        hot_env: &hot_env,
    };
    propel_core::boot::install_stop_signals();
    let built = b.build(
        BuildInput {
            recipe: &l.recipe,
            dir: &l.dir,
            origin: Some(&l.origin),
            lock: l.lock.as_ref(),
        },
        opts,
        &mut |phase, msg| {
            if !o.quiet {
                let _ = writeln!(err, "[{}] {msg}", phase.as_str());
            }
        },
    )?;
    Ok((built, host))
}

#[cfg(test)]
mod tests;
