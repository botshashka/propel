use super::hot::{HotEnv, PAGE, PlainDirs};
use super::*;
use crate::digest::Digest;
use crate::manifest::{Arch, FileDigest, ImageRef};
use propel_proto::ErrorCode;
use std::cell::RefCell;

/// A store in a temp dir with one rootfs and one server image of known content.
struct Fx {
    _tmp: tempfile::TempDir,
    store: Store,
    rootfs: PathBuf,
}

impl Fx {
    fn new() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(&tmp.path().join("home"), &tmp.path().join("run"));
        let rootfs = tmp.path().join("rootfs.ext4");
        std::fs::write(&rootfs, b"rootfs-bytes").unwrap();
        std::fs::create_dir_all(store.images_dir()).unwrap();
        Fx {
            _tmp: tmp,
            store,
            rootfs,
        }
    }

    /// Guest memory: data in pages 0 and 2, page 1 zero, a short non-zero tail page.
    fn memory(seed: u8) -> Vec<u8> {
        let mut v = vec![0u8; (3 * PAGE + 4096) as usize];
        for (i, b) in v[..PAGE as usize].iter_mut().enumerate() {
            *b = (i % 251) as u8 ^ seed;
        }
        v[(2 * PAGE + 17) as usize] = seed | 1;
        v[(3 * PAGE + 4095) as usize] = 7;
        v
    }

    /// Commits a ready snapshot (hot tier on tmpfs) the way a build does; returns its manifest.
    fn snapshot(&self, name: Option<&str>, recipe: u8, seed: u8) -> Manifest {
        let mut m = crate::manifest::tests::sample();
        // Distinct milliseconds, so ULID order is creation order.
        std::thread::sleep(std::time::Duration::from_millis(2));
        m.id = store::snapshot_id();
        let n = list(&self.store).unwrap().len() as i64;
        m.created_at += jiff::SignedDuration::from_secs(n);
        m.name = name.map(str::to_owned);
        m.fingerprint.recipe_hash = Digest([recipe; 32]);
        m.seal().unwrap();
        // A server image keyed by `recipe`, shared by snapshots of the same recipe.
        let key = Digest([recipe; 32]);
        let image = self.store.image(&key);
        if !image.exists() {
            std::fs::write(&image, [recipe; 64]).unwrap();
            std::fs::write(self.store.image_meta(&key), b"{}").unwrap();
        }
        m.artifacts.images = vec![
            img(ImageRole::Rootfs, &self.rootfs),
            img(ImageRole::Server, &image),
        ];
        // The recipe record, referencing one blob.
        let rdir = self.store.recipe_dir(&m.fingerprint.recipe_hash);
        std::fs::create_dir_all(&rdir).unwrap();
        let blob = Sha256Hex([recipe; 32]);
        std::fs::write(
            rdir.join("recipe.json"),
            serde_json::to_vec(&serde_json::json!({"server": {"sha256": blob}})).unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(self.store.blobs_dir()).unwrap();
        std::fs::write(self.store.blob(&blob), b"blob").unwrap();

        let op = store::op_id();
        let staging = self.store.snapshot_staging(&op);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join(store::VMSTATE), b"vmstate").unwrap();
        m.artifacts.vmstate = FileDigest {
            sha256: Sha256Hex::of(b"vmstate"),
            bytes: 7,
            extra: Map::new(),
        };
        let mem = Fx::memory(seed);
        let shm = self.store.shm_staging(&op);
        std::fs::create_dir_all(&shm).unwrap();
        std::fs::write(shm.join("mem"), &mem).unwrap();
        let installed = hot::install(&HotKind::Tmpfs, &shm.join("mem"), &self.store.shm_hot(&m.id)).unwrap();
        std::fs::remove_dir(&shm).unwrap();
        m.artifacts.mem.bytes = installed.bytes;
        m.artifacts.mem.nonzero_bytes = installed.nonzero_bytes;
        m.artifacts.mem.tiers.hot = Some(HotTier {
            kind: HotKind::Tmpfs,
            path: installed.path.to_string_lossy().into_owned(),
            extra: Map::new(),
        });
        m.artifacts.mem.tiers.disk = None;
        commit(&self.store, &staging, &m).unwrap();
        m
    }

    fn with_disk(&self, name: Option<&str>, recipe: u8, seed: u8) -> Manifest {
        let mut m = self.snapshot(name, recipe, seed);
        let hot = self.store.shm_hot(&m.id);
        write_disk_tier(&self.store, &mut m, &hot).unwrap();
        m
    }
}

fn img(role: ImageRole, p: &Path) -> ImageRef {
    let bytes = std::fs::read(p).unwrap();
    ImageRef {
        role,
        path: p.to_string_lossy().into_owned(),
        sha256: Sha256Hex::of(&bytes),
        bytes: bytes.len() as u64,
        extra: Map::new(),
    }
}

fn host_for(m: &Manifest) -> HostFacts {
    let f = &m.fingerprint;
    HostFacts {
        vmm: f.vmm.clone(),
        host_kernel: f.host_kernel.clone(),
        cpu_fingerprint: f.cpu_fingerprint,
        arch: Arch::X86_64,
        assets_hash: f.assets_hash,
    }
}

fn now() -> Timestamp {
    "2026-12-10T00:00:00Z".parse().unwrap()
}

/// Counts hot-tier preparations and releases.
#[derive(Default)]
struct Counting {
    mounts: std::cell::Cell<u32>,
    prepared: RefCell<Vec<u64>>,
    released: RefCell<Vec<u64>>,
    refuse: bool,
}

impl HotEnv for Counting {
    fn mount(&self, _: &HotKind) -> Result<()> {
        self.mounts.set(self.mounts.get() + 1);
        Ok(())
    }
    fn prepare(&self, _: &HotKind, bytes: u64) -> Result<()> {
        assert!(self.mounts.get() > 0, "prepare before mount");
        if self.refuse {
            return Err(PropelError::CapacityExhausted {
                resource: "hugepages".into(),
                need: bytes,
                available: 0,
                retry_after_s: 1,
            });
        }
        self.prepared.borrow_mut().push(bytes);
        Ok(())
    }
    fn release(&self, _: &HotKind, bytes: u64) {
        self.released.borrow_mut().push(bytes);
    }
}

#[test]
fn commit_makes_a_snapshot_visible_and_findable() {
    let fx = Fx::new();
    assert!(list(&fx.store).unwrap().is_empty(), "no snapshots dir yet");
    let a = fx.snapshot(Some("lp"), 1, 1);
    let b = fx.snapshot(Some("lp"), 1, 2);
    let c = fx.snapshot(None, 2, 3);
    let ids: Vec<String> = list(&fx.store).unwrap().into_iter().map(|e| e.id).collect();
    assert_eq!(ids, [a.id.clone(), b.id.clone(), c.id.clone()], "oldest first");
    assert!(!fx.store.snapshots_dir().join(store::STAGING).join("x").exists());

    assert_eq!(load(&fx.store, &a.id).unwrap(), a);
    assert_eq!(find(&fx.store, &a.id).unwrap().id, a.id);
    assert_eq!(find(&fx.store, "lp").unwrap().id, b.id, "a name finds the newest");
    let prefix = &c.id[..24];
    assert_eq!(find(&fx.store, prefix).unwrap().id, c.id);
    assert_eq!(find(&fx.store, &prefix.to_lowercase()).unwrap().id, c.id);
    // `snp_` + 4 chars of a ULID timestamp is shared by all three.
    let e = find(&fx.store, &a.id[..8]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument, "{e}");
    assert!(e.to_string().contains("matches 3 snapshots"), "{e}");
    for missing in ["nope", "snp_ZZZZZZZZ", "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W", "../etc"] {
        assert_eq!(find(&fx.store, missing).unwrap_err().code(), ErrorCode::NotFound);
    }
    assert_eq!(load(&fx.store, "../x").unwrap_err().code(), ErrorCode::NotFound);
}

#[test]
fn a_dir_without_a_valid_manifest_is_listed_as_broken_and_never_found() {
    let fx = Fx::new();
    let m = fx.snapshot(Some("lp"), 1, 1);
    // ULIDs only order across milliseconds; within one the random part decides.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let torn = store::snapshot_id();
    std::fs::create_dir_all(fx.store.snapshot_dir(&torn)).unwrap();
    std::fs::create_dir_all(fx.store.snapshots_dir().join("not-a-snapshot")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let mut tampered = m.clone();
    tampered.id = store::snapshot_id();
    tampered.fingerprint.vcpus = 9; // fingerprint_hash no longer matches
    std::fs::create_dir_all(fx.store.snapshot_dir(&tampered.id)).unwrap();
    write_manifest(&fx.store, &tampered).unwrap();

    let entries = list(&fx.store).unwrap();
    assert_eq!(entries.len(), 3, "the non-id dir is ignored");
    assert!(matches!(entries[1].manifest, Err(PropelError::NotFound { .. })));
    assert!(
        entries[2]
            .manifest
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("fingerprint_hash")
    );
    let rows = rows(&fx.store, Some(&host_for(&m)), now()).unwrap();
    assert_eq!(rows[1].state, "broken");
    assert_eq!(rows[1].error.as_deref(), Some("no manifest"));
    assert_eq!(rows[1].eligible, Some(false));
    assert!(rows[2].error.as_deref().unwrap().contains("fingerprint_hash"));
    assert_eq!(find(&fx.store, "lp").unwrap().id, m.id);
    assert!(load(&fx.store, &tampered.id).is_err());
}

#[test]
fn ls_rows_report_tiers_and_eligibility() {
    let fx = Fx::new();
    let m = fx.with_disk(Some("lp"), 1, 1);
    let r = &rows(&fx.store, Some(&host_for(&m)), now()).unwrap()[0];
    assert_eq!(r.id, m.id);
    assert_eq!(r.name.as_deref(), Some("lp"));
    assert_eq!(r.state, "ready");
    assert_eq!(r.server, "paper 26.3 #273");
    assert_eq!(r.memory_mib, 2048);
    assert_eq!((r.hot, r.hot_kind.as_deref()), (HotState::Present, Some("tmpfs")));
    assert_eq!(r.disk.as_deref(), Some("ready"));
    assert!(r.disk_bytes.unwrap() > 0);
    assert_eq!(r.eligible, Some(true));
    let late: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
    assert_eq!(
        rows(&fx.store, Some(&host_for(&m)), late).unwrap()[0].eligible,
        Some(false)
    );
    assert_eq!(rows(&fx.store, None, now()).unwrap()[0].eligible, None);
    serde_json::to_value(r).unwrap();
}

#[test]
fn the_disk_tier_skips_zero_pages_and_recommits_the_manifest() {
    let fx = Fx::new();
    let mut m = fx.snapshot(None, 1, 1);
    let hot = fx.store.shm_hot(&m.id);
    let r = write_disk_tier(&fx.store, &mut m, &hot).unwrap();
    assert_eq!((r.stored_pages, r.total_pages), (3, 4), "page 1 is all zero");
    assert!(r.bytes > 0 && r.bytes < m.artifacts.mem.nonzero_bytes);
    let on_disk = load(&fx.store, &m.id).unwrap();
    assert_eq!(on_disk, m);
    let d = on_disk.artifacts.mem.tiers.disk.clone().unwrap();
    assert_eq!(d.state, DiskTierState::Ready);
    assert_eq!(d.format, crate::chunks::FORMAT);
    assert_eq!(d.compression, crate::chunks::COMPRESSION);
    assert_eq!(d.page_bytes, PAGE);
    assert_eq!(d.bytes, r.bytes);
    let dir = fx.store.snapshot_dir(&m.id);
    let index = std::fs::read(dir.join(store::MEM_INDEX)).unwrap();
    assert_eq!(d.index_sha256, Sha256Hex::of(&index));
    assert_eq!(
        std::fs::metadata(dir.join(store::MEM_CHUNKS)).unwrap().len(),
        r.bytes
    );
    assert!(disk_ready(&on_disk));
    // No temp file is left behind.
    assert!(children(&dir).iter().all(|p| !is_temp(&file_name(p))));

    // A memory file of the wrong size is refused and leaves no temp chunks.
    let short = fx.store.home.join("short");
    std::fs::write(&short, [1u8; 10]).unwrap();
    let e = write_disk_tier(&fx.store, &mut m, &short).unwrap_err();
    assert!(e.to_string().contains("the snapshot's memory is"), "{e}");
    assert!(children(&dir).iter().all(|p| !is_temp(&file_name(p))));
    let e = write_disk_tier(&fx.store, &mut m, &fx.store.home.join("none")).unwrap_err();
    assert!(e.to_string().contains("none"), "{e}");
}

#[test]
fn warm_rehydrates_an_evicted_hot_tier_byte_for_byte() {
    let fx = Fx::new();
    let mut m = fx.with_disk(Some("lp"), 1, 5);
    let hot = fx.store.shm_hot(&m.id);
    let want = std::fs::read(&hot).unwrap();
    std::fs::remove_file(&hot).unwrap();
    assert_eq!(hot_state(&m), HotState::Missing);
    assert!(!is_lost(&m), "the disk tier can restore it");

    let env = Counting::default();
    let r = warm(&fx.store, &mut m, &HotKind::Tmpfs, &env, true).unwrap();
    assert!(r.rehydrated);
    assert_eq!(r.verified_chunks, 3);
    assert!(r.timings_ms["warm"] >= 0.0 && r.timings_ms.contains_key("verify"));
    assert_eq!(r.hot.kind, HotKind::Tmpfs);
    assert_eq!(std::fs::read(&hot).unwrap(), want);
    assert_eq!(*env.prepared.borrow(), [want.len() as u64]);
    assert_eq!(hot_state(&m), HotState::Present);
    assert_eq!(load(&fx.store, &m.id).unwrap(), m);
    assert!(
        children(hot.parent().unwrap())
            .iter()
            .all(|p| !is_temp(&file_name(p)))
    );

    // Warm again: already hot, so it only verifies.
    let r = warm(&fx.store, &mut m, &HotKind::Tmpfs, &env, false).unwrap();
    assert!(!r.rehydrated);
    assert_eq!(r.verified_chunks, 3);
    assert!(r.timings_ms.contains_key("verify_chunks") && !r.timings_ms.contains_key("warm"));
    assert_eq!(env.prepared.borrow().len(), 1);
}

#[test]
fn warm_moves_a_recorded_hot_tier_of_another_kind() {
    let fx = Fx::new();
    let mut m = fx.with_disk(None, 1, 5);
    let old = fx.store.shm_hot(&m.id);
    // Recorded as tmpfs but the file is the wrong size: rehydrate where the caller asks.
    std::fs::write(&old, b"short").unwrap();
    let mut other = m.artifacts.mem.tiers.hot.clone().unwrap();
    other.kind = HotKind::from("ramfs");
    other.path = fx.store.run.join("elsewhere.mem").to_string_lossy().into_owned();
    std::fs::write(&other.path, b"x").unwrap();
    m.artifacts.mem.tiers.hot = Some(other.clone());
    let env = Counting::default();
    let r = warm(&fx.store, &mut m, &HotKind::Tmpfs, &env, false).unwrap();
    assert!(r.rehydrated);
    assert!(
        !Path::new(&other.path).exists(),
        "the stale record's file is removed"
    );
    assert_eq!(*env.released.borrow(), [1]);
    assert_eq!(
        m.artifacts.mem.tiers.hot.as_ref().unwrap().path,
        old.to_string_lossy()
    );
}

/// Spec IT-11: a corrupted chunk fails with `restore_failed` naming the chunk and its offset,
/// and leaves no partial hot file.
#[test]
fn warm_names_the_corrupt_chunk() {
    let fx = Fx::new();
    let mut m = fx.with_disk(None, 1, 5);
    let hot = fx.store.shm_hot(&m.id);
    std::fs::remove_file(&hot).unwrap();
    let dir = fx.store.snapshot_dir(&m.id);
    let index = ChunkIndex::from_json(&std::fs::read(dir.join(store::MEM_INDEX)).unwrap()).unwrap();
    let victim = &index.pages[1];
    let chunks = dir.join(store::MEM_CHUNKS);
    let mut bytes = std::fs::read(&chunks).unwrap();
    bytes[(victim.off + victim.len / 2) as usize] ^= 0xff;
    crate::fsx::chmod(&chunks, 0o644).unwrap();
    std::fs::write(&chunks, &bytes).unwrap();

    let env = Counting::default();
    let e = warm(&fx.store, &mut m, &HotKind::Tmpfs, &env, false).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RestoreFailed);
    let msg = e.to_string();
    assert!(
        msg.contains(&format!(
            "chunk {} (mem.chunks offset {})",
            victim.idx, victim.off
        )),
        "{msg}"
    );
    assert!(!hot.exists());
    assert!(children(hot.parent().unwrap()).is_empty(), "no partial hot file");
    assert_eq!(
        *env.released.borrow(),
        [m.artifacts.mem.bytes],
        "pages handed back"
    );
    assert_eq!(load(&fx.store, &m.id).unwrap(), m, "manifest untouched");
}

#[test]
fn warm_refuses_what_it_cannot_trust() {
    let fx = Fx::new();
    // Memory-only and evicted: lost.
    let mut lost = fx.snapshot(None, 1, 1);
    std::fs::remove_file(fx.store.shm_hot(&lost.id)).unwrap();
    assert!(is_lost(&lost));
    let e = warm(&fx.store, &mut lost, &HotKind::Tmpfs, &PlainDirs, false).unwrap_err();
    assert!(e.to_string().contains("memory-only"), "{e}");

    // A tampered index.
    let mut m = fx.with_disk(None, 2, 1);
    std::fs::remove_file(fx.store.shm_hot(&m.id)).unwrap();
    let ix = fx.store.snapshot_dir(&m.id).join(store::MEM_INDEX);
    crate::fsx::chmod(&ix, 0o644).unwrap();
    std::fs::write(&ix, b"{}").unwrap();
    let e = warm(&fx.store, &mut m, &HotKind::Tmpfs, &PlainDirs, false).unwrap_err();
    assert!(e.to_string().contains("the manifest says"), "{e}");
    // …or a missing one.
    std::fs::remove_file(&ix).unwrap();
    let e = warm(&fx.store, &mut m, &HotKind::Tmpfs, &PlainDirs, false).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RestoreFailed);
    // An index that matches the manifest but describes another size.
    let mut m2 = fx.with_disk(None, 3, 1);
    std::fs::remove_file(fx.store.shm_hot(&m2.id)).unwrap();
    m2.artifacts.mem.bytes += 1;
    let e = warm(&fx.store, &mut m2, &HotKind::Tmpfs, &PlainDirs, false).unwrap_err();
    assert!(e.to_string().contains("describes"), "{e}");
    m2.artifacts.mem.bytes -= 1;
    // Missing chunks file.
    std::fs::remove_file(fx.store.snapshot_dir(&m2.id).join(store::MEM_CHUNKS)).unwrap();
    let e = warm(&fx.store, &mut m2, &HotKind::Tmpfs, &PlainDirs, false).unwrap_err();
    assert!(e.to_string().contains(store::MEM_CHUNKS), "{e}");

    // A capacity refusal surfaces as-is.
    let mut m3 = fx.with_disk(None, 4, 1);
    std::fs::remove_file(fx.store.shm_hot(&m3.id)).unwrap();
    let env = Counting {
        refuse: true,
        ..Default::default()
    };
    let e = warm(&fx.store, &mut m3, &HotKind::Tmpfs, &env, false).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);

    // A corrupted image fails the full verification, even when hot.
    let mut m4 = fx.with_disk(None, 5, 1);
    let server = m4.artifacts.images[1].path.clone();
    std::fs::write(&server, [0u8; 64]).unwrap();
    let e = warm(&fx.store, &mut m4, &HotKind::Tmpfs, &PlainDirs, true).unwrap_err();
    assert!(e.to_string().contains("server image"), "{e}");
}

#[test]
fn verify_files_lists_every_problem() {
    let fx = Fx::new();
    let m = fx.snapshot(None, 1, 1);
    assert!(verify_files(&fx.store, &m).is_empty());
    let mut bad = m.clone();
    bad.artifacts.vmstate.bytes = 99;
    bad.artifacts.images[0].sha256 = Sha256Hex([0; 32]);
    bad.artifacts.images[1].path = "/nonexistent/server.ext4".into();
    let p = verify_files(&fx.store, &bad);
    assert_eq!(p.len(), 3, "{p:?}");
    assert!(p[0].contains("is not 99 bytes"));
    assert!(p[1].contains("rootfs image") && p[1].contains("the manifest says"));
    assert!(p[2].contains("/nonexistent/server.ext4"));
}

#[test]
fn rm_removes_the_manifest_hot_file_and_dir() {
    let fx = Fx::new();
    let m = fx.with_disk(Some("lp"), 1, 1);
    let keep = fx.snapshot(Some("other"), 2, 1);
    let hot = fx.store.shm_hot(&m.id);
    let env = Counting::default();
    let (id, freed) = rm(&fx.store, "lp", &env).unwrap();
    assert_eq!(id, m.id);
    assert!(freed > m.artifacts.mem.bytes);
    assert!(!hot.exists() && !fx.store.snapshot_dir(&m.id).exists());
    assert_eq!(*env.released.borrow(), [m.artifacts.mem.bytes]);
    assert_eq!(rm(&fx.store, "lp", &env).unwrap_err().code(), ErrorCode::NotFound);
    assert_eq!(find(&fx.store, "other").unwrap().id, keep.id);
    // A torn dir (no manifest) is removable by `remove`.
    let torn = store::snapshot_id();
    std::fs::create_dir_all(fx.store.snapshot_dir(&torn)).unwrap();
    remove(&fx.store, &torn, None, &env).unwrap();
    assert!(!fx.store.snapshot_dir(&torn).exists());
}

fn reasons(r: &PruneReport) -> Vec<(String, PruneReason)> {
    let mut v: Vec<_> = r.removed.iter().map(|p| (p.what.clone(), p.reason)).collect();
    v.sort();
    v
}

#[test]
fn prune_always_collects_leftovers_broken_lost_and_unreferenced() {
    let fx = Fx::new();
    let s = &fx.store;
    let live = fx.with_disk(Some("live"), 1, 1);
    let lost = fx.snapshot(Some("lost"), 2, 1);
    std::fs::remove_file(s.shm_hot(&lost.id)).unwrap();
    let mut invalid = fx.with_disk(Some("bad"), 3, 1);
    invalid.state = SnapshotState::Invalid;
    write_manifest(s, &invalid).unwrap();
    let torn = store::snapshot_id();
    std::fs::create_dir_all(s.snapshot_dir(&torn)).unwrap();
    std::fs::write(s.snapshot_dir(&torn).join(store::VMSTATE), b"x").unwrap();
    // Leftovers of interrupted operations.
    let staging = s.snapshot_staging("op_A");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("vmstate"), b"12345").unwrap();
    std::fs::create_dir_all(s.shm_staging("op_B")).unwrap();
    std::fs::write(s.image_tmp("op_C"), b"scratch").unwrap();
    std::fs::write(s.blobs_dir().join(".blob.1-0.tmp"), b"t").unwrap();
    std::fs::write(s.snapshot_dir(&live.id).join(".manifest.json.1-0.tmp"), b"t").unwrap();
    // An orphan hot file and unreferenced store entries.
    std::fs::create_dir_all(s.hugetlbfs()).unwrap();
    std::fs::write(s.hugetlb_hot("snp_ORPHAN"), [1u8; 3]).unwrap();
    std::fs::write(s.image(&Digest([9; 32])), b"old image").unwrap();
    std::fs::write(s.images_dir().join("README"), b"not ours").unwrap();
    std::fs::write(s.blob(&Sha256Hex([9; 32])), b"old blob").unwrap();
    std::fs::write(s.blobs_dir().join("not-a-digest"), b"kept").unwrap();
    std::fs::create_dir_all(s.recipe_dir(&Digest([9; 32]))).unwrap();

    // Dry run: everything is reported, nothing is touched.
    let env = Counting::default();
    let req = PruneRequest {
        dry_run: true,
        ..Default::default()
    };
    let dry = prune(s, &req, None, now(), &env).unwrap();
    assert!(dry.dry_run);
    assert!(staging.exists() && s.snapshot_dir(&lost.id).exists() && s.hugetlb_hot("snp_ORPHAN").exists());
    assert!(env.released.borrow().is_empty());

    let r = prune(s, &PruneRequest::default(), None, now(), &env).unwrap();
    assert_eq!(reasons(&r), reasons(&dry));
    assert_eq!(r.freed_bytes, dry.freed_bytes);
    assert_eq!(r.kept, std::slice::from_ref(&live.id));
    let h = |d: u8| Digest([d; 32]).hex();
    let mut want = vec![
        (torn.clone(), PruneReason::Broken),
        (lost.id.clone(), PruneReason::Lost),
        (invalid.id.clone(), PruneReason::Invalid),
        ("snapshots/.staging/op_A".to_owned(), PruneReason::Leftover),
        ("shm/staging/op_B".to_owned(), PruneReason::Leftover),
        ("images/.tmp-op_C.ext4".to_owned(), PruneReason::Leftover),
        ("blobs/sha256/.blob.1-0.tmp".to_owned(), PruneReason::Leftover),
        (
            format!("snapshots/{}/.manifest.json.1-0.tmp", live.id),
            PruneReason::Leftover,
        ),
        ("hugetlbfs/snp_ORPHAN.mem".to_owned(), PruneReason::OrphanHot),
        (format!("images/sha256-{}.ext4", h(9)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.ext4", h(2)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.json", h(2)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.ext4", h(3)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.json", h(3)), PruneReason::Unreferenced),
        (format!("blobs/sha256/{}", h(9)), PruneReason::Unreferenced),
        (format!("blobs/sha256/{}", h(2)), PruneReason::Unreferenced),
        (format!("blobs/sha256/{}", h(3)), PruneReason::Unreferenced),
        (format!("recipes/sha256-{}", h(9)), PruneReason::Unreferenced),
        (format!("recipes/sha256-{}", h(2)), PruneReason::Unreferenced),
        (format!("recipes/sha256-{}", h(3)), PruneReason::Unreferenced),
    ];
    want.sort();
    assert_eq!(reasons(&r), want);
    assert_eq!(r.freed_bytes, r.removed.iter().map(|p| p.bytes).sum::<u64>());
    assert!(
        r.freed_bytes > invalid.artifacts.mem.bytes,
        "the invalid snapshot's hot file"
    );
    assert_eq!(r.to_api().removed.len(), want.len());

    // Everything listed is gone; what's live stays.
    for gone in [
        staging.clone(),
        s.shm_staging("op_B"),
        s.image_tmp("op_C"),
        s.snapshot_dir(&torn),
        s.snapshot_dir(&lost.id),
        s.snapshot_dir(&invalid.id),
        s.shm_hot(&invalid.id),
        s.hugetlb_hot("snp_ORPHAN"),
        s.image(&Digest([9; 32])),
        s.blob(&Sha256Hex([9; 32])),
    ] {
        assert!(!gone.exists(), "{} survived", gone.display());
    }
    assert_eq!(find(s, "live").unwrap(), live);
    assert!(s.shm_hot(&live.id).exists());
    assert!(s.image(&Digest([1; 32])).exists() && s.image_meta(&Digest([1; 32])).exists());
    assert!(s.blob(&Sha256Hex([1; 32])).exists());
    assert!(s.recipe_dir(&Digest([1; 32])).exists());
    assert!(s.images_dir().join("README").exists());
    assert!(s.blobs_dir().join("not-a-digest").exists());
    // The invalid snapshot's and the orphan's hot files handed their pages back.
    let mut released = env.released.borrow().clone();
    released.sort();
    assert_eq!(released, [3, invalid.artifacts.mem.bytes]);

    // A second prune finds nothing.
    let again = prune(s, &PruneRequest::default(), None, now(), &env).unwrap();
    assert!(again.removed.is_empty(), "{:?}", again.removed);
    assert_eq!(again.freed_bytes, 0);
}

#[test]
fn prune_flags_remove_expired_stale_superseded_and_corrupt() {
    let fx = Fx::new();
    let s = &fx.store;
    let a1 = fx.with_disk(Some("a"), 1, 1);
    let a2 = fx.with_disk(Some("a"), 1, 2);
    let a3 = fx.with_disk(Some("a"), 1, 3);
    let u1 = fx.with_disk(None, 2, 1);
    let u2 = fx.with_disk(None, 2, 2);
    let host = host_for(&a1);

    // Nothing without flags.
    let r = prune(s, &PruneRequest::default(), Some(&host), now(), &PlainDirs).unwrap();
    assert!(r.removed.is_empty(), "{:?}", r.removed);

    let req = PruneRequest {
        keep_last: Some(1),
        ..Default::default()
    };
    let r = prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    let mut want = vec![
        (a1.id.clone(), PruneReason::Superseded),
        (a2.id.clone(), PruneReason::Superseded),
        (u1.id.clone(), PruneReason::Superseded),
    ];
    want.sort();
    assert_eq!(reasons(&r), want);
    assert_eq!(
        r.removed[0].detail.as_deref().map(|d| d.starts_with("name")),
        Some(true)
    );
    let mut kept = r.kept.clone();
    kept.sort();
    let mut want_kept = vec![a3.id.clone(), u2.id.clone()];
    want_kept.sort();
    assert_eq!(kept, want_kept);
    assert!(s.image(&Digest([1; 32])).exists(), "a3 still uses the image");

    // --verify catches a corrupt chunk; a corrupt image is caught first.
    let dir = s.snapshot_dir(&a3.id);
    let chunks = dir.join(store::MEM_CHUNKS);
    let mut b = std::fs::read(&chunks).unwrap();
    b[0] ^= 1;
    crate::fsx::chmod(&chunks, 0o644).unwrap();
    std::fs::write(&chunks, &b).unwrap();
    let req = PruneRequest {
        verify: true,
        dry_run: true,
        ..Default::default()
    };
    let r = prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    let snaps: Vec<_> = reasons(&r)
        .into_iter()
        .filter(|(w, _)| w.starts_with("snp_"))
        .collect();
    assert_eq!(snaps, [(a3.id.clone(), PruneReason::Corrupt)]);
    assert!(
        r.removed.iter().any(|p| p.what.starts_with("images/")),
        "a3 was recipe 1's last user, so its image would go too"
    );
    let detail = |r: &PruneReport, id: &str| {
        r.removed
            .iter()
            .find(|p| p.what == id)
            .unwrap()
            .detail
            .clone()
            .unwrap()
    };
    assert!(detail(&r, &a3.id).contains("chunk 0"), "{:?}", r.removed);
    std::fs::write(&u2.artifacts.images[1].path, b"tampered").unwrap();
    let r = prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    assert!(
        detail(&r, &u2.id).contains("server image"),
        "{}",
        detail(&r, &u2.id)
    );

    // --stale needs the host; with it, a fingerprint mismatch is stale.
    let mut other = host.clone();
    other.cpu_fingerprint = Digest([0xee; 32]);
    let req = PruneRequest {
        stale: true,
        dry_run: true,
        ..Default::default()
    };
    assert!(
        prune(s, &req, None, now(), &PlainDirs)
            .unwrap()
            .removed
            .is_empty()
    );
    let r = prune(s, &req, Some(&other), now(), &PlainDirs).unwrap();
    let stale: Vec<_> = r.removed.iter().filter(|p| p.what.starts_with("snp_")).collect();
    assert_eq!(stale.len(), 2);
    assert!(stale.iter().all(|p| p.reason == PruneReason::Stale));
    assert!(
        stale[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("fingerprint.cpu_fingerprint")
    );

    // --expired.
    let late: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
    let req = PruneRequest {
        expired: true,
        ..Default::default()
    };
    assert!(
        prune(s, &req, Some(&host), now(), &PlainDirs)
            .unwrap()
            .removed
            .is_empty()
    );
    let r = prune(s, &req, Some(&host), late, &PlainDirs).unwrap();
    assert!(r.removed.iter().any(|p| p.reason == PruneReason::Expired));
    assert!(r.kept.is_empty());
    assert!(list(s).unwrap().is_empty());
    // With no snapshot left, every image, blob and recipe goes too.
    assert!(children(&s.images_dir()).is_empty());
    assert!(children(&s.blobs_dir()).is_empty());
    assert!(children(&s.recipes_dir()).is_empty());
}

#[test]
fn prune_keeps_every_blob_when_a_live_recipe_record_is_unreadable() {
    let fx = Fx::new();
    let s = &fx.store;
    let m = fx.snapshot(None, 1, 1);
    std::fs::write(
        s.recipe_dir(&m.fingerprint.recipe_hash).join("lock.json"),
        b"not json",
    )
    .unwrap();
    std::fs::write(s.blob(&Sha256Hex([7; 32])), b"x").unwrap();
    let r = prune(s, &PruneRequest::default(), None, now(), &PlainDirs).unwrap();
    assert!(r.removed.is_empty(), "{:?}", r.removed);
    assert!(s.blob(&Sha256Hex([7; 32])).exists());
}

#[test]
fn helpers() {
    let fx = Fx::new();
    assert_eq!(disk_usage(&fx.store.home.join("missing")), 0);
    let d = fx.store.home.join("d/e");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("f"), [0u8; 10]).unwrap();
    std::fs::write(fx.store.home.join("d/g"), [0u8; 5]).unwrap();
    assert_eq!(disk_usage(&fx.store.home.join("d")), 15);
    remove_path(&fx.store.home.join("d")).unwrap();
    remove_path(&fx.store.home.join("d")).unwrap();
    assert!(is_temp(".x.tmp") && !is_temp("x.tmp") && !is_temp(".x"));
    let mut out = HashSet::new();
    sha256_values(
        &serde_json::json!({"sha256": "a", "x": [{"sha256": "b"}, {"sha256": 3}], "y": {"z": {"sha256": "c"}}}),
        &mut out,
    );
    let mut v: Vec<_> = out.into_iter().collect();
    v.sort();
    assert_eq!(v, ["a", "b", "c"]);
    assert_eq!(
        hot_path(&fx.store, &HotKind::Hugetlbfs, "snp_X"),
        fx.store.hugetlb_hot("snp_X")
    );
    assert_eq!(
        hot_path(&fx.store, &HotKind::Tmpfs, "snp_X"),
        fx.store.shm_hot("snp_X")
    );
    let mut m = crate::manifest::tests::sample();
    m.artifacts.mem.tiers.hot = None;
    m.artifacts.mem.tiers.disk = None;
    assert_eq!(hot_state(&m), HotState::None);
    assert!(is_lost(&m));
    assert_eq!(snapshot_bytes(&fx.store, &m), 0);
}
