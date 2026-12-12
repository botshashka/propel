use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit::{self, ID};
use propel_proto::ErrorCode;

fn no() -> AtomicBool {
    AtomicBool::new(false)
}

#[test]
fn pushes_every_object_manifest_last_and_records_the_remote_tier() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    let (now, r) = push(&s, &cfg, &m, ID, &no()).unwrap();
    let prefix = snapshot_prefix(&cfg, &local.fingerprint_hash, ID);
    assert_eq!(r.key_prefix, prefix);
    assert_eq!(
        r.uploaded,
        [
            "vmstate",
            "mem.index.json",
            "mem.chunks",
            "boot.log",
            "manifest.json"
        ]
    );
    assert!(!r.already && r.skipped.is_empty() && r.bytes > 0);
    let puts: Vec<String> = m
        .log()
        .into_iter()
        .filter(|l| l.method == "PUT")
        .map(|l| l.key)
        .collect();
    assert_eq!(
        puts.last().unwrap(),
        &format!("{prefix}/manifest.json"),
        "the manifest last"
    );

    let tier = now.artifacts.mem.tiers.remote.clone().unwrap();
    assert_eq!(tier.state, RemoteTierState::Ready);
    assert_eq!(tier.store, "https://objects.example.com/bkt");
    assert_eq!(tier.key_prefix, prefix);
    assert_eq!(
        tier.index_sha256,
        local.artifacts.mem.tiers.disk.as_ref().unwrap().index_sha256
    );
    let chunks = m.object(&format!("{prefix}/mem.chunks")).unwrap();
    assert_eq!(tier.chunks_sha256, Sha256Hex::of(&chunks));
    assert_eq!(tier.bytes, chunks.len() as u64);
    assert!(!tier.public);
    // Committed locally: the disk tier stays, the remote one is added.
    let reloaded = snapshots::load(&s, ID).unwrap();
    assert_eq!(reloaded, now);
    assert!(snapshots::disk_ready(&reloaded));
    assert!(pushed_to(&reloaded, &cfg));

    // The remote manifest: the remote tier only, and a valid manifest (fingerprint intact).
    let rm = Manifest::from_json(&m.object(&format!("{prefix}/manifest.json")).unwrap()).unwrap();
    assert_eq!(rm.artifacts.mem.tiers.hot, None);
    assert_eq!(rm.artifacts.mem.tiers.disk, None);
    assert_eq!(rm.artifacts.mem.tiers.remote, Some(tier));
    assert_eq!(rm.fingerprint_hash, local.fingerprint_hash);
}

#[test]
fn a_second_push_sends_nothing() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    push(&s, &testkit::cfg(), &m, ID, &no()).unwrap();
    m.clear_log();
    let (_, r) = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap();
    assert!(r.already && r.uploaded.is_empty());
    assert!(m.log().is_empty());
}

#[test]
fn an_interrupted_push_resumes_and_never_overwrites() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    // An earlier push uploaded the first two objects, then stopped.
    let local = snapshots::load(&s, ID).unwrap();
    let prefix = snapshot_prefix(&cfg, &local.fingerprint_hash, ID);
    let dir = s.snapshot_dir(ID);
    for name in ["vmstate", "mem.index.json"] {
        super::super::put_bytes(
            &m,
            &format!("{prefix}/{name}"),
            &std::fs::read(dir.join(name)).unwrap(),
        )
        .unwrap();
    }
    m.clear_log();
    let (_, r) = push(&s, &cfg, &m, ID, &no()).unwrap();
    assert_eq!(r.skipped, ["vmstate", "mem.index.json"]);
    assert_eq!(r.uploaded, ["mem.chunks", "boot.log", "manifest.json"]);
    assert!(
        !m.log()
            .iter()
            .any(|l| l.method == "PUT" && l.key.ends_with("/vmstate"))
    );
}

#[test]
fn an_object_of_another_size_is_never_overwritten() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    let prefix = snapshot_prefix(&cfg, &local.fingerprint_hash, ID);
    super::super::put_bytes(&m, &format!("{prefix}/vmstate"), b"someone else's").unwrap();
    let e = push(&s, &cfg, &m, ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteStoreFailed);
    assert!(e.to_string().contains("never overwritten"), "{e}");
    assert_eq!(m.object(&format!("{prefix}/vmstate")).unwrap(), b"someone else's");
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_none(),
        "nothing recorded"
    );
}

#[test]
fn a_remote_manifest_already_there_is_adopted_only_if_it_is_this_snapshot() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let (_d2, other) = testkit::store();
    testkit::commit(&other);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    // Another host pushed the same snapshot: this one records it, uploading nothing.
    push(&other, &cfg, &m, ID, &no()).unwrap();
    m.clear_log();
    let (now, r) = push(&s, &cfg, &m, ID, &no()).unwrap();
    assert_eq!(r.skipped, ["manifest.json"]);
    assert!(r.uploaded.is_empty());
    assert!(!m.log().iter().any(|l| l.method == "PUT"));
    assert!(pushed_to(&now, &cfg));

    // A manifest there that describes something else: refused.
    let (_d3, third) = testkit::store();
    let mut changed = testkit::commit(&third);
    changed.artifacts.vmstate.sha256 = Sha256Hex([9; 32]);
    snapshots::write_manifest(&third, &changed).unwrap();
    let e = push(&third, &cfg, &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("different snapshot"), "{e}");
}

#[test]
fn store_failures_are_remote_store_failed_and_leave_the_snapshot_local() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    m.set_outage(true);
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteStoreFailed);
    assert!(e.to_string().contains("checking the remote manifest"), "{e}");
    m.set_outage(false);
    m.refuse_puts(Some(503));
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("uploading vmstate"), "{e}");
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_none()
    );
    m.refuse_puts(None);
    push(&s, &testkit::cfg(), &m, ID, &no()).unwrap();
}

#[test]
fn only_a_ready_disk_tier_is_pushed() {
    let (_d, s) = testkit::store();
    let mut local = testkit::commit(&s);
    snapshots::mark_disk_pending(&mut local);
    snapshots::write_manifest(&s, &local).unwrap();
    let m = MemStore::new();
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("still being written"), "{e}");
    local.artifacts.mem.tiers.disk = None;
    snapshots::write_manifest(&s, &local).unwrap();
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("no ready disk tier"), "{e}");
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(m.keys().is_empty());
    let e = push(&s, &testkit::cfg(), &m, "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X", &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::NotFound);
}

#[test]
fn a_snapshot_without_a_boot_log_pushes_without_one() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    std::fs::remove_file(s.snapshot_dir(ID).join(store::BOOT_LOG)).unwrap();
    let (_, r) = push(&s, &testkit::cfg(), &MemStore::new(), ID, &no()).unwrap();
    assert_eq!(
        r.uploaded,
        ["vmstate", "mem.index.json", "mem.chunks", "manifest.json"]
    );
    // Any other file missing is an error.
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    std::fs::remove_file(s.snapshot_dir(ID).join(store::VMSTATE)).unwrap();
    let e = push(&s, &testkit::cfg(), &MemStore::new(), ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal, "{e}");
}

#[test]
fn a_cancelled_push_stops_between_objects() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    let e = push(&s, &testkit::cfg(), &m, ID, &AtomicBool::new(true)).unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert!(m.keys().is_empty());
}
