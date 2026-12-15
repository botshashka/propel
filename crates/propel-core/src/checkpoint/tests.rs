use super::*;
use crate::digest::Sha256Hex;
use propel_proto::ErrorCode;
use serde_json::Map;

#[test]
fn a_request_is_checked_before_anything_is_looked_up() {
    check_request(&CheckpointRequest::default()).unwrap();
    let named = CheckpointRequest {
        name: Some("midgame".into()),
        spawn: MAX_SPAWN_COUNT,
        ..CheckpointRequest::default()
    };
    check_request(&named).unwrap();
    for bad in ["Midgame", "snp_x", "", "-x"] {
        let r = CheckpointRequest {
            name: Some(bad.into()),
            ..CheckpointRequest::default()
        };
        assert_eq!(
            check_request(&r).unwrap_err().code(),
            ErrorCode::InvalidArgument,
            "{bad}"
        );
    }
    let many = CheckpointRequest {
        spawn: MAX_SPAWN_COUNT + 1,
        ..CheckpointRequest::default()
    };
    let e = check_request(&many).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("spawn"), "{e}");
}

#[test]
fn a_volume_backed_instance_is_refused_as_durable_ineligible() {
    let e = volume_refused("ins_1", "survival");
    assert_eq!(e.code(), ErrorCode::DurableIneligible);
    assert_eq!(e.http_status(), 409);
    let s = e.to_string();
    assert!(s.contains("survival") && s.contains("hibernate"), "{s}");
}

#[test]
fn automatic_names_take_the_lowest_free_number_after_the_parents_name() {
    assert_eq!(auto_name(Some("lobby"), []), "lobby-snap-1");
    assert_eq!(
        auto_name(Some("lobby"), ["lobby", "lobby-snap-1", "lobby-snap-3"]),
        "lobby-snap-2"
    );
    // Never the parent's own name, whatever else is taken.
    assert_ne!(auto_name(Some("lobby"), ["lobby-snap-1"]), "lobby");
    assert_eq!(auto_name(None, ["snap-1"]), "snap-2");
    assert_eq!(auto_name(Some(""), []), "snap-1");
    // A checkpoint of a checkpoint counts on from the base.
    assert_eq!(auto_name(Some("lobby-snap-1"), ["lobby-snap-1"]), "lobby-snap-2");
    assert_eq!(auto_name(Some("lobby-snap-x"), []), "lobby-snap-x-snap-1");
    assert_eq!(auto_name(Some("lobby-snap-"), []), "lobby-snap-snap-1");
    // A long parent is cut (and a cut that ends in a separator trimmed) to stay a valid name.
    let long = format!("{}-{}", "a".repeat(50), "b".repeat(12));
    let n = auto_name(Some(&long), []);
    assert!(n.len() <= 63, "{n}");
    assert!(n.ends_with("-snap-1") && !n.contains("--"), "{n}");
    crate::recipe::validate_snapshot_name(&n).unwrap();
    let cut_at_dash = format!("{}-xxxxxxxx", "a".repeat(56));
    let n = auto_name(Some(&cut_at_dash), []);
    assert_eq!(n, format!("{}-snap-1", "a".repeat(56)));
    crate::recipe::validate_snapshot_name(&n).unwrap();
}

#[test]
fn nobody_is_online_once_the_status_says_zero_or_says_nothing() {
    assert!(nobody_online(&json!({"players": {"online": 0, "max": 20}})));
    assert!(!nobody_online(&json!({"players": {"online": 2, "max": 20}})));
    assert!(nobody_online(&json!({"version": {"protocol": 777}})));
    assert!(nobody_online(&json!({"players": {"online": "x"}})));
    assert_eq!(online(&json!({"players": {"online": 3}})), Some(3));
    assert_eq!(online(&json!({"players": {"online": "x"}})), None);
    assert_eq!(online(&json!({"version": {}})), None);
}

fn captured<'a>(hot: &'a Path, timings: BTreeMap<String, f64>) -> Captured<'a> {
    Captured {
        id: "snp_01JQ9CHECKPOINT0000000000A".into(),
        name: "midgame".into(),
        instance: "ins_01JQ8000000000000000000001",
        vmstate: FileDigest {
            sha256: Sha256Hex([9; 32]),
            bytes: 4096,
            extra: Map::new(),
        },
        mem_bytes: 2 << 30,
        nonzero_bytes: 900 << 20,
        hot_kind: HotKind::Tmpfs,
        hot_path: hot,
        log_offset: Some(4242),
        guest_uptime_ms: Some(77_000),
        slot: 3,
        metadata_version: 5,
        timings,
        now: "2026-12-12T10:00:00Z".parse().unwrap(),
    }
}

#[test]
fn a_checkpoint_manifest_is_its_parent_with_new_memory_lineage_and_age() {
    let parent = crate::manifest::tests::sample();
    let hot = Path::new("/run/propel/hot/tmpfs/snp_new.mem");
    let mut t = BTreeMap::new();
    t.insert("drain".to_owned(), 21.5);
    let m = manifest(&parent, captured(hot, t)).unwrap();
    assert_eq!(m.id, "snp_01JQ9CHECKPOINT0000000000A");
    assert_eq!(m.name.as_deref(), Some("midgame"));
    assert_eq!(m.lifecycle, Lifecycle::Ephemeral);
    assert_eq!(m.state, SnapshotState::Ready);
    // Same identity: the fingerprint, the images, the guest.
    assert_eq!(m.fingerprint, parent.fingerprint);
    assert_eq!(m.fingerprint_hash, parent.fingerprint_hash);
    assert_eq!(m.artifacts.images, parent.artifacts.images);
    assert_eq!(m.guest, parent.guest);
    // New memory and device state.
    assert_eq!(m.artifacts.vmstate.bytes, 4096);
    assert_eq!(m.artifacts.mem.bytes, 2 << 30);
    assert_eq!(m.artifacts.mem.nonzero_bytes, 900 << 20);
    let h = m.artifacts.mem.tiers.hot.as_ref().unwrap();
    assert_eq!(
        (h.kind.clone(), h.path.as_str()),
        (HotKind::Tmpfs, hot.to_str().unwrap())
    );
    // The parent's age, from now.
    assert_eq!(m.max_age_s, parent.max_age_s);
    assert_eq!(m.created_at.to_string(), "2026-12-12T10:00:00Z");
    assert_eq!(m.expires_at.to_string(), "2026-12-19T10:00:00Z");
    // Stats: where its log starts, its timings; nothing of the parent's build.
    assert_eq!(m.stats[crate::build::SNAPSHOT_LOG_OFFSET], json!(4242));
    assert_eq!(m.stats["checkpoint_drain_ms"], json!(21.5));
    assert_eq!(m.stats["slot"], json!(3));
    assert_eq!(m.stats["snapshot_guest_uptime_ms"], json!(77_000));
    assert!(!m.stats.contains_key("bake_ms"));
    assert_eq!(
        m.extra[LINEAGE],
        json!({"kind": "checkpoint", "parent_snapshot": parent.id,
               "instance": "ins_01JQ8000000000000000000001", "metadata_version": 5})
    );
}

#[test]
fn restores_push_past_the_metadata_version_a_checkpoint_captured() {
    let parent = crate::manifest::tests::sample();
    // A build's snapshot: its guest never got any, and it is no checkpoint.
    assert_eq!(metadata_version(&parent), 0);
    assert!(!is_checkpoint(&parent));
    let m = manifest(&parent, captured(Path::new("/x"), BTreeMap::new())).unwrap();
    assert_eq!(metadata_version(&m), 5);
    assert!(is_checkpoint(&m));
    // A lineage without the field (or with garbage in it) reads as 0, still a checkpoint.
    let mut odd = m.clone();
    odd.extra.insert(
        LINEAGE.into(),
        json!({"kind": "checkpoint", "metadata_version": "x"}),
    );
    assert_eq!(metadata_version(&odd), 0);
    assert!(is_checkpoint(&odd));
}

#[test]
fn the_lineage_and_a_pending_disk_tier_survive_the_manifests_round_trip() {
    let mut parent = crate::manifest::tests::sample();
    // A parent built with the disk tier: the checkpoint's own is written in the background.
    crate::snapshots::mark_disk_pending(&mut parent);
    let hot = Path::new("/run/propel/hot/hugetlbfs/snp_new.mem");
    let mut c = captured(hot, BTreeMap::new());
    c.hot_kind = HotKind::Hugetlbfs;
    c.log_offset = None;
    let m = manifest(&parent, c).unwrap();
    assert!(crate::snapshots::disk_pending(&m));
    assert!(!m.stats.contains_key(crate::build::SNAPSHOT_LOG_OFFSET));
    let back = Manifest::from_json(&m.to_json_pretty()).unwrap();
    assert_eq!(back, m);
    assert_eq!(back.extra[LINEAGE]["kind"], "checkpoint");

    // Without one, none.
    let mut plain = crate::manifest::tests::sample();
    plain.artifacts.mem.tiers.disk = None;
    let m = manifest(&plain, captured(hot, BTreeMap::new())).unwrap();
    assert!(m.artifacts.mem.tiers.disk.is_none());
}

#[test]
fn a_parent_with_an_unrepresentable_fingerprint_fails_to_seal() {
    let mut parent = crate::manifest::tests::sample();
    parent.fingerprint.extra.insert("huge".into(), json!(u64::MAX));
    let e = manifest(&parent, captured(Path::new("/x"), BTreeMap::new())).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
}

#[test]
fn the_room_a_checkpoint_admits_is_its_staging_copy_and_its_forks() {
    use crate::instance::Reservation;
    let pages = Reservation::Hugepages {
        pages: 1024,
        fc_pid: None,
    };
    let ram = Reservation::Ram {
        bytes: 2 << 30,
        fc_pid: None,
    };
    assert_eq!(room(pages, 0, 2 << 30), (0, 2 << 30));
    assert_eq!(room(pages, 3, 2 << 30), (3072, 2 << 30));
    assert_eq!(room(ram, 0, 2 << 30), (0, 2 << 30));
    assert_eq!(room(ram, 2, 2 << 30), (0, 6 << 30));
}
