use super::*;

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(&d.path().join("home"), &d.path().join("run"));
    (d, s)
}

#[test]
fn the_layout_matches_the_spec() {
    let s = Store::new(Path::new("/var/lib/propel"), Path::new(RUN_DIR));
    let key: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
    let sha = Sha256Hex([0xcd; 32]);
    let cases = [
        (
            s.blob(&sha),
            format!("/var/lib/propel/blobs/sha256/{}", "cd".repeat(32)),
        ),
        (
            s.image(&key),
            format!("/var/lib/propel/images/sha256-{}.ext4", "ab".repeat(32)),
        ),
        (
            s.image_meta(&key),
            format!("/var/lib/propel/images/sha256-{}.json", "ab".repeat(32)),
        ),
        (
            s.image_tmp("op_1"),
            "/var/lib/propel/images/.tmp-op_1.ext4".into(),
        ),
        (
            s.recipe_dir(&key),
            format!("/var/lib/propel/recipes/sha256-{}", "ab".repeat(32)),
        ),
        (s.snapshot_dir("snp_X"), "/var/lib/propel/snapshots/snp_X".into()),
        (
            s.snapshot_staging("op_1"),
            "/var/lib/propel/snapshots/.staging/op_1".into(),
        ),
        (s.shm_staging("op_1"), "/run/propel/shm/staging/op_1".into()),
        (s.shm_hot("snp_X"), "/run/propel/shm/hot/snp_X.mem".into()),
        (s.hugetlb_hot("snp_X"), "/run/propel/hugetlbfs/snp_X.mem".into()),
        (s.instances(), "/run/propel/instances".into()),
        (s.lock_file(), "/var/lib/propel/store.lock".into()),
    ];
    for (got, want) in cases {
        assert_eq!(got, PathBuf::from(want));
    }
}

#[test]
fn blobs_are_content_addressed_and_verified() {
    let (d, s) = store();
    let src = d.path().join("a.jar");
    std::fs::write(&src, b"hello").unwrap();
    let (sha, n) = s.put_blob_file(&src).unwrap();
    assert_eq!(n, 5);
    assert_eq!(sha, Sha256Hex::of(b"hello"));
    assert_eq!(std::fs::read(s.blob(&sha)).unwrap(), b"hello");
    // Idempotent.
    assert_eq!(s.put_blob_file(&src).unwrap().0, sha);
    use sha2::Digest as _;
    let sha512 = Sha512Hex(Sha512::digest(b"hello").into());
    let ok = Check {
        sha256: Some(sha),
        sha512: Some(sha512),
        size: Some(5),
    };
    s.ingest(&b"hello"[..], &ok).unwrap();
    let bad = [
        (Check { size: Some(4), ..ok }, "expected 4 bytes, got more than"),
        (Check { size: Some(9), ..ok }, "expected 9 bytes, got 5"),
        (
            Check {
                sha256: Some(Sha256Hex([0; 32])),
                ..ok
            },
            "sha256 mismatch",
        ),
        (
            Check {
                sha512: Some(Sha512Hex([0; 64])),
                ..ok
            },
            "sha512 mismatch",
        ),
    ];
    for (c, needle) in bad {
        match s.ingest(&b"hello"[..], &c) {
            Err(IngestError::Mismatch(m)) => assert!(m.contains(needle), "{needle}: {m}"),
            other => panic!("{needle}: {other:?}"),
        }
    }
    // No temp file is left behind by any of the failures.
    let names: Vec<_> = std::fs::read_dir(s.blobs_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [sha.to_string()]);
    let e = s.put_blob_file(&d.path().join("missing")).unwrap_err();
    assert!(e.to_string().contains("missing"), "{e}");
}

struct FailingReader;
impl Read for FailingReader {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("reset"))
    }
}

#[test]
fn a_broken_source_is_a_read_error() {
    let (_d, s) = store();
    assert!(matches!(
        s.ingest(FailingReader, &Check::default()),
        Err(IngestError::Read(_))
    ));
}

#[test]
fn builds_share_the_lock_and_maintenance_takes_it_alone() {
    let (_d, s) = store();
    let a = s.lock_shared().unwrap();
    let _b = s.lock_shared().unwrap();
    let e = s.lock_exclusive().unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
    assert!(e.to_string().contains("propel build"), "{e}");
    drop(a);
    drop(_b);
    let x = s.lock_exclusive().unwrap();
    let e = s.lock_shared().unwrap_err();
    assert!(e.to_string().contains("snapshots rm"), "{e}");
    drop(x);
    s.lock_shared().unwrap();
}

#[test]
fn ulids_sort_by_time_and_ids_validate() {
    assert_eq!(ulid_at(0, [0; 10]), "0".repeat(26));
    assert_eq!(ulid_at((1 << 48) - 1, [0xff; 10]), format!("7{}", "Z".repeat(25)));
    let a = ulid_at(1_765_288_931_000, [1; 10]);
    let b = ulid_at(1_765_288_931_001, [0; 10]);
    assert!(a < b);
    let id = snapshot_id();
    assert!(is_snapshot_id(&id), "{id}");
    assert_ne!(id, snapshot_id());
    assert!(op_id().starts_with("op_"));
    for bad in [
        "snp_",
        "snp_../../etc",
        "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4",
        "x_01JF7Q3XKZ8T2M4N6P8R0S2V4W",
    ] {
        assert!(!is_snapshot_id(bad), "{bad}");
    }
    assert!(is_snapshot_id("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W"));
}

#[test]
fn remove_on_drop_removes_files_and_dirs_unless_disarmed() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("f");
    let dir = d.path().join("dir");
    std::fs::write(&f, "").unwrap();
    std::fs::create_dir_all(dir.join("x")).unwrap();
    drop(RemoveOnDrop(Some(f.clone())));
    drop(RemoveOnDrop(Some(dir.clone())));
    assert!(!f.exists() && !dir.exists());
    std::fs::write(&f, "").unwrap();
    drop(RemoveOnDrop(Some(f.clone())).disarm());
    assert!(f.exists());
}
