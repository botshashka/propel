//! The filesystem half of the daemon's startup reconcile (spec §3.2 steps 3 and 5): what an
//! interrupted build or a previous daemon left in the store. v0.1 instances never survive a
//! restart, so nothing here is in use when it runs (the daemon holds `run/daemon.lock`).

use crate::manifest::{HotKind, SnapshotState};
use crate::snapshots::{self, Unusable};
use crate::store::{self, Store};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// What the sweep removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// `shm/staging/*` and `snapshots/.staging/*`.
    pub staging: u32,
    /// `images/.tmp-*` bake scratch, every crashed writer's temp file (images, blobs and
    /// their indexes, snapshot directories) and an older daemon's pre-warm record (`last-used`,
    /// now each snapshot's [`store::RESTORED`]).
    pub scratch: u32,
    /// Hot files no ready manifest records (with its memory's size).
    pub hot_files: u32,
}

fn children(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

fn name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Removes a file or a directory tree; whether it went.
fn remove(p: &Path) -> bool {
    let r = match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(_) => return false,
    };
    r.is_ok()
}

fn count(v: impl IntoIterator<Item = PathBuf>) -> u32 {
    u32::try_from(v.into_iter().filter(|p| remove(p)).count()).unwrap_or(u32::MAX)
}

/// The hot files a ready manifest records, at its memory's size: everything else in the
/// hot-tier directories is an orphan. A snapshot this build can't judge (an unknown schema)
/// keeps every hot file that may be its own.
fn kept_hot(store: &Store) -> HashSet<PathBuf> {
    let mut keep = HashSet::new();
    for e in snapshots::list(store).unwrap_or_default() {
        match &e.manifest {
            Ok(m) if m.state == SnapshotState::Ready => {
                if let Some(h) = &m.artifacts.mem.tiers.hot
                    && snapshots::hot_state(m) == snapshots::HotState::Present
                {
                    keep.insert(PathBuf::from(&h.path));
                }
            }
            Ok(_) => {}
            Err((Unusable::Unknown, _)) => {
                keep.insert(store.hot_path(&HotKind::Hugetlbfs, &e.id));
                keep.insert(store.hot_path(&HotKind::Tmpfs, &e.id));
            }
            Err(_) => {}
        }
    }
    keep
}

/// Sweeps `store` (see the module docs).
pub fn run(store: &Store) -> Swept {
    let staging = count(
        children(&store.shm_staging_dir())
            .into_iter()
            .chain(children(&store.dump_dir()))
            .chain(children(&store.snapshots_dir().join(store::STAGING))),
    );
    let temp = |p: &PathBuf| crate::fsx::is_temp_sibling(&name(p));
    let mut scratch: Vec<PathBuf> = children(&store.images_dir())
        .into_iter()
        .filter(|p| Store::is_image_tmp(&name(p)) || temp(p))
        .collect();
    scratch.push(store.home.join("last-used"));
    for dir in std::iter::once(store.blobs_dir()).chain(store.index_dirs()) {
        scratch.extend(children(&dir).into_iter().filter(temp));
    }
    for dir in children(&store.snapshots_dir()) {
        if store::is_snapshot_id(&name(&dir)) {
            scratch.extend(children(&dir).into_iter().filter(temp));
        }
    }
    let scratch = count(scratch);
    let keep = kept_hot(store);
    let hot = [HotKind::Hugetlbfs, HotKind::Tmpfs]
        .iter()
        .flat_map(|k| children(&store.hot_dir(k)))
        .filter(|p| !keep.contains(p) && p.is_file());
    Swept {
        staging,
        scratch,
        hot_files: count(hot.collect::<Vec<_>>()),
    }
}

#[cfg(test)]
mod tests;
