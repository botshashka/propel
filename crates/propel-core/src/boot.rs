//! Cold boot of a server image: the M2 `propel debug boot` path, and the bake and boot steps of
//! `build` (spec §5.4).
//!
//! The portable half — image sizing, the `mke2fs` call, the JVM arguments, `Done (` detection,
//! log tails and failure classification — is here and unit-tested. [`linux`] runs a real boot:
//! slot → forwarder (starting) → cgroup → `fc-spawner` → API calls → control hello → ready
//! (`Done (` + a real SLP) → forwarder live. It needs KVM and root, so `kvm-it.yml` covers it.

use crate::PropelError;
use crate::console::strip_ansi;
use propel_proto::guest::{GuestMode, LAUNCH_PATH, LaunchConfig};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Paper's ready line: `Done (12.345s)! For help, type "help"`.
pub const DONE_MARKER: &str = "Done (";
/// A bake's server drive: tree + 2 GiB for Paperclip's patch output and the first world (§5.4).
pub const BAKE_HEADROOM_MIB: u64 = 2048;
/// A run boot's server drive is read-only (writes go to the tmpfs overlay): tree + slack.
pub const RUN_HEADROOM_MIB: u64 = 64;
pub const INSTANCES_DIR: &str = "/run/propel/instances";
pub const SLOT_LOCK_DIR: &str = "/run/propel/slots";
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(300);
/// Lines of `fc.log`, `serial.log` and the Paper log kept for a failure report (§3.2).
pub const TAIL_LINES: usize = 200;
pub const SERVER_LABEL: &str = "propel-server";

/// Propel's fixed JVM flags (§4.2), then the recipe's.
pub fn java_args(heap_mib: u32, extra: &[String]) -> Vec<String> {
    let mut v = vec![
        format!("-Xms{heap_mib}M"),
        format!("-Xmx{heap_mib}M"),
        "-XX:+UseG1GC".to_owned(),
        "-javaagent:/opt/propel/propel-guard-agent.jar".to_owned(),
        "-Dsun.net.inetaddr.ttl=0".to_owned(),
        "-Djava.security.properties=/opt/propel/java.security.override".to_owned(),
    ];
    v.extend(extra.iter().cloned());
    v
}

/// Server image size in MiB for a tree of `tree_bytes`.
pub fn image_mib(tree_bytes: u64, mode: GuestMode) -> u64 {
    let headroom = match mode {
        GuestMode::Bake => BAKE_HEADROOM_MIB,
        GuestMode::Run => RUN_HEADROOM_MIB,
    };
    tree_bytes.div_ceil(1 << 20) + headroom
}

/// `mke2fs` packing `dir` into `img` (root-owned, no reserved blocks).
pub fn mke2fs_args(dir: &Path, img: &Path, size_mib: u64) -> Vec<String> {
    let mut v: Vec<String> = [
        "-q",
        "-F",
        "-t",
        "ext4",
        "-L",
        SERVER_LABEL,
        "-m",
        "0",
        "-E",
        "root_owner=0:0",
        "-d",
    ]
    .map(str::to_owned)
    .to_vec();
    v.extend([
        dir.display().to_string(),
        img.display().to_string(),
        format!("{size_mib}M"),
    ]);
    v
}

fn run_tool(bin: &Path, args: &[String], ok: &[i32]) -> crate::Result<i32> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| PropelError::io("run", bin, e))?;
    let code = out.status.code().unwrap_or(-1);
    if ok.contains(&code) {
        Ok(code)
    } else {
        Err(PropelError::Internal(format!(
            "{} {} failed ({}): {}",
            bin.display(),
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

fn find_tool(name: &str) -> crate::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| PropelError::EnvUnsupported {
            message: format!("{name} not found"),
            remedy: Some("install e2fsprogs (`sudo apt-get install e2fsprogs`)".into()),
        })
}

/// Checks a server directory before it becomes an image: the jar exists and the EULA is
/// accepted (Paper exits at once otherwise, which would look like a boot failure).
pub fn check_server_dir(dir: &Path, launch: &LaunchConfig) -> crate::Result<()> {
    let jar = dir.join(&launch.java.jar);
    if !jar.is_file() {
        return Err(PropelError::InvalidArgument(format!(
            "{} is missing",
            jar.display()
        )));
    }
    let eula = std::fs::read_to_string(dir.join("eula.txt")).unwrap_or_default();
    if !eula.lines().any(|l| l.trim() == "eula=true") {
        return Err(PropelError::InvalidArgument(format!(
            "{} must contain `eula=true` (https://aka.ms/MinecraftEULA)",
            dir.join("eula.txt").display()
        )));
    }
    Ok(())
}

/// Copies `src` into the empty `staging` dir (`cp -a`, so symlinks and modes survive) and adds
/// `.propel/launch.json`.
pub fn stage_server(src: &Path, staging: &Path, launch: &LaunchConfig) -> crate::Result<()> {
    std::fs::create_dir_all(staging).map_err(|e| PropelError::io("create", staging, e))?;
    let from = format!("{}/.", src.display());
    run_tool(
        Path::new("cp"),
        &["-a".into(), from, staging.display().to_string()],
        &[0],
    )?;
    let path = staging.join(LAUNCH_PATH);
    let dir = path.parent().expect("LAUNCH_PATH has a parent");
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    crate::fsx::write_atomic(&path, &launch.to_json(), 0o644)
}

/// Builds the server drive for `mode` from a server directory; returns its size in MiB. The
/// staging copy lives next to `img` and is removed afterwards.
pub fn build_server_image(
    src: &Path,
    img: &Path,
    mode: GuestMode,
    launch: &LaunchConfig,
) -> crate::Result<u64> {
    launch
        .validate()
        .map_err(|e| PropelError::InvalidArgument(e.to_string()))?;
    check_server_dir(src, launch)?;
    let mke2fs = find_tool("mke2fs")?;
    let staging = img.with_extension("staging");
    let _ = std::fs::remove_dir_all(&staging);
    let r = (|| {
        stage_server(src, &staging, launch)?;
        let size = image_mib(crate::assets::rootfs::tree_bytes(&staging)?, mode);
        run_tool(&mke2fs, &mke2fs_args(&staging, img, size), &[0])?;
        Ok(size)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    r
}

/// `e2fsck -fy` after a bake: 0 (clean) or 1 (fixed) pass, anything else fails.
pub fn fsck(img: &Path) -> crate::Result<i32> {
    let bin = find_tool("e2fsck")?;
    run_tool(&bin, &["-fy".into(), img.display().to_string()], &[0, 1])
}

/// Paper's startup time from its `Done (` line (ANSI stripped), in seconds.
pub fn done_secs(line: &str) -> Option<f64> {
    let plain = strip_ansi(line);
    let rest = &plain[plain.find(DONE_MARKER)? + DONE_MARKER.len()..];
    let (num, tail) = rest.split_once(')')?;
    if !tail.starts_with('!') {
        return None;
    }
    num.strip_suffix('s')?.parse().ok()
}

/// The last `n` lines of a file (lossy UTF-8; missing file → empty).
pub fn tail(path: &Path, n: usize) -> Vec<String> {
    let text = std::fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| (*l).to_owned())
        .collect()
}

/// A boot failure with the Firecracker and serial logs' tails; `KVM_EXIT_FAIL_ENTRY` (runner
/// images #15441) is the retryable `infra_kvm_entry_failed`.
pub fn boot_failure(message: String, dir: &Path, paper_tail: &[String]) -> PropelError {
    let fc = tail(&dir.join(crate::fc::config::FC_LOG), TAIL_LINES);
    if fc.iter().any(|l| l.contains("KVM_EXIT_FAIL_ENTRY")) {
        return PropelError::InfraKvmEntryFailed {
            message: format!("{message}: Firecracker reported KVM_EXIT_FAIL_ENTRY"),
        };
    }
    let mut log_tail: Vec<String> = fc.into_iter().map(|l| format!("fc: {l}")).collect();
    log_tail.extend(
        tail(&dir.join(crate::fc::config::SERIAL_LOG), 40)
            .into_iter()
            .map(|l| format!("serial: {l}")),
    );
    log_tail.extend(paper_tail.iter().map(|l| format!("paper: {}", strip_ansi(l))));
    PropelError::BootFailed { message, log_tail }
}

/// A unique id for a debug boot: `dbg-<pid>-<unix ms>`.
pub fn debug_instance_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("dbg-{}-{ms}", std::process::id())
}

/// The instance directory to talk to: `explicit`, else the only one under `root`.
pub fn find_instance_dir(root: &Path, explicit: Option<&Path>) -> crate::Result<PathBuf> {
    if let Some(p) = explicit {
        return if p.join(crate::fc::config::VSOCK_UDS).exists() {
            Ok(p.to_path_buf())
        } else {
            Err(PropelError::NotFound {
                kind: "instance".into(),
                id: format!("{} (no {})", p.display(), crate::fc::config::VSOCK_UDS),
            })
        };
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.join(crate::fc::config::VSOCK_UDS).exists())
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    match dirs.len() {
        1 => Ok(dirs.remove(0)),
        0 => Err(PropelError::NotFound {
            kind: "instance".into(),
            id: format!("any running instance under {}", root.display()),
        }),
        n => Err(PropelError::InvalidArgument(format!(
            "{n} instances under {}: pass --instance DIR",
            root.display()
        ))),
    }
}

/// Timings of a cold boot, in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Timings {
    /// Slot, forwarder and cgroup setup.
    pub prepare_ms: f64,
    /// Fork → the API socket accepts.
    pub spawn_ms: f64,
    /// Every configuration call.
    pub configure_ms: f64,
    pub instance_start_ms: f64,
    /// `InstanceStart` → the control channel's `hello`.
    pub guest_hello_ms: f64,
    /// `InstanceStart` → the `Done (` line.
    pub done_ms: Option<f64>,
    /// `InstanceStart` → the first good SLP on the direct address.
    pub slp_ms: Option<f64>,
    /// Fork → ready: the cold boot time.
    pub boot_ms: f64,
    pub total_ms: f64,
}

pub fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e6).round() / 1e3
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Routes SIGINT and SIGTERM to [`stop_requested`] (the handler only sets a flag), so a held
/// boot or a log follow ends cleanly.
pub fn install_stop_signals() {
    // SAFETY: a plain sigaction with an async-signal-safe handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_stop as *const () as usize;
        libc::sigemptyset(&raw mut sa.sa_mask);
        libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
    }
}

pub fn stop_requested() -> bool {
    STOP.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(test)]
mod tests;
