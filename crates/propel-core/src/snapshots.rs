//! The snapshot store (spec §2.1, §5.4 steps 8–10): committing a snapshot, its hot and disk memory
//! tiers, and the lifecycle commands — `ls`, `inspect`, `rm`, `prune`, `warm`.
//!
//! A snapshot is visible only once `snapshots/<id>/manifest.json` exists: commit moves the
//! staging dir into place and writes the manifest last, and every later change (the disk tier
//! becoming ready, a warm) re-commits it atomically. `rm` removes the manifest first, so a
//! half-removed snapshot is invisible and `prune` finishes the job.

pub mod hot;

use crate::assets::download::sha256_file;
use crate::chunks::{ChunkIndex, ChunkReader};
use crate::digest::Sha256Hex;
use crate::eligibility::{FsProbe, HostFacts};
use crate::manifest::{DiskTier, DiskTierState, HotKind, HotTier, ImageRole, Manifest, SnapshotState};
use crate::store::{self, Store};
use crate::{PropelError, Result};
use hot::HotEnv;
use jiff::Timestamp;
use propel_proto::api::{PruneRequest, PruneResponse};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Publishes `m` as `snapshots/<id>/manifest.json` (temp + fsync + rename).
pub fn write_manifest(store: &Store, m: &Manifest) -> Result<()> {
    crate::fsx::write_atomic(
        &store.snapshot_dir(&m.id).join(store::MANIFEST),
        &m.to_json_pretty(),
        0o644,
    )
}

/// Moves a staging dir (vmstate, boot.log) to `snapshots/<id>/`, then writes the manifest: only
/// now is the snapshot visible.
pub fn commit(store: &Store, staging: &Path, m: &Manifest) -> Result<PathBuf> {
    let dst = store.snapshot_dir(&m.id);
    std::fs::rename(staging, &dst).map_err(|e| PropelError::io("rename", staging, e))?;
    write_manifest(store, m)?;
    Ok(dst)
}

/// Reads and verifies `snapshots/<id>/manifest.json`.
pub fn load(store: &Store, id: &str) -> Result<Manifest> {
    if !store::is_snapshot_id(id) {
        return Err(not_found(id));
    }
    let path = store.snapshot_dir(id).join(store::MANIFEST);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(not_found(id)),
        Err(e) => return Err(PropelError::io("read", &path, e)),
    };
    Manifest::from_json(&bytes)
}

fn not_found(id: &str) -> PropelError {
    PropelError::NotFound {
        kind: "snapshot".into(),
        id: id.to_owned(),
    }
}

/// One `snapshots/<id>/` dir.
#[derive(Debug)]
pub struct Entry {
    pub id: String,
    pub dir: PathBuf,
    /// The manifest, or why it can't be read (missing: an aborted commit or a half-done `rm`).
    pub manifest: Result<Manifest>,
}

/// Every snapshot dir, oldest first (ids are ULIDs).
pub fn list(store: &Store) -> Result<Vec<Entry>> {
    let dir = store.snapshots_dir();
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(PropelError::io("read", &dir, e)),
    };
    let mut ids: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| store::is_snapshot_id(n))
        .collect();
    ids.sort();
    Ok(ids
        .into_iter()
        .map(|id| Entry {
            dir: store.snapshot_dir(&id),
            manifest: load(store, &id),
            id,
        })
        .collect())
}

/// Resolves a snapshot argument: an exact id, a unique id prefix (at least `snp_` plus 4), or a
/// name (the newest ready snapshot with it).
pub fn find(store: &Store, arg: &str) -> Result<Manifest> {
    if store::is_snapshot_id(arg) {
        return load(store, arg);
    }
    let ready: Vec<Manifest> = list(store)?.into_iter().filter_map(|e| e.manifest.ok()).collect();
    let upper = arg.to_ascii_uppercase();
    if let Some(prefix) = upper.strip_prefix("SNP_").filter(|p| p.len() >= 4) {
        let hits: Vec<&Manifest> = ready
            .iter()
            .filter(|m| m.id["snp_".len()..].starts_with(prefix))
            .collect();
        match hits.as_slice() {
            [m] => return Ok((*m).clone()),
            [] => {}
            many => {
                return Err(PropelError::InvalidArgument(format!(
                    "{arg:?} matches {} snapshots ({}); give more of the id",
                    many.len(),
                    many.iter().map(|m| m.id.as_str()).collect::<Vec<_>>().join(", ")
                )));
            }
        }
    }
    ready
        .into_iter()
        .filter(|m| m.name.as_deref() == Some(arg) && m.state == SnapshotState::Ready)
        .max_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)))
        .ok_or_else(|| not_found(arg))
}

/// Where a hot file of `kind` lives.
pub fn hot_path(store: &Store, kind: &HotKind, id: &str) -> PathBuf {
    match kind {
        HotKind::Hugetlbfs => store.hugetlb_hot(id),
        _ => store.shm_hot(id),
    }
}

/// The state of a snapshot's hot tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HotState {
    /// The file is there with the snapshot's memory size.
    Present,
    /// Recorded, but the file is gone (a reboot) or the wrong size.
    Missing,
    /// No hot tier recorded.
    None,
}

pub fn hot_state(m: &Manifest) -> HotState {
    match &m.artifacts.mem.tiers.hot {
        None => HotState::None,
        Some(h) if hot::present(Path::new(&h.path), m.artifacts.mem.bytes) => HotState::Present,
        Some(_) => HotState::Missing,
    }
}

/// Whether the disk tier is complete.
pub fn disk_ready(m: &Manifest) -> bool {
    m.artifacts
        .mem
        .tiers
        .disk
        .as_ref()
        .is_some_and(|d| d.state == DiskTierState::Ready)
}

/// A snapshot that can never be restored again: memory-only and its hot file is gone.
pub fn is_lost(m: &Manifest) -> bool {
    !disk_ready(m) && hot_state(m) != HotState::Present
}

/// What writing the disk tier did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiskReport {
    /// `mem.chunks` bytes (compressed).
    pub bytes: u64,
    pub stored_pages: u64,
    pub total_pages: u64,
    pub ms: f64,
}

/// §5.4 step 10: compresses `mem` (the hot file) into `mem.chunks` + `mem.index.json` and
/// re-commits the manifest with `tiers.disk.state = ready`.
pub fn write_disk_tier(store: &Store, m: &mut Manifest, mem: &Path) -> Result<DiskReport> {
    let t = Instant::now();
    let dir = store.snapshot_dir(&m.id);
    let chunks = dir.join(store::MEM_CHUNKS);
    let index_path = dir.join(store::MEM_INDEX);
    let tmp = crate::fsx::temp_sibling(&chunks);
    let guard = store::RemoveOnDrop(Some(tmp.clone()));
    let src = std::fs::File::open(mem).map_err(|e| PropelError::io("read", mem, e))?;
    let out = std::fs::File::create(&tmp).map_err(|e| PropelError::io("write", &tmp, e))?;
    let mut w = std::io::BufWriter::with_capacity(1 << 20, out);
    let index = crate::chunks::write_chunks(
        std::io::BufReader::with_capacity(1 << 21, src),
        crate::chunks::DEFAULT_PAGE_BYTES,
        &mut w,
    )
    .map_err(|e| PropelError::Internal(format!("writing {}: {e}", chunks.display())))?;
    let out = w
        .into_inner()
        .map_err(|e| PropelError::io("write", &tmp, e.into_error()))?;
    out.sync_all().map_err(|e| PropelError::io("sync", &tmp, e))?;
    drop(out);
    if index.total_bytes != m.artifacts.mem.bytes {
        return Err(PropelError::Internal(format!(
            "{} is {} bytes; the snapshot's memory is {}",
            mem.display(),
            index.total_bytes,
            m.artifacts.mem.bytes
        )));
    }
    crate::fsx::chmod(&tmp, 0o444)?;
    std::fs::rename(&tmp, &chunks).map_err(|e| PropelError::io("rename", &tmp, e))?;
    drop(guard.disarm());
    let json = index.to_json();
    crate::fsx::write_atomic(&index_path, &json, 0o444)?;
    m.artifacts.mem.tiers.disk = Some(DiskTier {
        state: DiskTierState::Ready,
        format: index.format.clone(),
        page_bytes: index.page_bytes,
        compression: index.compression.clone(),
        bytes: index.stored_bytes(),
        index_sha256: Sha256Hex::of(&json),
        extra: Map::new(),
    });
    write_manifest(store, m)?;
    Ok(DiskReport {
        bytes: index.stored_bytes(),
        stored_pages: index.pages.len() as u64,
        total_pages: index.page_count(),
        ms: crate::boot::ms(t.elapsed()),
    })
}

/// Loads the disk tier's index, checked against the manifest.
fn disk_index(store: &Store, m: &Manifest) -> Result<ChunkIndex> {
    let restore = |message: String| PropelError::RestoreFailed {
        message: format!("snapshot {}: {message}", m.id),
        log_tail: Vec::new(),
    };
    let Some(disk) = m.artifacts.mem.tiers.disk.as_ref().filter(|_| disk_ready(m)) else {
        return Err(restore("has no ready disk tier".into()));
    };
    let path = store.snapshot_dir(&m.id).join(store::MEM_INDEX);
    let raw = std::fs::read(&path).map_err(|e| restore(format!("{}: {e}", path.display())))?;
    let actual = Sha256Hex::of(&raw);
    if actual != disk.index_sha256 {
        return Err(restore(format!(
            "{} has sha256 {actual}; the manifest says {}",
            store::MEM_INDEX,
            disk.index_sha256
        )));
    }
    let index = ChunkIndex::from_json(&raw).map_err(|e| restore(e.to_string()))?;
    if index.total_bytes != m.artifacts.mem.bytes {
        return Err(restore(format!(
            "{} describes {} bytes; the snapshot's memory is {}",
            store::MEM_INDEX,
            index.total_bytes,
            m.artifacts.mem.bytes
        )));
    }
    Ok(index)
}

/// Full-content checks of a snapshot's files (`warm`, `prune --verify`): every problem found.
pub fn verify_files(store: &Store, m: &Manifest) -> Vec<String> {
    let mut problems = Vec::new();
    let mut check = |what: &str, path: &Path, want: &Sha256Hex, bytes: u64| match sha256_file(path) {
        Err(e) => problems.push(format!("{what} {}: {e}", path.display())),
        Ok(got) if got != *want => problems.push(format!(
            "{what} {} has sha256 {got}; the manifest says {want}",
            path.display()
        )),
        Ok(_) => {
            if std::fs::metadata(path).map(|md| md.len()).ok() != Some(bytes) {
                problems.push(format!("{what} {} is not {bytes} bytes", path.display()));
            }
        }
    };
    let a = &m.artifacts;
    check(
        "vmstate",
        &store.snapshot_dir(&m.id).join(store::VMSTATE),
        &a.vmstate.sha256,
        a.vmstate.bytes,
    );
    for img in &a.images {
        check(
            &format!("{} image", img.role),
            Path::new(&img.path),
            &img.sha256,
            img.bytes,
        );
    }
    problems
}

/// Reads every stored chunk (verifying its sha256 and decompressing it), handing each non-zero
/// page to `page`.
fn each_page(
    store: &Store,
    m: &Manifest,
    index: ChunkIndex,
    mut page: impl FnMut(u64, &[u8]) -> Result<()>,
) -> Result<u64> {
    let path = store.snapshot_dir(&m.id).join(store::MEM_CHUNKS);
    let f = std::fs::File::open(&path).map_err(|e| PropelError::RestoreFailed {
        message: format!("snapshot {}: {}: {e}", m.id, path.display()),
        log_tail: Vec::new(),
    })?;
    let mut r = ChunkReader::new(index, std::io::BufReader::new(f)).map_err(|e| e.into_propel())?;
    let pb = r.index().page_bytes;
    let ids: Vec<u64> = r.index().pages.iter().map(|e| e.idx).collect();
    let mut buf = vec![0u8; pb as usize];
    for &idx in &ids {
        let len = r.index().page_len(idx) as usize;
        r.read_page(idx, &mut buf[..len]).map_err(|e| e.into_propel())?;
        page(idx * pb, &buf[..len])?;
    }
    Ok(ids.len() as u64)
}

/// What `warm` did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WarmReport {
    pub id: String,
    /// `false` when the hot tier was already present (then `warm` only verified).
    pub rehydrated: bool,
    pub hot: HotTier,
    /// Disk-tier chunks read and verified (0 without a disk tier).
    pub verified_chunks: u64,
    pub timings_ms: BTreeMap<String, f64>,
}

/// `snapshots warm`: verifies the snapshot (every disk-tier chunk's sha256 and, with
/// `verify_files`, the vmstate and images in full), and rehydrates the hot tier from the disk tier
/// when it is missing. Re-commits the manifest when the hot tier changes.
pub fn warm(
    store: &Store,
    m: &mut Manifest,
    kind: &HotKind,
    env: &dyn HotEnv,
    verify_files_too: bool,
) -> Result<WarmReport> {
    let t = Instant::now();
    let mut timings = BTreeMap::new();
    if verify_files_too {
        let problems = verify_files(store, m);
        timings.insert("verify".to_owned(), crate::boot::ms(t.elapsed()));
        if !problems.is_empty() {
            return Err(PropelError::RestoreFailed {
                message: format!("snapshot {}: {}", m.id, problems.join("; ")),
                log_tail: Vec::new(),
            });
        }
    }
    let hot_now = hot_state(m);
    if hot_now == HotState::Present {
        let verified = if disk_ready(m) {
            let tv = Instant::now();
            let n = each_page(store, m, disk_index(store, m)?, |_, _| Ok(()))?;
            timings.insert("verify_chunks".to_owned(), crate::boot::ms(tv.elapsed()));
            n
        } else {
            0
        };
        return Ok(WarmReport {
            id: m.id.clone(),
            rehydrated: false,
            hot: m.artifacts.mem.tiers.hot.clone().expect("present"),
            verified_chunks: verified,
            timings_ms: timings,
        });
    }
    if !disk_ready(m) {
        return Err(PropelError::RestoreFailed {
            message: format!(
                "snapshot {} is memory-only (`--store memory`) and its hot tier is gone; rebuild it",
                m.id
            ),
            log_tail: Vec::new(),
        });
    }
    let tw = Instant::now();
    let index = disk_index(store, m)?;
    let bytes = m.artifacts.mem.bytes;
    let dst = hot_path(store, kind, &m.id);
    env.mount(kind)?;
    env.prepare(kind, bytes)?;
    let tmp = crate::fsx::temp_sibling(&dst);
    let result = (|| {
        let guard = store::RemoveOnDrop(Some(tmp.clone()));
        let mut file = hot::HotFile::create(kind, &tmp, bytes)?;
        let n = each_page(store, m, index, |off, data| file.write_at(off, data))?;
        file.finish()?;
        std::fs::rename(&tmp, &dst).map_err(|e| PropelError::io("rename", &tmp, e))?;
        drop(guard.disarm());
        Ok(n)
    })();
    let verified = match result {
        Ok(n) => n,
        Err(e) => {
            env.release(kind, bytes);
            return Err(e);
        }
    };
    // A stale record (another kind, or a file that went missing) is replaced.
    if let Some(old) = &m.artifacts.mem.tiers.hot
        && Path::new(&old.path) != dst
    {
        remove_hot_file(Path::new(&old.path), &old.kind, env);
    }
    let hot = HotTier {
        kind: kind.clone(),
        path: dst.to_string_lossy().into_owned(),
        extra: Map::new(),
    };
    m.artifacts.mem.tiers.hot = Some(hot.clone());
    write_manifest(store, m)?;
    timings.insert("warm".to_owned(), crate::boot::ms(tw.elapsed()));
    Ok(WarmReport {
        id: m.id.clone(),
        rehydrated: true,
        hot,
        verified_chunks: verified,
        timings_ms: timings,
    })
}

/// Removes a hot file and hands its pages back. Returns the bytes freed.
fn remove_hot_file(path: &Path, kind: &HotKind, env: &dyn HotEnv) -> u64 {
    let Ok(md) = std::fs::metadata(path) else {
        return 0;
    };
    if std::fs::remove_file(path).is_ok() {
        env.release(kind, md.len());
        md.len()
    } else {
        0
    }
}

/// Bytes under `p` (no symlinks followed); 0 when it is gone.
pub fn disk_usage(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if !md.is_dir() {
        return md.len();
    }
    std::fs::read_dir(p)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| disk_usage(&e.path())).sum())
        .unwrap_or(0)
}

fn remove_path(p: &Path) -> Result<()> {
    let r = match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    r.map_err(|e| PropelError::io("remove", p, e))
}

/// Every hot file that may belong to snapshot `id` (the recorded one, and either tier's path).
fn hot_files(store: &Store, id: &str, m: Option<&Manifest>) -> Vec<(PathBuf, HotKind)> {
    let mut v = vec![
        (store.hugetlb_hot(id), HotKind::Hugetlbfs),
        (store.shm_hot(id), HotKind::Tmpfs),
    ];
    if let Some(h) = m.and_then(|m| m.artifacts.mem.tiers.hot.as_ref()) {
        let p = PathBuf::from(&h.path);
        if !v.iter().any(|(q, _)| *q == p) {
            v.push((p, h.kind.clone()));
        }
    }
    v
}

/// Removes snapshot `id` (manifest first, so it is invisible at once), its hot file and its dir.
/// Returns the bytes freed.
pub fn remove(store: &Store, id: &str, m: Option<&Manifest>, env: &dyn HotEnv) -> Result<u64> {
    let dir = store.snapshot_dir(id);
    let mut freed = disk_usage(&dir);
    remove_path(&dir.join(store::MANIFEST))?;
    for (p, kind) in hot_files(store, id, m) {
        freed += remove_hot_file(&p, &kind, env);
    }
    remove_path(&dir)?;
    Ok(freed)
}

/// `snapshots rm`: dependents arrive with instances in M3b; until then nothing restores a
/// snapshot, so `force` changes nothing.
pub fn rm(store: &Store, arg: &str, env: &dyn HotEnv) -> Result<(String, u64)> {
    let m = find(store, arg)?;
    let freed = remove(store, &m.id, Some(&m), env)?;
    Ok((m.id, freed))
}

/// Why `prune` removes something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneReason {
    /// An interrupted build or commit (staging dirs, bake scratch, temp files).
    Leftover,
    /// A snapshot dir without a readable, valid manifest.
    Broken,
    /// `state` is not `ready`.
    Invalid,
    /// Memory-only and its hot file is gone: it can never be restored.
    Lost,
    Expired,
    /// Not eligible on this host.
    Stale,
    /// `--verify` found a file whose content isn't the manifest's.
    Corrupt,
    /// Beyond `--keep-last` for its name.
    Superseded,
    /// A hot file no snapshot records.
    OrphanHot,
    /// No remaining snapshot needs it (recipes, images, blobs).
    Unreferenced,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pruned {
    /// A snapshot id, or the path relative to the store home (or run dir).
    pub what: String,
    pub reason: PruneReason,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub removed: Vec<Pruned>,
    pub freed_bytes: u64,
    /// Snapshots that remain.
    pub kept: Vec<String>,
}

impl PruneReport {
    pub fn to_api(&self) -> PruneResponse {
        PruneResponse {
            removed: self.removed.iter().map(|p| p.what.clone()).collect(),
            freed_bytes: self.freed_bytes,
        }
    }
}

fn children(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn is_temp(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// Every `"sha256"` string anywhere in a JSON document (the blobs a recipe references).
fn sha256_values(v: &Value, out: &mut HashSet<String>) {
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                match v {
                    Value::String(s) if k == "sha256" => {
                        out.insert(s.clone());
                    }
                    _ => sha256_values(v, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|v| sha256_values(v, out)),
        _ => {}
    }
}

/// `snapshots prune`. Always removes leftovers of interrupted operations, snapshot dirs without
/// a valid manifest, `invalid` and lost (memory-only, hot file gone) snapshots, orphan hot files
/// and unreferenced recipes, images and blobs. `expired`, `stale` (needs `host`), `keep_last` and
/// `verify` remove more. The caller holds the store lock exclusively.
pub fn prune(
    store: &Store,
    req: &PruneRequest,
    host: Option<&HostFacts>,
    now: Timestamp,
    env: &dyn HotEnv,
) -> Result<PruneReport> {
    let mut plan: Vec<(PathBuf, Pruned)> = Vec::new();
    let mut doomed_snapshots: Vec<(String, Option<Manifest>)> = Vec::new();
    let rel = |p: &Path| -> String {
        p.strip_prefix(&store.home)
            .or_else(|_| p.strip_prefix(&store.run))
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    };
    let leftover = |p: PathBuf, plan: &mut Vec<(PathBuf, Pruned)>| {
        let what = rel(&p);
        plan.push((
            p.clone(),
            Pruned {
                what,
                reason: PruneReason::Leftover,
                bytes: disk_usage(&p),
                detail: None,
            },
        ));
    };

    // 1. Leftovers of interrupted operations (no build runs while the lock is held).
    for p in children(&store.snapshots_dir().join(store::STAGING)) {
        leftover(p, &mut plan);
    }
    for p in children(&store.shm().join("staging")) {
        leftover(p, &mut plan);
    }
    for p in children(&store.images_dir()) {
        let n = file_name(&p);
        if n.starts_with(".tmp-") || is_temp(&n) {
            leftover(p, &mut plan);
        }
    }
    for dir in [store.blobs_dir(), store.snapshots_dir(), store.home.clone()] {
        for p in children(&dir) {
            if is_temp(&file_name(&p)) {
                leftover(p, &mut plan);
            }
        }
    }

    // 2. Snapshots.
    let mut survivors: Vec<Manifest> = Vec::new();
    for e in list(store)? {
        let m = match e.manifest {
            Ok(m) => m,
            Err(err) => {
                let detail = match err {
                    PropelError::NotFound { .. } => "no manifest".to_owned(),
                    other => other.to_string(),
                };
                plan.push((
                    e.dir.clone(),
                    Pruned {
                        what: e.id.clone(),
                        reason: PruneReason::Broken,
                        bytes: disk_usage(&e.dir),
                        detail: Some(detail),
                    },
                ));
                doomed_snapshots.push((e.id, None));
                continue;
            }
        };
        let verdict: Option<(PruneReason, Option<String>)> = if m.state != SnapshotState::Ready {
            Some((PruneReason::Invalid, Some(format!("state {}", m.state))))
        } else if is_lost(&m) {
            Some((
                PruneReason::Lost,
                Some("memory-only and its hot tier is gone".into()),
            ))
        } else if req.expired && now >= m.expires_at {
            Some((PruneReason::Expired, Some(format!("expired {}", m.expires_at))))
        } else if let Some(reasons) = req
            .stale
            .then_some(host)
            .flatten()
            .map(|h| crate::eligibility::check(&m, h, now, &FsProbe))
            .filter(|el| !el.is_eligible())
        {
            let fields: Vec<&str> = reasons.reasons.iter().map(|r| r.field.as_str()).collect();
            Some((PruneReason::Stale, Some(fields.join(", "))))
        } else if req.verify {
            let mut problems = verify_files(store, &m);
            if problems.is_empty()
                && disk_ready(&m)
                && let Err(e) = disk_index(store, &m).and_then(|ix| each_page(store, &m, ix, |_, _| Ok(())))
            {
                problems.push(e.to_string());
            }
            (!problems.is_empty()).then(|| (PruneReason::Corrupt, Some(problems.join("; "))))
        } else {
            None
        };
        match verdict {
            Some((reason, detail)) => {
                plan.push((
                    e.dir.clone(),
                    Pruned {
                        what: m.id.clone(),
                        reason,
                        bytes: snapshot_bytes(store, &m),
                        detail,
                    },
                ));
                doomed_snapshots.push((m.id.clone(), Some(m)));
            }
            None => {
                for p in children(&e.dir) {
                    if is_temp(&file_name(&p)) {
                        leftover(p, &mut plan);
                    }
                }
                survivors.push(m);
            }
        }
    }

    // 3. --keep-last N per name (unnamed snapshots group by recipe).
    if let Some(n) = req.keep_last {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, m) in survivors.iter().enumerate() {
            let key = m
                .name
                .clone()
                .unwrap_or_else(|| m.fingerprint.recipe_hash.to_string());
            groups.entry(key).or_default().push(i);
        }
        let mut drop_idx = BTreeSet::new();
        for (_, mut idx) in groups {
            idx.sort_by(|&a, &b| {
                let (a, b) = (&survivors[a], &survivors[b]);
                b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id))
            });
            drop_idx.extend(idx.into_iter().skip(n as usize));
        }
        let mut kept = Vec::new();
        for (i, m) in survivors.into_iter().enumerate() {
            if drop_idx.contains(&i) {
                plan.push((
                    store.snapshot_dir(&m.id),
                    Pruned {
                        what: m.id.clone(),
                        reason: PruneReason::Superseded,
                        bytes: snapshot_bytes(store, &m),
                        detail: m.name.clone().map(|n| format!("name {n:?}")),
                    },
                ));
                doomed_snapshots.push((m.id.clone(), Some(m)));
            } else {
                kept.push(m);
            }
        }
        survivors = kept;
    }

    // 4. Hot files nothing records.
    let live_hot: HashSet<PathBuf> = survivors
        .iter()
        .filter_map(|m| m.artifacts.mem.tiers.hot.as_ref())
        .map(|h| PathBuf::from(&h.path))
        .collect();
    let doomed_hot: HashSet<PathBuf> = doomed_snapshots
        .iter()
        .flat_map(|(id, m)| hot_files(store, id, m.as_ref()))
        .map(|(p, _)| p)
        .collect();
    let mut orphan_hot: Vec<(PathBuf, HotKind)> = Vec::new();
    for (dir, kind) in [
        (store.hugetlbfs(), HotKind::Hugetlbfs),
        (store.shm().join("hot"), HotKind::Tmpfs),
    ] {
        for p in children(&dir) {
            if !live_hot.contains(&p) && !doomed_hot.contains(&p) {
                plan.push((
                    p.clone(),
                    Pruned {
                        what: rel(&p),
                        reason: PruneReason::OrphanHot,
                        bytes: disk_usage(&p),
                        detail: None,
                    },
                ));
                orphan_hot.push((p, kind.clone()));
            }
        }
    }

    // 5. Unreferenced recipes, images and blobs.
    let live_recipes: HashSet<PathBuf> = survivors
        .iter()
        .map(|m| store.recipe_dir(&m.fingerprint.recipe_hash))
        .collect();
    let mut live_blobs: HashSet<String> = HashSet::new();
    let mut blob_gc = true;
    for p in children(&store.recipes_dir()) {
        if live_recipes.contains(&p) {
            for f in children(&p) {
                match std::fs::read(&f)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                {
                    Some(v) => sha256_values(&v, &mut live_blobs),
                    // An unreadable record of a live recipe: keep every blob rather than guess.
                    None => blob_gc = false,
                }
            }
        } else {
            plan.push((
                p.clone(),
                Pruned {
                    what: rel(&p),
                    reason: PruneReason::Unreferenced,
                    bytes: disk_usage(&p),
                    detail: None,
                },
            ));
        }
    }
    let live_images: HashSet<String> = survivors
        .iter()
        .flat_map(|m| m.artifacts.images.iter())
        .filter(|i| i.role == ImageRole::Server)
        .filter_map(|i| {
            Path::new(&i.path)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
        })
        .collect();
    for p in children(&store.images_dir()) {
        let n = file_name(&p);
        let Some(stem) = n.strip_suffix(".ext4").or_else(|| n.strip_suffix(".json")) else {
            continue;
        };
        if stem.starts_with("sha256-") && !live_images.contains(stem) {
            plan.push((
                p.clone(),
                Pruned {
                    what: rel(&p),
                    reason: PruneReason::Unreferenced,
                    bytes: disk_usage(&p),
                    detail: None,
                },
            ));
        }
    }
    if blob_gc {
        for p in children(&store.blobs_dir()) {
            let n = file_name(&p);
            if !is_temp(&n) && n.parse::<Sha256Hex>().is_ok() && !live_blobs.contains(&n) {
                plan.push((
                    p.clone(),
                    Pruned {
                        what: rel(&p),
                        reason: PruneReason::Unreferenced,
                        bytes: disk_usage(&p),
                        detail: None,
                    },
                ));
            }
        }
    }

    let freed_bytes = plan.iter().map(|(_, p)| p.bytes).sum();
    if !req.dry_run {
        for (id, m) in &doomed_snapshots {
            remove(store, id, m.as_ref(), env)?;
        }
        for (p, kind) in &orphan_hot {
            remove_hot_file(p, kind, env);
        }
        for (p, pr) in &plan {
            if !matches!(
                pr.reason,
                PruneReason::OrphanHot
                    | PruneReason::Broken
                    | PruneReason::Invalid
                    | PruneReason::Lost
                    | PruneReason::Expired
                    | PruneReason::Stale
                    | PruneReason::Corrupt
                    | PruneReason::Superseded
            ) {
                remove_path(p)?;
            }
        }
    }
    Ok(PruneReport {
        dry_run: req.dry_run,
        removed: plan.into_iter().map(|(_, p)| p).collect(),
        freed_bytes,
        kept: survivors.into_iter().map(|m| m.id).collect(),
    })
}

/// A snapshot's own bytes: its dir plus its hot file.
pub fn snapshot_bytes(store: &Store, m: &Manifest) -> u64 {
    disk_usage(&store.snapshot_dir(&m.id))
        + m.artifacts
            .mem
            .tiers
            .hot
            .as_ref()
            .map_or(0, |h| disk_usage(Path::new(&h.path)))
}

/// One `snapshots ls` row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub id: String,
    pub name: Option<String>,
    pub state: String,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub server: String,
    pub memory_mib: u32,
    pub hot: HotState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hot_kind: Option<String>,
    pub disk: Option<String>,
    pub disk_bytes: Option<u64>,
    pub eligible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The `snapshots ls` rows, eligibility included when the host is known.
pub fn rows(store: &Store, host: Option<&HostFacts>, now: Timestamp) -> Result<Vec<Row>> {
    Ok(list(store)?
        .into_iter()
        .map(|e| match e.manifest {
            Ok(m) => Row {
                id: m.id.clone(),
                name: m.name.clone(),
                state: m.state.to_string(),
                created_at: m.created_at,
                expires_at: m.expires_at,
                server: format!(
                    "{} {} #{}",
                    m.guest.server.kind, m.guest.server.version, m.guest.server.build
                ),
                memory_mib: m.fingerprint.memory_mib,
                hot: hot_state(&m),
                hot_kind: m.artifacts.mem.tiers.hot.as_ref().map(|h| h.kind.to_string()),
                disk: m.artifacts.mem.tiers.disk.as_ref().map(|d| d.state.to_string()),
                disk_bytes: m.artifacts.mem.tiers.disk.as_ref().map(|d| d.bytes),
                eligible: host.map(|h| crate::eligibility::check(&m, h, now, &FsProbe).is_eligible()),
                error: None,
            },
            Err(err) => Row {
                id: e.id,
                name: None,
                state: "broken".into(),
                created_at: Timestamp::UNIX_EPOCH,
                expires_at: Timestamp::UNIX_EPOCH,
                server: String::new(),
                memory_mib: 0,
                hot: HotState::None,
                hot_kind: None,
                disk: None,
                disk_bytes: None,
                eligible: Some(false),
                error: Some(match err {
                    PropelError::NotFound { .. } => "no manifest".into(),
                    other => other.to_string(),
                }),
            },
        })
        .collect())
}

#[cfg(test)]
mod tests;
