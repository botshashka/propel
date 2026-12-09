//! `propel debug …` (hidden): the M2 developer tools. `boot` cold-boots a server in a microVM
//! (Linux, root); the rest talk to a running guest through its instance directory's `v.sock`.

use crate::Out;
use crate::cli::{DebugCmd, DebugControlArgs, DebugExecArgs, DebugLogsArgs, DebugStepArgs, InstanceArg};
use crate::ctx::Ctx;
use propel_core::boot;
use propel_core::fc::config::VSOCK_UDS;
use propel_core::vsock::{self, Control};
use propel_core::{PropelError, Result};
use propel_proto::control::Op;
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

pub fn run(ctx: &Ctx, cmd: &DebugCmd, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    match cmd {
        DebugCmd::Boot(a) => boot_cmd(ctx, a, o, out, err),
        DebugCmd::Step(a) => step(a, o, out),
        DebugCmd::Exec(a) => exec(a, o, out, err),
        DebugCmd::Logs(a) => logs(a, out),
        DebugCmd::Control(a) => control(a, out),
    }
}

/// `$PROPEL_INSTANCES_DIR`, else `/run/propel/instances`.
pub fn instances_root() -> PathBuf {
    std::env::var_os("PROPEL_INSTANCES_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(boot::INSTANCES_DIR), PathBuf::from)
}

fn uds(a: &InstanceArg) -> Result<PathBuf> {
    Ok(boot::find_instance_dir(&instances_root(), a.instance.as_deref())?.join(VSOCK_UDS))
}

fn dur(d: propel_core::duration::HumanDuration) -> Duration {
    Duration::from_millis(d.as_millis().max(1))
}

fn line(out: &mut dyn Write, s: impl AsRef<str>) -> Result<()> {
    writeln!(out, "{}", s.as_ref()).map_err(PropelError::internal)
}

fn step(a: &DebugStepArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let offset_ns = a.offset.as_millis().saturating_mul(1_000_000);
    let r = vsock::step_clock(&uds(&a.instance)?, offset_ns, !a.no_inject, dur(a.timeout))?;
    if r.last.rc != 0 {
        return Err(PropelError::StepFailed {
            message: format!("clock_settime failed in the guest (errno {})", r.last.rc),
        });
    }
    let moved_ns = r.last.rt_after - r.first.rt_before;
    if o.json {
        return crate::emit_json(
            out,
            &json!({
                "rc": r.last.rc,
                "steps": r.steps,
                "offset_ms": a.offset.as_millis(),
                "target_ns": r.target_ns,
                "guest_wall_delta_ms": r.guest_wall_delta_ns as f64 / 1e6,
                "guest_wall_moved_ms": moved_ns as f64 / 1e6,
                "rng_injected": r.rng_injected,
                "inject_err": r.first.inject_err,
                "rt_before": r.first.rt_before,
                "rt_after": r.last.rt_after,
                "mono_before": r.first.mono_before,
                "mono_after": r.last.mono_after,
                "rng_changed": r.first.ur0 != r.last.ur1,
            }),
        );
    }
    line(
        out,
        format!(
            "READY rc={} steps={} offset={} guest wall moved {:.3} s, {:+.3} ms from target, {} entropy bytes injected",
            r.last.rc,
            r.steps,
            a.offset,
            moved_ns as f64 / 1e9,
            r.guest_wall_delta_ns as f64 / 1e6,
            r.rng_injected
        ),
    )
}

fn exec(a: &DebugExecArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let uds = uds(&a.instance)?;
    if a.shell {
        let r = vsock::shell_exec(&uds, &a.argv, dur(a.timeout))?;
        if o.json {
            crate::emit_json(out, &r)?;
        } else {
            write!(out, "{}", r.stdout).map_err(PropelError::internal)?;
            write!(err, "{}", r.stderr).map_err(PropelError::internal)?;
        }
        if r.status != 0 {
            return Err(PropelError::Internal(format!(
                "`{}` exited with status {}",
                a.argv.join(" "),
                r.status
            )));
        }
        return Ok(());
    }
    let expect = a
        .expect
        .as_deref()
        .map(regex::Regex::new)
        .transpose()
        .map_err(|e| PropelError::InvalidArgument(format!("--expect: {e}")))?;
    let line_text = a.line.as_deref().expect("clap requires a line without --shell");
    let r = vsock::console_exec(&uds, line_text, expect.as_ref(), dur(a.idle), dur(a.timeout))?;
    if o.json {
        return crate::emit_json(out, &r);
    }
    for l in &r.lines {
        line(out, propel_core::console::strip_ansi(l))?;
    }
    Ok(())
}

fn logs(a: &DebugLogsArgs, out: &mut dyn Write) -> Result<()> {
    let (mut c, _) = Control::connect(&uds(&a.instance)?, Duration::from_secs(10))?;
    if a.follow {
        boot::install_stop_signals();
        let mut failed = None;
        c.follow(
            a.from,
            || (!boot::stop_requested()).then_some(Duration::from_millis(250)),
            |l| match writeln!(out, "{}", l.text).and_then(|()| out.flush()) {
                Ok(()) => true,
                Err(e) => {
                    failed = Some(e);
                    false
                }
            },
        )?;
        return failed.map_or(Ok(()), |e| Err(PropelError::internal(e)));
    }
    let mut from = a.from;
    loop {
        let r = c.logs(from, 128 << 10, Duration::from_secs(10))?;
        for l in &r.lines {
            line(out, &l.text)?;
        }
        if r.lines.is_empty() || r.next <= from {
            return Ok(());
        }
        from = r.next;
    }
}

fn control(a: &DebugControlArgs, out: &mut dyn Write) -> Result<()> {
    let op: Op = serde_json::from_str(&a.request).map_err(|e| {
        PropelError::InvalidArgument(format!("{:?} is not a control request: {e}", a.request))
    })?;
    if op.is_stream() {
        return Err(PropelError::InvalidArgument(
            "logs.follow streams: use `propel debug logs --follow`".into(),
        ));
    }
    let (mut c, _) = Control::connect(&uds(&a.instance)?, dur(a.timeout))?;
    let v: Value = c.call(op, dur(a.timeout))?;
    crate::emit_json(out, &v)
}

#[cfg(not(target_os = "linux"))]
fn boot_cmd(
    _: &Ctx,
    _: &crate::cli::DebugBootArgs,
    _: Out,
    _: &mut dyn Write,
    _: &mut dyn Write,
) -> Result<()> {
    Err(PropelError::EnvUnsupported {
        message: "`propel debug boot` runs Firecracker, which needs Linux with KVM".into(),
        remedy: Some("run it on a Linux host (the macOS bridge arrives in M5)".into()),
    })
}

#[cfg(target_os = "linux")]
fn boot_cmd(
    ctx: &Ctx,
    a: &crate::cli::DebugBootArgs,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    use crate::cli::EgressArg;
    use propel_core::assets::AssetStore;
    use propel_core::assets::installed::InstalledAssets;
    use propel_core::boot::linux::{BootSpec, Instance};
    use propel_core::net::slots::{Egress, SlotNet};
    use propel_proto::guest::{BAKE_DNS, GuestMode, LaunchConfig, LaunchEgress, LaunchNetwork};

    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "`propel debug boot` needs root (netns slots, iptables, setns)".into(),
            remedy: Some("run it with sudo".into()),
        });
    }
    let store = AssetStore::new(&ctx.propel_home);
    let assets = InstalledAssets::read(&store).ok_or_else(|| PropelError::EnvUnsupported {
        message: format!("no runtime assets under {}", store.runtime.display()),
        remedy: Some("sudo propel setup".into()),
    })?;
    let mode = if a.bake { GuestMode::Bake } else { GuestMode::Run };
    // A bake always has egress (Paperclip downloads the vanilla jar); `--egress` is then the
    // run egress recorded in the image's launch config.
    let egress = match (mode, a.egress) {
        (GuestMode::Bake, _) | (_, EgressArg::Nat) => Egress::Nat,
        (GuestMode::Run, EgressArg::None) => Egress::None,
    };
    let progress = |err: &mut dyn Write, s: String| {
        if !o.quiet {
            let _ = writeln!(err, "{s}");
        }
    };
    if a.bake && a.server.is_dir() && a.image.is_none() {
        return Err(PropelError::InvalidArgument(
            "--bake of a directory needs --image OUT (the baked image)".into(),
        ));
    }
    let id = boot::debug_instance_id();
    let root = instances_root();
    let dir = root.join(&id);
    std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
    let result = (|| {
        let image = if a.server.is_dir() {
            let mut launch = LaunchConfig::new(boot::java_args(
                a.heap_mib.unwrap_or(a.memory_mib / 2),
                &a.java_args,
            ));
            launch.debug_exec = true;
            launch.network = match a.egress {
                EgressArg::None => LaunchNetwork::default(),
                EgressArg::Nat => LaunchNetwork {
                    egress: LaunchEgress::Nat,
                    dns: if a.dns.is_empty() {
                        BAKE_DNS.to_vec()
                    } else {
                        a.dns.clone()
                    },
                },
            };
            let img = a.image.clone().unwrap_or_else(|| dir.join("server.ext4"));
            progress(
                err,
                format!("Building {} from {}", img.display(), a.server.display()),
            );
            let mib = boot::build_server_image(&a.server, &img, mode, &launch)?;
            progress(err, format!("  {mib} MiB ext4"));
            img
        } else if a.server.is_file() {
            if a.heap_mib.is_some() || !a.java_args.is_empty() || !a.dns.is_empty() || a.image.is_some() {
                return Err(PropelError::InvalidArgument(
                    "--heap-mib, --java-arg, --dns and --image apply to a server directory; an image carries its launch config".into(),
                ));
            }
            a.server.clone()
        } else {
            return Err(PropelError::NotFound {
                kind: "server".into(),
                id: a.server.display().to_string(),
            });
        };
        let spec = BootSpec {
            firecracker: assets.firecracker.path.clone(),
            kernel: assets.kernel.path.clone(),
            rootfs: assets.rootfs.path.clone(),
            server_image: std::path::absolute(&image).map_err(|e| PropelError::io("resolve", &image, e))?,
            mode,
            vcpus: a.vcpus,
            mem_mib: a.memory_mib,
            net: SlotNet::default(),
            slot: a.slot,
            egress,
            extra_ports: a.ports.clone(),
            instances_dir: root.clone(),
            id: id.clone(),
            cgroup: !a.no_cgroup,
            ready_timeout: dur(a.timeout),
        };
        progress(err, format!("Booting {id} ({mode:?}) in slot {} …", a.slot));
        boot::install_stop_signals();
        let mut inst = Instance::boot(&spec)?;
        inst.keep_dir(a.keep);
        let b = inst.booted.clone();
        progress(
            err,
            format!(
                "Ready in {:.0} ms (Paper Done {:.3} s): direct {}{}",
                b.timings_ms.boot_ms,
                b.paper_done_secs.unwrap_or(0.0),
                b.direct,
                b.host.map(|h| format!(", host {h}")).unwrap_or_default()
            ),
        );
        if mode == GuestMode::Bake {
            let exit_code = inst.finish_bake(dur(a.timeout))?;
            let fsck = boot::fsck(&image)?;
            let report = json!({ "booted": b, "bake": { "image": image, "paper_exit_code": exit_code, "fsck": fsck } });
            return if o.json {
                crate::emit_json(out, &report)
            } else {
                line(
                    out,
                    format!(
                        "Baked {} (Paper exit {exit_code}, e2fsck {fsck})",
                        image.display()
                    ),
                )
            };
        }
        if o.json {
            crate::emit_json(out, &b)?;
        } else {
            line(out, format!("{}  {}", b.id, b.dir.display()))?;
        }
        out.flush().map_err(PropelError::internal)?;
        if a.exit_when_ready {
            return Ok(());
        }
        loop {
            if boot::stop_requested() {
                progress(err, "Stopping".into());
                return Ok(());
            }
            if let Some(st) = inst.exited() {
                return Err(inst.crashed(st));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })();
    if !a.keep {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

#[cfg(test)]
mod tests;
