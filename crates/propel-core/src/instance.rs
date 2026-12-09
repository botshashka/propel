//! Running instances (spec §3.2, §6.4): what a restored VM records about itself, how a spawn
//! hands its work to the process that holds the VM, and the capacity each instance reserves.
//!
//! Until the daemon exists (M4), every instance is held by its own detached **holder** process
//! (`propel debug hold`, started by `propel spawn` in a new session): it restores the VM, serves
//! its UFFD faults and slot forwarder, and releases everything when `propel kill` signals it or
//! the VM exits. Firecracker is forked on the holder's `fc-spawner` thread, so killing the holder
//! — even with SIGKILL — leaves no VM behind (PDEATHSIG).
//!
//! An instance directory `/run/propel/instances/ins_<ULID>/` holds:
//!
//! ```text
//! spawn.json     what the holder restores (written by `propel spawn` before it starts)
//! state.json     the instance record ([`Record`]), rewritten atomically on every change
//! holder.lock    flock held by the holder for its whole life: held = the instance is live
//! reserved.json  the capacity it holds (hugepages or RAM) and its Firecracker pid
//! api.sock v.sock uffd.sock fc.log serial.log holder.log
//! ```
//!
//! **Capacity (spec §3.3, T5: worst case, no overcommit).** Firecracker maps a hugetlbfs hot file
//! `MAP_PRIVATE | MAP_NORESERVE` (v1.18 `vstate/memory.rs`), so the kernel reserves nothing for a
//! restored guest and a copy-on-write fault with an empty pool kills the VM ([A] f4). Propel
//! therefore promises every instance `ceil(mem_mib / 2)` pages up front and keeps them usable:
//! a new instance is admitted only when the pool holds its promise plus what every live
//! instance hasn't consumed yet ([`outstanding`]). Consumption is read precisely — the anonymous
//! (copy-on-write) hugepages of Firecracker's hugetlb mapping from `/proc/<pid>/numa_maps` — and
//! counts as nothing when unreadable, which only ever over-reserves. `uffd-4k` and `file-4k`
//! guests promise `mem_mib` of RAM the same way, checked against `MemAvailable`.

use crate::{PropelError, Result};
use propel_proto::api::{Instance, InstanceState, MemoryBacking};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const ID_PREFIX: &str = "ins_";
pub const SPAWN_SPEC: &str = "spawn.json";
pub const RECORD: &str = "state.json";
pub const HOLDER_LOCK: &str = "holder.lock";
pub const RESERVED: &str = "reserved.json";
pub const HOLDER_LOG: &str = "holder.log";
/// RAM kept free beyond every 4 KiB guest's promise.
pub const RAM_HEADROOM_MIB: u64 = 512;

/// A new instance id: `ins_<ULID>`.
pub fn instance_id() -> String {
    format!(
        "{ID_PREFIX}{}",
        crate::store::ulid_at(crate::store::now_ms(), crate::store::random_bytes())
    )
}

pub fn is_instance_id(s: &str) -> bool {
    s.strip_prefix(ID_PREFIX)
        .is_some_and(|u| u.len() == 26 && u.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The memory a holder restores from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum MemSource {
    /// Firecracker maps the hot file (`File` backend): hugetlb-2m (hugetlbfs) or file-4k (tmpfs).
    File { path: PathBuf },
    /// Firecracker's `Uffd` backend; Propel serves faults from the hot file.
    Uffd { path: PathBuf },
}

impl MemSource {
    pub fn path(&self) -> &Path {
        match self {
            MemSource::File { path } | MemSource::Uffd { path } => path,
        }
    }
}

/// What `propel spawn` asks a holder to restore (`spawn.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnSpec {
    pub id: String,
    pub name: Option<String>,
    pub snapshot: String,
    pub snapshot_name: Option<String>,
    pub firecracker: PathBuf,
    pub vmstate: PathBuf,
    pub mem: MemSource,
    pub memory_backing: MemoryBacking,
    pub mem_mib: u32,
    /// Guest ports in host-port order: the game port first, then the recipe's extra ports.
    pub ports: Vec<u16>,
    pub egress: propel_proto::guest::LaunchEgress,
    /// A specific slot (`reset` keeps the address), else the first free one.
    pub slot: Option<u16>,
    pub clock_offset_ms: i64,
    pub inject_entropy: bool,
    /// Report once ready (`true`) or right after the clock step.
    pub wait_ready: bool,
    pub timeout_ms: u64,
    /// When `propel spawn` started (Unix ns): `api_to_ready` counts from here.
    pub started_unix_ns: i64,
    /// `propel spawn` rehydrated the hot tier first (ms).
    pub warm_ms: Option<f64>,
    /// The Paper log offset at the snapshot point.
    pub log_offset: Option<u64>,
    /// The store's run dir (`/run/propel`): the hot-tier lock and the pool record live there.
    pub run_dir: PathBuf,
    pub cgroup: bool,
}

/// The instance record (`state.json`): the API object plus what the holder needs to be found,
/// signalled and reset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub instance: Instance,
    pub holder_pid: u32,
    pub snapshot_name: Option<String>,
    pub clock_offset_ms: i64,
    pub inject_entropy: bool,
}

/// One instance directory, as found.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub id: String,
    pub dir: PathBuf,
    /// `None` before the holder wrote its first record (or when it is unreadable).
    pub record: Option<Record>,
    /// The holder still runs (its lock is held).
    pub live: bool,
}

impl Listed {
    /// The state to report: a record whose holder died without saying so is `crashed`.
    pub fn state(&self) -> InstanceState {
        match (&self.record, self.live) {
            (Some(r), true) => r.instance.state,
            (Some(r), false)
                if matches!(r.instance.state, InstanceState::Failed | InstanceState::Crashed) =>
            {
                r.instance.state
            }
            (None, true) => InstanceState::Starting,
            _ => InstanceState::Crashed,
        }
    }

    pub fn name(&self) -> Option<&str> {
        self.record.as_ref()?.instance.name.as_deref()
    }

    pub fn snapshot(&self) -> Option<&str> {
        self.record.as_ref().map(|r| r.instance.snapshot.as_str())
    }

    /// The API view with the reported state.
    pub fn view(&self) -> Option<Instance> {
        let mut i = self.record.as_ref()?.instance.clone();
        i.state = self.state();
        Some(i)
    }
}

/// Reads `dir/state.json`.
pub fn read_record(dir: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(dir.join(RECORD)).ok()?).ok()
}

/// Every instance directory under `root`, oldest first (ids are ULIDs); `live` from `is_live`.
pub fn list(root: &Path, is_live: &dyn Fn(&Path) -> bool) -> Vec<Listed> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut v: Vec<Listed> = rd
        .flatten()
        .filter_map(|e| {
            let id = e.file_name().into_string().ok().filter(|n| is_instance_id(n))?;
            let dir = e.path();
            Some(Listed {
                record: read_record(&dir),
                live: is_live(&dir),
                id,
                dir,
            })
        })
        .collect();
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v
}

/// Whether an instance's holder still runs: it holds `holder.lock` (exclusively) for its whole
/// life. A shared, non-blocking probe never disturbs it.
pub fn lock_held(dir: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::File::open(dir.join(HOLDER_LOCK)) else {
        return false;
    };
    // SAFETY: flock on an fd we own; dropping `f` releases the probe's own shared lock.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

/// Every instance under `root` with its real liveness.
pub fn list_here(root: &Path) -> Vec<Listed> {
    list(root, &lock_held)
}

/// The instances under `root` that restore from snapshot `id` and still hold it: live ones (a
/// UFFD handler or a mapping reads its memory; `reset` restores it again).
pub fn dependents(root: &Path, snapshot_id: &str) -> Vec<String> {
    list_here(root)
        .into_iter()
        .filter(|l| l.live && l.snapshot() == Some(snapshot_id))
        .map(|l| l.id)
        .collect()
}

/// Resolves an instance argument (spec §5.1): a full id, a unique id prefix (`ins_` plus at
/// least 4), or a name (live instances first).
pub fn find<'a>(all: &'a [Listed], arg: &str) -> Result<&'a Listed> {
    if let Some(l) = all.iter().find(|l| l.id == arg) {
        return Ok(l);
    }
    let upper = arg.to_ascii_uppercase();
    if let Some(p) = upper
        .strip_prefix(&ID_PREFIX.to_ascii_uppercase())
        .filter(|p| p.len() >= 4)
    {
        let hits: Vec<&Listed> = all
            .iter()
            .filter(|l| l.id[ID_PREFIX.len()..].starts_with(p))
            .collect();
        match hits.as_slice() {
            [l] => return Ok(l),
            [] => {}
            many => {
                return Err(PropelError::InvalidArgument(format!(
                    "{arg:?} matches {} instances ({}); give more of the id",
                    many.len(),
                    many.iter().map(|l| l.id.as_str()).collect::<Vec<_>>().join(", ")
                )));
            }
        }
    }
    let mut named: Vec<&Listed> = all.iter().filter(|l| l.name() == Some(arg)).collect();
    named.sort_by_key(|l| (!l.live, std::cmp::Reverse(l.id.clone())));
    named.first().copied().ok_or_else(|| PropelError::NotFound {
        kind: "instance".into(),
        id: arg.to_owned(),
    })
}

/// What an instance holds against the host's capacity (`reserved.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "resource")]
pub enum Reservation {
    /// 2 MiB pages, for a guest's copy-on-write of a hugetlbfs hot file.
    Hugepages { pages: u64, fc_pid: Option<u32> },
    /// Bytes of RAM, for a 4 KiB guest's anonymous (UFFD) or copy-on-write (file-4k) memory.
    Ram { bytes: u64, fc_pid: Option<u32> },
}

impl Reservation {
    pub fn for_backing(b: MemoryBacking, mem_mib: u32) -> Reservation {
        match b {
            MemoryBacking::Hugetlb2m => Reservation::Hugepages {
                pages: crate::backing::pages_for(mem_mib.into()),
                fc_pid: None,
            },
            MemoryBacking::Uffd4k | MemoryBacking::File4k => Reservation::Ram {
                bytes: u64::from(mem_mib) << 20,
                fc_pid: None,
            },
        }
    }

    pub fn with_pid(self, pid: u32) -> Reservation {
        match self {
            Reservation::Hugepages { pages, .. } => Reservation::Hugepages {
                pages,
                fc_pid: Some(pid),
            },
            Reservation::Ram { bytes, .. } => Reservation::Ram {
                bytes,
                fc_pid: Some(pid),
            },
        }
    }
}

/// Copy-on-write 2 MiB pages of a process's hugetlb mappings: the `anon=` counts of the `huge`
/// lines of its `/proc/<pid>/numa_maps` (in pages: hugetlb entries count one per huge page).
/// A private hugetlbfs mapping's page is anonymous exactly when the guest wrote it.
pub fn hugetlb_anon_pages(numa_maps: &str) -> u64 {
    numa_maps
        .lines()
        .filter(|l| l.split_whitespace().any(|w| w == "huge") && l.contains("kernelpagesize_kB=2048"))
        .filter_map(|l| {
            l.split_whitespace()
                .find_map(|w| w.strip_prefix("anon="))
                .and_then(|n| n.parse::<u64>().ok())
        })
        .sum()
}

/// `Anonymous` bytes from `/proc/<pid>/smaps_rollup`.
pub fn anon_bytes(smaps_rollup: &str) -> u64 {
    smaps_rollup
        .lines()
        .find_map(|l| l.strip_prefix("Anonymous:"))
        .and_then(|v| v.trim().strip_suffix("kB"))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(0, |kb| kb << 10)
}

/// What live instances were promised and haven't consumed, per resource: `(hugepages, ram
/// bytes)`. `consumed` reads a reservation's consumption so far (0 when unknown).
pub fn outstanding(live: &[Reservation], consumed: &dyn Fn(&Reservation) -> u64) -> (u64, u64) {
    live.iter().fold((0, 0), |(p, b), r| {
        let used = consumed(r);
        match r {
            Reservation::Hugepages { pages, .. } => (p + pages.saturating_sub(used), b),
            Reservation::Ram { bytes, .. } => (p, b + bytes.saturating_sub(used)),
        }
    })
}

/// Whether RAM admits a new 4 KiB guest of `bytes`: `MemAvailable` must cover it, every live
/// guest's unconsumed promise and the headroom.
pub fn ram_admits(mem_available: u64, outstanding: u64, bytes: u64) -> Result<()> {
    let need = bytes + outstanding + (RAM_HEADROOM_MIB << 20);
    if mem_available >= need {
        return Ok(());
    }
    Err(PropelError::CapacityExhausted {
        resource:
            "RAM for a 4 KiB guest (its whole memory, plus every live guest's unconsumed share and headroom)"
                .into(),
        need: need >> 20,
        available: mem_available >> 20,
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    })
}

/// `MemAvailable` from `/proc/meminfo`, in bytes.
pub fn mem_available(meminfo: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.trim().strip_suffix("kB"))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|kb| kb << 10)
}

/// The holder's report to `propel spawn`, one JSON line on its stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderReport {
    Ok(Box<Instance>),
    Error(propel_proto::ErrorObject),
}

impl HolderReport {
    pub fn into_result(self) -> Result<Instance> {
        match self {
            HolderReport::Ok(i) => Ok(*i),
            HolderReport::Error(o) => Err(PropelError::Reported(o)),
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(test)]
mod tests;
