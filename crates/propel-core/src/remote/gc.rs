//! Remote GC (`snapshots prune --remote`, spec §3.2): what in the store can go.
//!
//! A remote snapshot is **kept** while any of these holds, checked in this order:
//! - `leased`: some host holds an unexpired lease on it (an unreadable lease counts);
//! - `committed`: a volume this host knows commits it, or an `asleep` instance wakes from it;
//! - `live`: an instance on this host restores from it (its own lease covers it, unless the
//!   lease write failed);
//! - `uploading`: no manifest yet, and an object younger than [`INCOMPLETE_AFTER`];
//! - `unknown`: a manifest this build can't read (never removed on a guess);
//! - `current`: none of the removal rules below applies.
//!
//! It is **removed** when it is `incomplete` (no manifest, every object older than
//! [`INCOMPLETE_AFTER`]: an interrupted push), `expired` (its manifest's `expires_at` has
//! passed), or `superseded` (a hibernate snapshot of a volume this host knows that commits
//! another one now: that volume's wakes never restore it again). Removal deletes the manifest
//! first — the snapshot disappears atomically, as a local `rm` does — then the other objects,
//! then its expired leases.

use super::{Listed, ObjectStore, RemoteConfig, StoreError, lease_prefix, list_snapshots};
use crate::manifest::{Lifecycle, Manifest};
use crate::store;
use crate::{PropelError, Result};
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::{RemotePruneResponse, RemotePruned};
use std::collections::{BTreeMap, BTreeSet};

/// How old an upload without a manifest must be before GC takes it for an interrupted one.
pub const INCOMPLETE_AFTER: SignedDuration = SignedDuration::from_hours(1);

/// What this host knows that pins or frees remote snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Known {
    /// Snapshots a volume here commits or an `asleep` record here wakes from.
    pub committed: BTreeSet<String>,
    /// Snapshots a live instance here restores from.
    pub live: BTreeSet<String>,
    /// Volumes this host knows, by id → the snapshot each commits (if any).
    pub volumes: BTreeMap<String, Option<String>>,
}

fn store_err(e: StoreError, doing: &str) -> PropelError {
    e.store_failed(doing)
}

/// A reason and its detail.
type Why = (&'static str, Option<String>);

/// Why `l` stays, or `Err` why it goes (with a detail).
fn judge(
    l: &Listed,
    os: &dyn ObjectStore,
    leased: bool,
    known: &Known,
    now: Timestamp,
) -> Result<std::result::Result<Why, Why>> {
    if leased {
        return Ok(Ok(("leased", None)));
    }
    if known.committed.contains(&l.id) {
        return Ok(Ok(("committed", None)));
    }
    if known.live.contains(&l.id) {
        return Ok(Ok(("live", None)));
    }
    if !l.has(store::MANIFEST) {
        let newest = l.objects.iter().filter_map(|o| o.last_modified).max();
        return Ok(match newest {
            Some(t) if now.duration_since(t) >= INCOMPLETE_AFTER => {
                Err(("incomplete", Some("no manifest: an interrupted push".into())))
            }
            _ => Ok(("uploading", Some("no manifest yet".into()))),
        });
    }
    let raw = match os.get(&format!("{}/{}", l.prefix, store::MANIFEST)) {
        Ok(raw) => raw,
        Err(StoreError::NotFound(_)) => return Ok(Ok(("uploading", Some("its manifest went away".into())))),
        Err(e) => return Err(store_err(e, "reading a remote manifest")),
    };
    let m = match Manifest::from_json(&raw) {
        Ok(m) if m.id == l.id => m,
        Ok(m) => {
            return Ok(Ok((
                "unknown",
                Some(format!("its manifest records the id {:?}", m.id)),
            )));
        }
        Err(e) => return Ok(Ok(("unknown", Some(e.to_string())))),
    };
    if m.expires_at <= now {
        return Ok(Err(("expired", Some(format!("expired at {}", m.expires_at)))));
    }
    if m.lifecycle == Lifecycle::Durable
        && let Some(g) = &m.fingerprint.disk_generation
        && let Some(committed) = known.volumes.get(&g.volume_id)
        && committed.as_deref() != Some(m.id.as_str())
    {
        let detail = match committed {
            Some(c) => format!("volume {} commits {c} now", g.volume_id),
            None => format!("volume {} commits no hibernate snapshot now", g.volume_id),
        };
        return Ok(Err(("superseded", Some(detail))));
    }
    Ok(Ok(("current", None)))
}

/// Judges every remote snapshot under `cfg`'s prefix and (unless `dry_run`) removes what can go.
/// A removal that fails part-way ends the prune with `remote_store_failed`; what it already
/// removed stays removed, and a retry finishes it (a snapshot without its manifest is invisible
/// and, once old, `incomplete`).
pub fn prune(
    cfg: &RemoteConfig,
    os: &dyn ObjectStore,
    known: &Known,
    now: Timestamp,
    dry_run: bool,
) -> Result<RemotePruneResponse> {
    let mut out = RemotePruneResponse {
        dry_run,
        ..RemotePruneResponse::default()
    };
    let listed = list_snapshots(cfg, os).map_err(|e| store_err(e, "listing the remote snapshots"))?;
    for l in &listed {
        let leases = super::lease::read(cfg, os, &l.id, now)
            .map_err(|e| store_err(e, &format!("reading the leases on {}", l.id)))?;
        let leased = leases.iter().any(|(_, pins)| *pins);
        let verdict = judge(l, os, leased, known, now)?;
        let (reason, detail) = match verdict {
            Ok(k) => {
                let (reason, detail) = k;
                let detail = if reason == "leased" {
                    let hosts: Vec<&str> = leases
                        .iter()
                        .filter(|(_, p)| *p)
                        .map(|(h, _)| h.as_str())
                        .collect();
                    Some(format!("leased by {}", hosts.join(", ")))
                } else {
                    detail
                };
                out.kept.push(RemotePruned {
                    id: l.id.clone(),
                    key: l.rel.clone(),
                    reason: reason.into(),
                    bytes: l.bytes(),
                    detail,
                });
                continue;
            }
            Err(r) => r,
        };
        if !dry_run {
            // Leases again, right before the deletes: a host that started paging from it (or
            // pushing it) since the first read keeps it.
            let again = super::lease::read(cfg, os, &l.id, now)
                .map_err(|e| store_err(e, &format!("reading the leases on {}", l.id)))?;
            let hosts: Vec<&str> = again
                .iter()
                .filter(|(_, p)| *p)
                .map(|(h, _)| h.as_str())
                .collect();
            if !hosts.is_empty() {
                out.kept.push(RemotePruned {
                    id: l.id.clone(),
                    key: l.rel.clone(),
                    reason: "leased".into(),
                    bytes: l.bytes(),
                    detail: Some(format!("leased by {}", hosts.join(", "))),
                });
                continue;
            }
            remove(l, os, cfg, &again)?;
        }
        out.freed_bytes += l.bytes();
        out.removed.push(RemotePruned {
            id: l.id.clone(),
            key: l.rel.clone(),
            reason: reason.into(),
            bytes: l.bytes(),
            detail,
        });
    }
    Ok(out)
}

/// The manifest first (the snapshot is gone from then on), then everything else, then its
/// (expired) leases.
fn remove(l: &Listed, os: &dyn ObjectStore, cfg: &RemoteConfig, leases: &[(String, bool)]) -> Result<()> {
    let manifest = format!("{}/{}", l.prefix, store::MANIFEST);
    let mut keys: Vec<&str> = l.objects.iter().map(|o| o.key.as_str()).collect();
    keys.sort_by_key(|k| *k != manifest);
    for k in keys {
        os.delete(k).map_err(|e| store_err(e, &format!("removing {k}")))?;
    }
    let prefix = lease_prefix(cfg, &l.id);
    for (host, _) in leases {
        let k = format!("{prefix}{host}");
        os.delete(&k)
            .map_err(|e| store_err(e, &format!("removing {k}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
