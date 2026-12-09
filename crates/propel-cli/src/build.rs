//! `propel build` (spec §5.4), run in-process: Linux, root and the installed runtime assets.
//! Until the daemon (M4) runs builds, this is the whole pipeline.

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

/// `propel.lock` with the recipe directory's owner, so a `sudo propel build` leaves a lock the
/// user can commit and edit.
pub fn write_lock(path: &Path, lock: &Lock) -> Result<()> {
    propel_core::fsx::write_atomic(path, lock.to_toml().as_bytes(), 0o644)?;
    let dir = propel_core::fsx::parent_dir(path);
    if let Ok(md) = std::fs::metadata(dir) {
        use std::os::unix::fs::MetadataExt;
        if md.uid() != 0 {
            std::os::unix::fs::chown(path, Some(md.uid()), Some(md.gid()))
                .map_err(|e| PropelError::io("chown", path, e))?;
        }
    }
    Ok(())
}

pub fn load(a: &BuildArgs) -> Result<Loaded> {
    let path = crate::recipe_path(&a.recipe_arg());
    let recipe = crate::check_recipe(&path, a.name.as_deref())?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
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

/// Human summary of a build.
pub fn summary(m: &Manifest, cached: bool, lock_written: Option<&Path>) -> Vec<String> {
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
    let hot = mem
        .tiers
        .hot
        .as_ref()
        .map_or("none".to_owned(), |h| format!("{} {}", h.kind, h.path));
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
    let opts = propel_core::build::BuildOptions {
        name: a.name.clone(),
        store: match a.store {
            StoreArg::Disk => propel_proto::api::Store::Disk,
            StoreArg::Memory => propel_proto::api::Store::Memory,
        },
        force: a.force,
        locked: a.locked,
        max_age_s: a.max_age.map(|d| d.as_secs()),
    };
    let built = run(ctx, &loaded, &opts, o, err)?;
    let lock_written = (built.lock_changed || loaded.lock.is_none()).then(|| loaded.lock_path.clone());
    if let Some(p) = &lock_written {
        write_lock(p, &built.lock)?;
    }
    if o.json {
        let host = crate::snapshots::host_facts(ctx);
        let mut s = crate::snapshots::api_view(&built.manifest, host.as_ref());
        s.cached = built.cached;
        return emit_json(out, &s);
    }
    if !o.quiet {
        for l in summary(&built.manifest, built.cached, lock_written.as_deref()) {
            writeln!(out, "{l}").map_err(PropelError::internal)?;
        }
    } else {
        writeln!(out, "{}", built.manifest.id).map_err(PropelError::internal)?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run(
    _: &Ctx,
    _: &Loaded,
    _: &propel_core::build::BuildOptions,
    _: Out,
    _: &mut dyn Write,
) -> Result<propel_core::build::Built> {
    Err(PropelError::EnvUnsupported {
        message: "`propel build` boots Firecracker microVMs, which needs Linux with KVM".into(),
        remedy: Some("on macOS the Lima bridge (`propel vm`) arrives in M5".into()),
    })
}

#[cfg(target_os = "linux")]
fn run(
    ctx: &Ctx,
    l: &Loaded,
    opts: &propel_core::build::BuildOptions,
    o: Out,
    err: &mut dyn Write,
) -> Result<propel_core::build::Built> {
    use propel_core::build::{BuildInput, Builder, E2fs};
    use propel_core::resolve::{Endpoints, Resolver};
    use propel_core::snapshots::hot::SystemHot;

    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "`propel build` needs root until the daemon (M4) runs builds".into(),
            remedy: Some("sudo -E propel build".into()),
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
    b.build(
        BuildInput {
            recipe: &l.recipe,
            dir: &l.dir,
            origin: Some(&l.origin),
            lock: l.lock.as_ref(),
        },
        opts,
        &mut |phase, msg| {
            if !o.quiet {
                let phase = serde_json::to_value(phase).ok();
                let phase = phase.as_ref().and_then(|p| p.as_str()).unwrap_or("?");
                let _ = writeln!(err, "[{phase}] {msg}");
            }
        },
    )
}

#[cfg(test)]
mod tests;
