use super::*;
use crate::digest::Sha256Hex;
use crate::manifest::tests::{ROOTFS, SERVER, sample};
use crate::manifest::{DiskGeneration, SnapshotArch};
use std::collections::HashMap;
use std::path::PathBuf;

struct Table(HashMap<PathBuf, u64>);

impl ImageProbe for Table {
    fn size(&self, path: &Path) -> Option<u64> {
        self.0.get(path).copied()
    }
}

fn probe() -> Table {
    Table(HashMap::from([
        (PathBuf::from(ROOTFS), 1_073_741_824),
        (PathBuf::from(SERVER), 335_544_320),
    ]))
}

fn host() -> HostFacts {
    let f = sample().fingerprint;
    HostFacts {
        vmm: f.vmm,
        host_kernel: f.host_kernel,
        cpu_fingerprint: f.cpu_fingerprint,
        arch: Arch::X86_64,
        assets_hash: f.assets_hash,
    }
}

fn now() -> Timestamp {
    "2026-12-10T00:00:00Z".parse().unwrap()
}

fn fields(e: &Eligibility) -> Vec<(&str, IneligibleKind)> {
    e.reasons.iter().map(|r| (r.field.as_str(), r.kind)).collect()
}

#[test]
fn identical_host_is_eligible() {
    let e = check(&sample(), &host(), now(), &probe());
    assert!(e.is_eligible(), "{:?}", e.reasons);
    e.into_result("snp_x").unwrap();
}

/// The truth table: one row per rule/fingerprint field, each flipping exactly that input.
#[test]
fn truth_table_one_case_per_field() {
    type Mutate = fn(&mut Manifest, &mut HostFacts, &mut Table, &mut Timestamp);
    type Row = (&'static str, Mutate, IneligibleKind, propel_proto::ErrorCode);
    fn row(f: &'static str, m: Mutate, k: IneligibleKind, c: propel_proto::ErrorCode) -> Row {
        (f, m, k, c)
    }
    let rows: Vec<Row> = {
        use IneligibleKind::*;
        use propel_proto::ErrorCode::{SnapshotStale as Stale, UnsupportedSnapshot as Unsup};
        vec![
            row(
                "state",
                |m, _, _, _| m.state = SnapshotState::Invalid,
                NotReady,
                Stale,
            ),
            row(
                "state",
                |m, _, _, _| m.state = SnapshotState::Other("hibernated".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "expires_at",
                |_, _, _, t| *t = "2026-12-16T14:02:11Z".parse().unwrap(),
                Expired,
                Stale,
            ),
            row(
                "fingerprint.vmm.name",
                |_, h, _, _| h.vmm.name = "cloud-hypervisor".into(),
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.vmm.version",
                |_, h, _, _| h.vmm.version = "1.18.1".into(),
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.vmm.sha256",
                |_, h, _, _| h.vmm.sha256 = Sha256Hex([0; 32]),
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.host_kernel.release",
                |_, h, _, _| h.host_kernel.release = "7.0.0-1018-aws".into(),
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.host_kernel.version",
                |_, h, _, _| h.host_kernel.version = "#21-Ubuntu".into(),
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.cpu_fingerprint",
                |_, h, _, _| h.cpu_fingerprint = Digest([1; 32]),
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.arch",
                |_, h, _, _| h.arch = Arch::Aarch64,
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.arch",
                |m, _, _, _| m.fingerprint.arch = SnapshotArch::Other("riscv64".into()),
                Mismatch,
                Stale,
            ),
            row(
                "artifacts.images[0].role",
                |m, _, _, _| m.artifacts.images[0].role = ImageRole::Other("volume".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "artifacts.mem.tiers.hot.kind",
                |m, _, _, _| m.artifacts.mem.tiers.hot.as_mut().unwrap().kind = HotKind::Other("cxl".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "artifacts.mem.tiers.disk.state",
                |m, _, _, _| {
                    m.artifacts.mem.tiers.disk.as_mut().unwrap().state =
                        DiskTierState::Other("uploading".into())
                },
                Unsupported,
                Unsup,
            ),
            row(
                "guest.server.type",
                |m, _, _, _| m.guest.server.kind = ServerType::Other("forge".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "guest.egress",
                |m, _, _, _| m.guest.egress = Egress::Other("allowlist".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "guest.ports[0].proto",
                |m, _, _, _| m.guest.ports[0].proto = PortProto::Other("sctp".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "guest.ports[0].role",
                |m, _, _, _| m.guest.ports[0].role = Some(PortRole::Other("voice".into())),
                Unsupported,
                Unsup,
            ),
            row(
                "fingerprint.assets_hash",
                |_, h, _, _| h.assets_hash = Digest([2; 32]),
                Mismatch,
                Stale,
            ),
            row(
                "fingerprint.disk_mode",
                |m, _, _, _| {
                    m.lifecycle = Lifecycle::Durable;
                    m.fingerprint.disk_generation = Some(DiskGeneration {
                        volume_id: "vol_1".into(),
                        generation: 17,
                        extra: Default::default(),
                    });
                },
                Unsupported,
                Unsup,
            ),
            row(
                "lifecycle",
                |m, _, _, _| m.lifecycle = Lifecycle::Other("forked".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "fingerprint.disk_mode",
                |m, _, _, _| m.fingerprint.disk_mode = DiskMode::DurableVolume,
                Unsupported,
                Unsup,
            ),
            row(
                "fingerprint.disk_mode",
                |m, _, _, _| m.fingerprint.disk_mode = DiskMode::Other("x".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "fingerprint.boot_memory",
                |m, _, _, _| m.fingerprint.boot_memory = BootMemory::Other("hugetlb-2m".into()),
                Unsupported,
                Unsup,
            ),
            row(
                "fingerprint.disk_generation",
                |m, _, _, _| {
                    m.fingerprint.disk_generation = Some(DiskGeneration {
                        volume_id: "vol_1".into(),
                        generation: 17,
                        extra: Default::default(),
                    })
                },
                Unsupported,
                Unsup,
            ),
            row(
                "artifacts.images[0].path",
                |_, _, p, _| {
                    p.0.remove(Path::new(ROOTFS));
                },
                ImageMissing,
                Stale,
            ),
            row(
                "artifacts.images[1].path",
                |_, _, p, _| {
                    p.0.insert(SERVER.into(), 1);
                },
                ImageSizeMismatch,
                Stale,
            ),
        ]
    };
    for (field, mutate, kind, code) in rows {
        let (mut m, mut h, mut p, mut t) = (sample(), host(), probe(), now());
        mutate(&mut m, &mut h, &mut p, &mut t);
        let e = check(&m, &h, t, &p);
        assert_eq!(fields(&e), vec![(field, kind)], "row {field}");
        let err = e.into_result(&m.id).unwrap_err();
        assert_eq!(err.code(), code, "row {field}");
        assert_eq!(err.exit_code(), 6);
        assert_eq!(err.details().unwrap()["mismatch"], json!([field]));
    }
}

/// A probe that also knows volumes.
struct Vols(Table, HashMap<String, VolumeFacts>);

impl ImageProbe for Vols {
    fn size(&self, path: &Path) -> Option<u64> {
        self.0.size(path)
    }
    fn volume(&self, id: &str) -> Option<VolumeFacts> {
        self.1.get(id).copied()
    }
}

fn durable(generation: u64) -> Manifest {
    let mut m = sample();
    m.lifecycle = Lifecycle::Durable;
    m.fingerprint.disk_mode = DiskMode::DurableVolume;
    m.fingerprint.disk_generation = Some(DiskGeneration {
        volume_id: "vol_1".into(),
        generation,
        extra: Default::default(),
    });
    m
}

#[test]
fn a_durable_snapshot_restores_only_onto_its_free_generation() {
    let vols = |generation, leased| {
        Vols(
            probe(),
            HashMap::from([("vol_1".to_owned(), VolumeFacts { generation, leased })]),
        )
    };
    assert!(check(&durable(17), &host(), now(), &vols(17, false)).is_eligible());
    for (p, here) in [
        (
            vols(18, false),
            json!({"volume_id":"vol_1","generation":18,"leased":false}),
        ),
        (
            vols(17, true),
            json!({"volume_id":"vol_1","generation":17,"leased":true}),
        ),
        (
            Vols(probe(), HashMap::new()),
            json!({"volume_id":"vol_1","missing":true}),
        ),
    ] {
        let e = check(&durable(17), &host(), now(), &p);
        assert_eq!(
            fields(&e),
            vec![("fingerprint.disk_generation", IneligibleKind::Mismatch)]
        );
        assert_eq!(e.reasons[0].host, Some(here));
        assert_eq!(
            e.reasons[0].snapshot,
            Some(json!({"volume_id":"vol_1","generation":17}))
        );
        let err = e.into_result("snp_h").unwrap_err();
        assert_eq!(err.code(), propel_proto::ErrorCode::SnapshotStale);
    }
    // The default probe knows no volume.
    assert!(!check(&durable(17), &host(), now(), &probe()).is_eligible());
    // A durable snapshot without a generation is malformed, not stale.
    let mut m = durable(1);
    m.fingerprint.disk_generation = None;
    let e = check(&m, &host(), now(), &vols(1, false));
    assert_eq!(
        fields(&e),
        vec![("fingerprint.disk_generation", IneligibleKind::Unsupported)]
    );
    // An ephemeral snapshot carrying a generation is rule 4's alone.
    let mut m = sample();
    m.fingerprint.disk_generation = durable(1).fingerprint.disk_generation;
    assert_eq!(generation_reason(&m, &vols(1, false)), None);
}

#[test]
fn snapshot_only_fields_are_not_compared_to_the_host() {
    let mut m = sample();
    m.fingerprint.recipe_hash = Digest([9; 32]);
    m.fingerprint.memory_mib = 8192;
    m.fingerprint.vcpus = 8;
    m.stats.clear();
    assert!(check(&m, &host(), now(), &probe()).is_eligible());
}

#[test]
fn expiry_boundary_is_exclusive() {
    let m = sample();
    let just_before: Timestamp = "2026-12-16T14:02:10.999999999Z".parse().unwrap();
    assert!(check(&m, &host(), just_before, &probe()).is_eligible());
    assert!(!check(&m, &host(), m.expires_at, &probe()).is_eligible());
}

#[test]
fn all_failures_are_reported_and_unsupported_wins() {
    let mut m = sample();
    let mut h = host();
    h.host_kernel.release = "other".into();
    h.arch = Arch::Aarch64;
    m.fingerprint.disk_mode = DiskMode::DurableVolume;
    let e = check(&m, &h, now(), &Table(HashMap::new()));
    assert_eq!(
        fields(&e),
        vec![
            ("fingerprint.host_kernel.release", IneligibleKind::Mismatch),
            ("fingerprint.arch", IneligibleKind::Mismatch),
            ("fingerprint.disk_mode", IneligibleKind::Unsupported),
            ("artifacts.images[0].path", IneligibleKind::ImageMissing),
            ("artifacts.images[1].path", IneligibleKind::ImageMissing),
        ]
    );
    let r = &e.reasons[0];
    assert_eq!(
        (r.snapshot.clone(), r.host.clone()),
        (Some(json!("7.0.0-1020-azure")), Some(json!("other")))
    );
    let err = e.into_result("snp_x").unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::UnsupportedSnapshot);
    assert_eq!(err.details().unwrap()["mismatch"].as_array().unwrap().len(), 5);
}

#[test]
fn fs_probe_reads_real_files() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("img.ext4");
    std::fs::write(&f, vec![0u8; 4096]).unwrap();
    assert_eq!(FsProbe.size(&f), Some(4096));
    assert_eq!(FsProbe.size(dir.path()), None, "directories are not images");
    assert_eq!(FsProbe.size(&dir.path().join("missing")), None);
}

#[test]
fn a_memory_only_snapshot_needs_its_hot_file() {
    let mut m = sample();
    let hot = m.artifacts.mem.tiers.hot.clone().unwrap();
    // A ready disk tier: the hot file may be gone.
    assert!(memory_reason(&m, &probe()).is_none());
    // A disk tier in a state this build doesn't know is rule 4's, not this one's.
    m.artifacts.mem.tiers.disk.as_mut().unwrap().state = DiskTierState::from("v0.2-state");
    assert!(memory_reason(&m, &probe()).is_none());
    // Memory-only: the hot file must be there with the memory's size.
    m.artifacts.mem.tiers.disk = None;
    let e = check(&m, &host(), now(), &probe());
    assert_eq!(
        fields(&e),
        vec![("artifacts.mem.tiers", IneligibleKind::MemoryLost)]
    );
    assert_eq!(
        e.into_result(&m.id).unwrap_err().code(),
        propel_proto::ErrorCode::SnapshotStale
    );
    let mut p = probe();
    p.0.insert(PathBuf::from(&hot.path), m.artifacts.mem.bytes);
    assert!(check(&m, &host(), now(), &p).is_eligible());
    p.0.insert(PathBuf::from(&hot.path), 1);
    assert!(memory_reason(&m, &p).is_some(), "the wrong size");
    m.artifacts.mem.tiers.hot = None;
    assert_eq!(memory_reason(&m, &p).unwrap().snapshot, None);
}

#[test]
fn an_unknown_host_is_never_eligible() {
    let e = check_here(&sample(), None, now(), &probe());
    assert_eq!(fields(&e), vec![("host", IneligibleKind::HostUnknown)]);
    assert!(check_here(&sample(), Some(&host()), now(), &probe()).is_eligible());
    assert!(is_expired(&sample(), sample().expires_at));
}

fn remote_tier(
    store: &str,
    state: crate::manifest::RemoteTierState,
    public: bool,
) -> crate::manifest::RemoteTier {
    crate::manifest::RemoteTier {
        state,
        store: store.into(),
        key_prefix: "pre/snapshots/sha256-ab/snp_x".into(),
        format: crate::chunks::FORMAT.into(),
        page_bytes: crate::chunks::DEFAULT_PAGE_BYTES,
        compression: crate::chunks::COMPRESSION.into(),
        index_sha256: Sha256Hex([1; 32]),
        chunks_sha256: Sha256Hex([2; 32]),
        bytes: 1 << 20,
        public,
        trusted: public,
        extra: serde_json::Map::new(),
    }
}

/// Rule 6 extended: memory only in an object store is somewhere — for a host with that store's
/// credentials, or when it is public.
#[test]
fn a_remote_tier_is_somewhere_only_with_its_stores_credentials() {
    use crate::manifest::RemoteTierState;
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::new(dir.path(), dir.path());
    let mut m = sample();
    m.artifacts.mem.tiers.hot = None;
    m.artifacts.mem.tiers.disk = None;
    m.artifacts.mem.tiers.remote = Some(remote_tier("https://h/b", RemoteTierState::Ready, false));
    assert!(remote_ready(&m).is_some());
    // No store configured here: a mismatch naming the snapshot's store, the host's null.
    let r = memory_reason(&m, &crate::volume::StoreProbe(&store)).unwrap();
    assert_eq!(
        (r.field.as_str(), r.kind),
        ("artifacts.mem.tiers.remote.store", IneligibleKind::Mismatch)
    );
    assert_eq!(
        (r.snapshot, r.host),
        (Some(json!("https://h/b")), Some(Value::Null))
    );
    assert_eq!(
        fields(&check(&m, &host(), now(), &probe())),
        vec![("artifacts.mem.tiers.remote.store", IneligibleKind::Mismatch)]
    );
    // Another store: still a mismatch, naming it.
    let other = store.clone().with_remote(Some("https://other/b".into()));
    assert_eq!(
        memory_reason(&m, &crate::volume::StoreProbe(&other))
            .unwrap()
            .host,
        Some(json!("https://other/b"))
    );
    // The same store: eligible.
    let same = store.clone().with_remote(Some("https://h/b".into()));
    assert!(memory_reason(&m, &crate::volume::StoreProbe(&same)).is_none());
    // A public tier needs no store at all.
    m.artifacts.mem.tiers.remote = Some(remote_tier("https://cdn", RemoteTierState::Ready, true));
    assert!(memory_reason(&m, &probe()).is_none());
    assert!(check(&m, &host(), now(), &probe()).is_eligible());
    // ...but only one whose publisher was trusted at the pull restores: its vmstate would
    // otherwise open whatever host file its publisher named, as root.
    m.artifacts.mem.tiers.remote.as_mut().unwrap().trusted = false;
    let e = check(&m, &host(), now(), &probe());
    assert_eq!(
        fields(&e),
        vec![("artifacts.mem.tiers.remote.trusted", IneligibleKind::Unsupported)]
    );
    assert_eq!(
        e.into_result(&m.id).unwrap_err().code(),
        propel_proto::ErrorCode::UnsupportedSnapshot
    );
    // Even with its memory downloaded whole: the vmstate is still the publisher's.
    let mut whole = m.clone();
    whole.artifacts.mem.tiers.disk = sample().artifacts.mem.tiers.disk;
    assert_eq!(
        fields(&check(&whole, &host(), now(), &probe())),
        vec![("artifacts.mem.tiers.remote.trusted", IneligibleKind::Unsupported)]
    );
    // A pending upload is nowhere yet.
    m.artifacts.mem.tiers.remote = Some(remote_tier("https://h/b", RemoteTierState::Pending, false));
    assert!(remote_ready(&m).is_none());
    assert_eq!(
        memory_reason(&m, &crate::volume::StoreProbe(&same)).unwrap().kind,
        IneligibleKind::MemoryLost
    );
    // A state this build doesn't know: rule 4's, an unsupported value.
    m.artifacts.mem.tiers.remote = Some(remote_tier(
        "https://h/b",
        RemoteTierState::from("archived"),
        false,
    ));
    assert!(memory_reason(&m, &probe()).is_none());
    let e = check(&m, &host(), now(), &probe());
    assert_eq!(
        fields(&e),
        vec![("artifacts.mem.tiers.remote.state", IneligibleKind::Unsupported)]
    );
    assert_eq!(
        e.into_result(&m.id).unwrap_err().code(),
        propel_proto::ErrorCode::UnsupportedSnapshot
    );
}

#[test]
fn a_remote_tier_never_hides_a_local_one() {
    let mut m = sample();
    m.artifacts.mem.tiers.remote = Some(remote_tier(
        "https://h/b",
        crate::manifest::RemoteTierState::Ready,
        false,
    ));
    // The disk tier is ready: eligible whatever the store.
    assert!(check(&m, &host(), now(), &probe()).is_eligible());
}

/// Rule 5: an image is one this store holds, never a host path a manifest made up.
#[test]
fn image_paths_are_confined_to_the_store() {
    let d = tempfile::tempdir().unwrap();
    let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
    let m = crate::manifest::tests::sample_in(&store);
    let home = store.home.as_path();
    let ah = &m.fingerprint.assets_hash;
    assert!(images_problem(home, &m).is_none());
    let server = m.artifacts.images[1].clone();
    let rootfs = m.artifacts.images[0].clone();
    let with = |img: &ImageRef, path: &str| ImageRef {
        path: path.into(),
        ..img.clone()
    };
    let images = store.images_dir();
    for bad in [
        "/dev/nvme0n1".to_owned(),
        home.join("volumes/vol_x/disk.ext4").display().to_string(),
        images.join("../volumes/vol_x/disk.ext4").display().to_string(),
        images.join("sub/sha256-ab.ext4").display().to_string(),
        images.join("notakey.ext4").display().to_string(),
        images
            .join(format!("sha256-{}.json", "ab".repeat(32)))
            .display()
            .to_string(),
        images.join(".tmp-op_1.ext4").display().to_string(),
        "images/x.ext4".to_owned(),
    ] {
        assert!(
            image_path_problem(home, ah, &with(&server, &bad)).is_some(),
            "{bad}"
        );
    }
    // The rootfs is exactly the installed one of the snapshot's assets_hash.
    let other = crate::assets::AssetStore::new(home).rootfs(&Digest([0x11; 32]));
    assert!(image_path_problem(home, ah, &with(&rootfs, &other.display().to_string())).is_some());
    assert!(image_path_problem(home, ah, &with(&rootfs, &server.path)).is_some());
    // A role this build doesn't know is never confined.
    let odd = ImageRef {
        role: ImageRole::from("scratch"),
        ..server.clone()
    };
    assert!(image_path_problem(home, ah, &odd).is_some());
    // Through the store's probe: an unsupported reason, the file never stat'ed.
    let mut crafted = m.clone();
    crafted.artifacts.images[1].path = "/etc/shadow".into();
    let e = check(&crafted, &host(), now(), &crate::volume::StoreProbe(&store));
    assert!(
        fields(&e).contains(&("artifacts.images[1].path", IneligibleKind::Unsupported)),
        "{:?}",
        e.reasons
    );
    assert!(
        !fields(&e)
            .iter()
            .any(|(f, k)| *f == "artifacts.images[1].path" && *k != IneligibleKind::Unsupported)
    );
}
