//! Everything a command reads from the machine, injected so CLI tests run in-process against a
//! fake host: the probe, `$PROPEL_HOME`, the system root, the command runner and the HTTP
//! transport.

use propel_core::assets::download::{Transport, UreqTransport};
use propel_core::assets::{AssetProvider, GuestPayload};
use propel_core::macos::MacFacts;
use propel_core::probe::HostFacts;
use propel_core::setup::{RealRunner, Runner, SystemPaths};
use propel_core::{PropelError, Result};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

/// What the host probe returns: Linux facts or macOS requirements.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostSnapshot {
    Linux(Box<HostFacts>),
    Macos(MacFacts),
}

/// `PROPEL_FAKE_PROBE=<file>`: a JSON [`HostSnapshot`] replacing the real probe — the "fake
/// probe" of spec §7.2 IT-12, for exercising refusal paths on hosts that don't have them.
pub const FAKE_PROBE_ENV: &str = "PROPEL_FAKE_PROBE";

pub struct Ctx {
    /// `None`: probe the real host.
    pub fake_probe: Option<HostSnapshot>,
    pub propel_home: PathBuf,
    pub system: SystemPaths,
    pub runner: Box<dyn Runner>,
    pub transport: Arc<dyn Transport>,
    pub is_root: bool,
    /// The binary the systemd unit runs.
    pub exe: PathBuf,
    pub sudo_user: Option<String>,
    /// The guest payload rootfs builds use (the embedded one; tests inject a non-stub init).
    pub payload: fn() -> Result<GuestPayload>,
    /// Replaces the lock's provider (tests).
    pub provider: Option<Box<dyn AssetProvider>>,
    /// Where debug boots keep their instance directories: `$PROPEL_INSTANCES_DIR`, else
    /// `/run/propel/instances`.
    pub instances_dir: PathBuf,
    /// The runtime dir (tmpfs: staging, hot tier, slot locks): `$PROPEL_RUN_DIR`, else
    /// `/run/propel`.
    pub run_dir: PathBuf,
}

impl std::fmt::Debug for Ctx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ctx")
            .field("fake_probe", &self.fake_probe.is_some())
            .field("propel_home", &self.propel_home)
            .field("system", &self.system)
            .field("is_root", &self.is_root)
            .finish_non_exhaustive()
    }
}

/// `$PROPEL_HOME`: `/var/lib/propel` for the Linux daemon (T2), `~/.propel` on macOS. A relative
/// override is made absolute: the path ends up in systemd units and the installed record.
pub fn default_home(env_home: Option<PathBuf>, user_home: Option<PathBuf>) -> PathBuf {
    if let Some(h) = env_home.filter(|h| !h.as_os_str().is_empty()) {
        return std::path::absolute(&h).unwrap_or(h);
    }
    if cfg!(target_os = "macos") {
        user_home.unwrap_or_else(|| PathBuf::from("~")).join(".propel")
    } else {
        PathBuf::from("/var/lib/propel")
    }
}

/// How much a command needs to know about the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDepth {
    /// Facts only (setup).
    Quick,
    /// Plus the root-only hugepage trial, so the backing decision sees the real pool (serve).
    Backing,
    /// Plus the kernel-log scan (doctor).
    Full,
}

impl Ctx {
    /// The real machine (plus the `PROPEL_HOME` / `PROPEL_FAKE_PROBE` overrides).
    pub fn from_env() -> Result<Ctx> {
        let fake_probe = match std::env::var_os(FAKE_PROBE_ENV).filter(|v| !v.is_empty()) {
            Some(p) => Some(load_fake_probe(&PathBuf::from(p))?),
            None => None,
        };
        Ok(Ctx {
            fake_probe,
            propel_home: default_home(
                std::env::var_os("PROPEL_HOME").map(PathBuf::from),
                std::env::var_os("HOME").map(PathBuf::from),
            ),
            system: SystemPaths::default(),
            runner: Box::new(RealRunner),
            transport: Arc::new(UreqTransport::default()),
            is_root: propel_core::is_root(),
            exe: std::env::current_exe()
                .and_then(|p| p.canonicalize())
                .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/propel")),
            sudo_user: std::env::var("SUDO_USER").ok(),
            payload: GuestPayload::embedded,
            provider: None,
            instances_dir: std::env::var_os("PROPEL_INSTANCES_DIR")
                .filter(|v| !v.is_empty())
                .map_or_else(|| PathBuf::from(propel_core::boot::INSTANCES_DIR), PathBuf::from),
            run_dir: std::env::var_os("PROPEL_RUN_DIR")
                .filter(|v| !v.is_empty())
                .map_or_else(|| PathBuf::from(propel_core::store::RUN_DIR), PathBuf::from),
        })
    }

    /// The snapshot store.
    pub fn store(&self) -> propel_core::store::Store {
        propel_core::store::Store::new(&self.propel_home, &self.run_dir)
    }

    pub fn probe(&self, depth: ProbeDepth) -> HostSnapshot {
        if let Some(f) = &self.fake_probe {
            return f.clone();
        }
        real_probe(depth)
    }
}

#[cfg(target_os = "linux")]
fn real_probe(depth: ProbeDepth) -> HostSnapshot {
    use propel_core::probe::{CollectOptions, collect};
    let trial = match depth {
        ProbeDepth::Quick => 0,
        ProbeDepth::Backing | ProbeDepth::Full => propel_core::backing::min_pool_pages(),
    };
    HostSnapshot::Linux(Box::new(collect(CollectOptions {
        hugepage_trial_pages: trial,
        dmesg: depth == ProbeDepth::Full,
    })))
}

#[cfg(not(target_os = "linux"))]
fn real_probe(_depth: ProbeDepth) -> HostSnapshot {
    HostSnapshot::Macos(propel_core::macos::collect())
}

pub fn load_fake_probe(p: &std::path::Path) -> Result<HostSnapshot> {
    let text = std::fs::read(p)
        .map_err(|e| PropelError::InvalidArgument(format!("{FAKE_PROBE_ENV}={}: {e}", p.display())))?;
    serde_json::from_slice(&text)
        .map_err(|e| PropelError::InvalidArgument(format!("{FAKE_PROBE_ENV}={}: {e}", p.display())))
}
