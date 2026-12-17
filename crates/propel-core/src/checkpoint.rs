//! Mid-game checkpoints (`propel-engine snap`, `POST /v1/instances/{id}/checkpoint`): what is
//! decided before a running instance is touched, and the manifest of the snapshot it becomes.
//!
//! A checkpoint applies to an instance without a volume. The daemon admits the new hot tier, the
//! staging copy and any forks first (a shortfall is `capacity_exhausted` before any player is
//! touched), then runs a zero-kick reset's hand-off with a snapshot in the middle: the slot's
//! gate drains, connected players are sent `minecraft:transfer` and their reconnects held, the
//! server is given time to see them leave, the VM is paused, snapshotted and killed (never
//! resumed), the memory goes into the hot tier, the manifest is committed, and a successor is
//! restored from the new snapshot in the same slot. Its `reset` target is the new snapshot.
//!
//! The new snapshot shares everything but its memory and device state with its parent: the
//! same server image and fingerprint (its writes live in the guest's RAM overlay), the parent's
//! `max_age`, and `lineage: {kind: "checkpoint", parent_snapshot, instance, metadata_version}`
//! among the manifest's open fields.

use crate::manifest::{FileDigest, HotKind, HotTier, Lifecycle, Manifest, SnapshotState};
use crate::{PropelError, Result};
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::{CheckpointRequest, MAX_SPAWN_COUNT};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// What an automatic checkpoint name puts between the parent's name and its number.
pub const AUTO_INFIX: &str = "-snap-";
/// The manifest's open field that records where a snapshot came from.
pub const LINEAGE: &str = "lineage";
/// The longest name [`crate::recipe::validate_snapshot_name`] takes.
const NAME_MAX: usize = 63;

/// What is wrong with a checkpoint request before anything is looked up: its name, the fork
/// count.
pub fn check_request(req: &CheckpointRequest) -> Result<()> {
    if let Some(n) = &req.name {
        crate::build::check_name(n)?;
    }
    if req.spawn > MAX_SPAWN_COUNT {
        return Err(PropelError::InvalidArgument(format!(
            "spawn must be in 0..={MAX_SPAWN_COUNT}"
        )));
    }
    Ok(())
}

/// The refusal of a volume-backed instance: its world lives on its volume, and a checkpoint
/// restores RAM onto a disk it doesn't own.
pub fn volume_refused(instance: &str, volume: &str) -> PropelError {
    PropelError::DurableIneligible {
        id: instance.to_owned(),
        reason: format!(
            "it writes volume {volume}, and a checkpoint is a snapshot without one; use `propel \
             hibernate` and `propel-engine wake` to keep a volume's world"
        ),
    }
}

/// The name of a checkpoint of a snapshot named `parent`: `<parent>-snap-<n>` (`snap-<n>` for an
/// unnamed one), `n ≥ 1` the lowest no snapshot in `taken` has. A parent that is itself an auto
/// checkpoint counts on from its base (`lobby-snap-1` → `lobby-snap-2`, never
/// `lobby-snap-1-snap-1`). `parent` is cut so the name stays a valid snapshot name; it never
/// collides with the recipe's own snapshot.
pub fn auto_name<'a>(parent: Option<&str>, taken: impl IntoIterator<Item = &'a str>) -> String {
    let taken: std::collections::HashSet<&str> = taken.into_iter().collect();
    let base = parent.unwrap_or_default();
    let base = match base.rsplit_once(AUTO_INFIX) {
        Some((b, n)) if !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => b,
        _ => base,
    };
    (1u64..)
        .map(|n| {
            let suffix = format!("{AUTO_INFIX}{n}");
            let keep = NAME_MAX.saturating_sub(suffix.len());
            let b: String = base.chars().take(keep).collect();
            let b = b.trim_end_matches(['-', '_', '.']);
            if b.is_empty() {
                suffix[1..].to_owned()
            } else {
                format!("{b}{suffix}")
            }
        })
        .find(|n| !taken.contains(n.as_str()))
        .expect("an unbounded range always has a free name")
}

/// What a checkpoint admits besides its hot tier: `(2 MiB pages, RAM bytes)` for the staging copy
/// of the memory (`staging_bytes`, in RAM: the dump goes to tmpfs) and `forks` instances of
/// reservation `fork` each. The successor needs nothing more: it takes over its predecessor's.
pub fn room(fork: crate::instance::Reservation, forks: u32, staging_bytes: u64) -> (u64, u64) {
    let n = u64::from(forks);
    match fork {
        crate::instance::Reservation::Hugepages { pages, .. } => (pages * n, staging_bytes),
        crate::instance::Reservation::Ram { bytes, .. }
        | crate::instance::Reservation::Sandbox { bytes, .. } => (0, staging_bytes + bytes * n),
    }
}

/// One reservation holding `forks` instances' worth of `fork` each, until they admit
/// themselves.
pub fn forks_reservation(fork: crate::instance::Reservation, forks: u32) -> crate::instance::Reservation {
    let n = u64::from(forks);
    match fork {
        crate::instance::Reservation::Hugepages { pages, .. } => crate::instance::Reservation::Hugepages {
            pages: pages * n,
            fc_pid: None,
        },
        crate::instance::Reservation::Ram { bytes, .. } => crate::instance::Reservation::Ram {
            bytes: bytes * n,
            fc_pid: None,
        },
        crate::instance::Reservation::Sandbox { bytes, .. } => crate::instance::Reservation::Sandbox {
            bytes: bytes * n,
            pid: None,
        },
    }
}

/// Whether a server's status JSON (as SLP answers it) says nobody is online: the server saw
/// every drained player leave. A status without the count says so too (nothing to wait for).
pub fn nobody_online(status: &Value) -> bool {
    online(status).is_none_or(|n| n == 0)
}

/// How many players a status lists online: `None` when it has no count (or not a number).
pub fn online(status: &Value) -> Option<u64> {
    status.pointer("/players/online").and_then(Value::as_u64)
}

/// The metadata version a snapshot's guest RAM serves: what its checkpoint's instance had pushed
/// (`lineage.metadata_version`), `0` for a build's snapshot (nothing pushed yet). Every restore
/// from it pushes a higher one, so a long poll captured in the snapshot wakes.
pub fn metadata_version(m: &Manifest) -> u64 {
    m.extra
        .get(LINEAGE)
        .and_then(|l| l.get("metadata_version"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Whether `m` is a checkpoint (it has a `lineage`): never a build's cached result.
pub fn is_checkpoint(m: &Manifest) -> bool {
    m.extra.contains_key(LINEAGE)
}

/// What a checkpoint captured, for its manifest.
#[derive(Debug, Clone)]
pub struct Captured<'a> {
    /// The new snapshot's id and name.
    pub id: String,
    pub name: String,
    /// The instance it was taken of.
    pub instance: &'a str,
    pub vmstate: FileDigest,
    /// The memory's size and how much of it is not zero.
    pub mem_bytes: u64,
    pub nonzero_bytes: u64,
    pub hot_kind: HotKind,
    pub hot_path: &'a Path,
    /// The Paper log's end at the snapshot point (where a restored instance's log starts).
    pub log_offset: Option<u64>,
    /// The guest's `CLOCK_MONOTONIC` just before the pause.
    pub guest_uptime_ms: Option<u64>,
    pub slot: u16,
    /// The metadata version its guest served at the pause.
    pub metadata_version: u64,
    pub timings: BTreeMap<String, f64>,
    pub now: Timestamp,
}

/// The (sealed) manifest of a checkpoint of `parent`: its identity, guest and images, the new
/// memory and vmstate, `lineage`, and a fresh `created_at` with the parent's `max_age`. The disk
/// tier, if the parent had one, is marked pending: the daemon writes it in the background.
pub fn manifest(parent: &Manifest, c: Captured<'_>) -> Result<Manifest> {
    let mut m = parent.clone();
    m.id = c.id;
    m.name = Some(c.name);
    m.state = SnapshotState::Ready;
    m.created_at = c.now;
    m.expires_at = c
        .now
        .checked_add(SignedDuration::from_secs(
            i64::try_from(m.max_age_s).unwrap_or(i64::MAX),
        ))
        .unwrap_or(Timestamp::MAX);
    m.lifecycle = Lifecycle::Ephemeral;
    m.artifacts.vmstate = c.vmstate;
    m.artifacts.mem.bytes = c.mem_bytes;
    m.artifacts.mem.nonzero_bytes = c.nonzero_bytes;
    let had_disk = m.artifacts.mem.tiers.disk.is_some();
    m.artifacts.mem.tiers.hot = Some(HotTier {
        kind: c.hot_kind,
        path: c.hot_path.to_string_lossy().into_owned(),
        extra: serde_json::Map::new(),
    });
    m.artifacts.mem.tiers.disk = None;
    m.stats = c
        .timings
        .iter()
        .map(|(k, v)| (format!("checkpoint_{k}_ms"), json!(v)))
        .chain([
            ("slot".to_owned(), json!(c.slot)),
            ("snapshot_guest_uptime_ms".to_owned(), json!(c.guest_uptime_ms)),
        ])
        .collect();
    if let Some(o) = c.log_offset {
        m.stats
            .insert(crate::build::SNAPSHOT_LOG_OFFSET.to_owned(), json!(o));
    }
    m.extra.insert(
        LINEAGE.to_owned(),
        json!({"kind": "checkpoint", "parent_snapshot": parent.id, "instance": c.instance,
               "metadata_version": c.metadata_version}),
    );
    if had_disk {
        crate::snapshots::mark_disk_pending(&mut m);
    }
    m.seal()?;
    Ok(m)
}

#[cfg(test)]
mod tests;
