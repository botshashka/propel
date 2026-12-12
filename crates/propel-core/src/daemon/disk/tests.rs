use super::*;
use crate::manifest::Manifest;
use std::time::Duration;

const MIB: u64 = 1 << 20;

struct Fx {
    _dir: tempfile::TempDir,
    store: Store,
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(&dir.path().join("home"), &dir.path().join("run"));
        Fx { _dir: dir, store }
    }

    /// A committed snapshot with a pending disk tier over a hot file of `mib` MiB.
    fn pending(&self, id: &str, mib: u64) -> Manifest {
        let mut m = crate::manifest::tests::sample_in(&self.store);
        m.id = id.into();
        let hot = self.store.hot_path(&crate::manifest::HotKind::Tmpfs, id);
        std::fs::create_dir_all(hot.parent().unwrap()).unwrap();
        let mut body = vec![0u8; (mib * MIB) as usize];
        body[0] = 7;
        body[(mib * MIB) as usize - 1] = 9;
        std::fs::write(&hot, body).unwrap();
        m.artifacts.mem.bytes = mib * MIB;
        let h = m.artifacts.mem.tiers.hot.as_mut().unwrap();
        h.kind = crate::manifest::HotKind::Tmpfs;
        h.path = hot.to_string_lossy().into_owned();
        snapshots::mark_disk_pending(&mut m);
        std::fs::create_dir_all(self.store.snapshot_dir(id)).unwrap();
        snapshots::write_manifest(&self.store, &m).unwrap();
        m
    }

    fn load(&self, id: &str) -> Manifest {
        snapshots::load(&self.store, id).unwrap()
    }
}

const A: &str = "snp_01JQ7Z0000000000000000000A";
const B: &str = "snp_01JQ7Z0000000000000000000B";

#[test]
fn a_pending_disk_tier_is_written_in_the_background() {
    let fx = Fx::new();
    fx.pending(A, 4);
    let jobs = DiskJobs::new(fx.store.clone(), true);
    jobs.start(A);
    jobs.start(A); // already running (or done): no second job
    jobs.wait();
    let m = fx.load(A);
    assert!(snapshots::disk_ready(&m), "{:?}", m.artifacts.mem.tiers.disk);
    snapshots::verify_chunks(&fx.store, &m).unwrap();
    assert_eq!(jobs.pending(), 0);
    // A job that fails (nothing pending any more) just ends.
    jobs.start(A);
    jobs.wait();
    assert!(format!("{jobs:?}").contains("DiskJobs"));
}

#[test]
fn resume_starts_every_pending_tier_whose_hot_file_is_there() {
    let fx = Fx::new();
    fx.pending(A, 2);
    let gone = fx.pending(B, 2);
    std::fs::remove_file(&gone.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    // A snapshot dir without a manifest is skipped.
    std::fs::create_dir_all(fx.store.snapshot_dir("snp_01JQ7Z0000000000000000000C")).unwrap();
    let jobs = DiskJobs::new(fx.store.clone(), false);
    assert_eq!(jobs.resume(), 1);
    jobs.wait();
    assert!(snapshots::disk_ready(&fx.load(A)));
    assert!(snapshots::disk_pending(&fx.load(B)));
    assert_eq!(jobs.resume(), 0, "nothing left to resume");
}

#[test]
fn cancelling_stops_a_job_and_leaves_it_pending() {
    let fx = Fx::new();
    fx.pending(A, 256);
    fx.pending(B, 256);
    let jobs = DiskJobs::new(fx.store.clone(), false);
    jobs.start(A);
    jobs.start(B);
    std::thread::sleep(Duration::from_millis(5));
    jobs.cancel(A);
    jobs.cancel("snp_01JQ7Z0000000000000000000Z"); // no such job
    assert!(snapshots::disk_pending(&fx.load(A)));
    let dir = fx.store.snapshot_dir(A);
    assert!(!dir.join(crate::store::MEM_CHUNKS).exists());
    let cancelled = jobs.cancel_all();
    assert!(cancelled.len() <= 1, "{cancelled:?}");
    assert_eq!(jobs.pending(), 0);
    // Either it finished before the cancel, or it is still pending for the next start.
    let b = fx.load(B);
    assert!(snapshots::disk_pending(&b) || snapshots::disk_ready(&b));
    assert_eq!(jobs.resume(), u32::from(snapshots::disk_pending(&b)) + 1);
    jobs.wait();
    assert!(snapshots::disk_ready(&fx.load(A)) && snapshots::disk_ready(&fx.load(B)));
}

#[test]
fn a_disk_tier_being_written_counts_as_pending_and_keeps_the_daemon_busy() {
    let fx = Fx::new();
    fx.pending(A, 2);
    // Hold the tier lock: the job writes its chunks, then waits to commit them.
    let held = crate::fsx::lock_file(&snapshots::tier_lock_path(&fx.store, A), true)
        .unwrap()
        .unwrap();
    let jobs = DiskJobs::new(fx.store.clone(), false);
    jobs.start(A);
    for _ in 0..10 {
        assert_eq!(jobs.pending(), 1);
        // What the supervisor's `busy` sees with no instance and no build: busy, so idle exit
        // (and --idle-poweroff after it) waits for the compression.
        assert!(crate::daemon::busy_with(0, 0, jobs.pending()));
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(held);
    jobs.wait();
    assert_eq!(jobs.pending(), 0);
    assert!(!crate::daemon::busy_with(0, 0, jobs.pending()));
    assert!(snapshots::disk_ready(&fx.load(A)));
}
