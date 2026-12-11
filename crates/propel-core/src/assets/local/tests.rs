use super::*;
use crate::assets::download::tests::{Fake, Reply, http, ok};
use crate::assets::rootfs::tests::{Tar, debian_like, payload};
use crate::assets::{
    AssetLock, FileAsset, FirecrackerAsset, GuestPayload, JdkAsset, Layer, NoProgress, RegistrySource,
};
use crate::digest::{Digest, Sha256Hex};
use crate::manifest::Arch;
use std::cell::{Cell, RefCell};

thread_local! {
    static PACKS: Cell<u32> = const { Cell::new(0) };
    static TREE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Stands in for `mke2fs -d`: records the staged tree and writes a small image.
fn record_pack(tree: &Path, img: &Path, _h: &Digest) -> crate::Result<u64> {
    PACKS.with(|c| c.set(c.get() + 1));
    let mut files = Vec::new();
    let mut stack = vec![tree.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let rel = e.path().strip_prefix(tree).unwrap().display().to_string();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            }
            files.push(rel);
        }
    }
    files.sort();
    fs::write(img, files.join("\n")).unwrap();
    TREE.with(|t| *t.borrow_mut() = files);
    Ok(1)
}

fn failing_pack(_t: &Path, _i: &Path, _h: &Digest) -> crate::Result<u64> {
    Err(PropelError::Internal("mke2fs failed (exit 1): no space".into()))
}

const FC_BIN: &[u8] = b"\x7fELF firecracker";
const KERNEL: &[u8] = b"\x7fELF vmlinux";
const FC_URL: &str = "https://example.com/fc.tgz";
const KERNEL_URL: &str = "https://example.com/vmlinux";
const JDK_URL: &str = "https://example.com/jdk.tgz";

struct Fixture {
    plan: AssetPlan,
    routes: Vec<(String, Vec<Reply>)>,
}

fn fixture(p: GuestPayload) -> Fixture {
    let fc_tgz = Tar::new()
        .file("release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64", FC_BIN, 0o755)
        .gz();
    let jdk_tgz = Tar::new()
        .dir("jdk-25.0.5.1+2/")
        .file("jdk-25.0.5.1+2/bin/java", b"java", 0o755)
        .file("jdk-25.0.5.1+2/bin/jcmd", b"jcmd", 0o755)
        .gz();
    let layer = debian_like().gz();
    let mut plan = AssetPlan::new(&AssetLock::embedded(), Arch::X86_64, p);
    plan.firecracker = FirecrackerAsset {
        url: FC_URL.into(),
        sha256: Sha256Hex::of(&fc_tgz),
        member: "release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64".into(),
        binary_sha256: Sha256Hex::of(FC_BIN),
    };
    plan.kernel = FileAsset {
        url: KERNEL_URL.into(),
        sha256: Sha256Hex::of(KERNEL),
    };
    plan.jdk = JdkAsset {
        url: JDK_URL.into(),
        sha256: Sha256Hex::of(&jdk_tgz),
        strip: "jdk-25.0.5.1+2".into(),
    };
    let digest = Digest::of(&layer);
    plan.base.layers = vec![Layer {
        digest,
        size: layer.len() as u64,
        media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
    }];
    plan.sources = vec![RegistrySource {
        registry: "https://registry.example.com".into(),
        repository: "library/debian".into(),
    }];
    let blob = format!("https://registry.example.com/v2/library/debian/blobs/{digest}");
    Fixture {
        plan,
        routes: vec![
            (FC_URL.into(), vec![ok(&fc_tgz)]),
            (KERNEL_URL.into(), vec![ok(KERNEL)]),
            (JDK_URL.into(), vec![ok(&jdk_tgz)]),
            (blob, vec![ok(&layer)]),
        ],
    }
}

fn provider(t: Arc<Fake>) -> LocalBuildProvider {
    LocalBuildProvider {
        http: http(t),
        preserve_owner: false,
        pack: record_pack,
    }
}

#[test]
fn installs_everything_then_a_second_run_downloads_nothing() {
    let fx = fixture(payload());
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    PACKS.with(|c| c.set(0));
    let p = provider(t.clone());
    assert_eq!(p.kind(), ProviderKind::LocalBuild);

    let (rt, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(stats.downloads, 4);
    assert_eq!(stats.cached, 0);
    assert!(stats.bytes > 0);
    assert_eq!(rt.assets_hash, fx.plan.assets_hash());
    assert_eq!(
        rt.firecracker.path,
        d.path().join("runtime/firecracker/v1.18.0-x86_64/firecracker")
    );
    assert_eq!(rt.firecracker.sha256, Sha256Hex::of(FC_BIN));
    assert_eq!(
        rt.kernel.path,
        d.path().join("runtime/kernel/vmlinux-6.1.155-x86_64")
    );
    assert_eq!(rt.kernel.sha256, Sha256Hex::of(KERNEL));
    assert_eq!(rt.rootfs.path, store.rootfs(&rt.assets_hash));
    use std::os::unix::fs::PermissionsExt;
    let m = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(m(&rt.firecracker.path), 0o755);
    assert_eq!(m(&rt.kernel.path), 0o444);
    assert_eq!(m(&rt.rootfs.path), 0o444);
    assert_eq!(PACKS.with(Cell::get), 1);
    let tree = TREE.with(|t| t.borrow().clone());
    for want in [
        "usr/sbin/propel-guest-init",
        "opt/jdk/bin/java",
        "opt/jdk/bin/jcmd",
        "opt/propel/propel-guard-agent.jar",
        "opt/propel/propel-flush.jar",
        "opt/propel/java.security.override",
        "etc/hosts",
        "etc/resolv.conf",
        "srv/paper",
        "srv/server",
    ] {
        assert!(tree.iter().any(|f| f == want), "{want} missing from {tree:?}");
    }
    assert!(!tree.iter().any(|f| f == ".dockerenv"));
    assert!(!store.build_dir().exists(), "scratch is removed");
    let requests = t.urls().len();
    assert_eq!(requests, 4);

    // Second run: everything is already installed — no inputs needed, no rebuild.
    let (rt2, stats2) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(rt2, rt);
    assert_eq!((stats2.downloads, stats2.bytes, stats2.cached), (0, 0, 0));
    assert_eq!(t.urls().len(), requests);
    assert_eq!(PACKS.with(Cell::get), 1);

    // The kernel is a hard link to its verified download: installing it copied nothing.
    use std::os::unix::fs::MetadataExt;
    let ino = |p: &Path| fs::metadata(p).unwrap().ino();
    assert_eq!(ino(&rt.kernel.path), ino(&store.dl(&fx.plan.kernel.sha256)));

    // Only the rootfs gone: only its inputs are needed, both from the download cache.
    fs::remove_file(&rt.rootfs.path).unwrap();
    let (_, stats3) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((stats3.downloads, stats3.cached), (0, 2));
    assert_eq!(PACKS.with(Cell::get), 2);
}

#[test]
fn leftovers_of_crashed_runs_are_swept() {
    let fx = fixture(payload());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let packing = store.runtime.join("rootfs/.tmp-123-456.ext4");
    let scratch = store.build_dir().join("123-456/root/etc");
    fs::create_dir_all(packing.parent().unwrap()).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(&packing, b"half an image").unwrap();
    provider(Fake::with(fx.routes.clone()))
        .ensure(&fx.plan, &store, &NoProgress)
        .unwrap();
    assert!(!packing.exists());
    assert!(!store.build_dir().exists());
}

#[test]
fn a_corrupted_cache_entry_is_downloaded_again() {
    let fx = fixture(payload());
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = provider(t.clone());
    let (rt, _) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    for f in [&rt.firecracker.path, &rt.kernel.path, &rt.rootfs.path] {
        fs::remove_file(f).unwrap();
    }
    let layer_dl = store.dl(&fx.plan.base.layers[0].digest.into());
    fs::remove_file(&layer_dl).unwrap();
    fs::write(&layer_dl, b"bit rot").unwrap();
    fs::remove_file(store.dl(&fx.plan.kernel.sha256)).unwrap();
    fs::write(store.dl(&fx.plan.kernel.sha256), b"bit rot").unwrap();
    let (rt2, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(
        (stats.downloads, stats.cached),
        (2, 2),
        "kernel + layer again; fc + jdk cached"
    );
    assert_eq!(rt2, rt);
    assert_eq!(fs::read(&rt.kernel.path).unwrap(), KERNEL);
}

#[test]
fn a_refused_re_pin_leaves_the_installed_assets_alone() {
    let fx = fixture(payload());
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = provider(t);
    let (rt, _) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    let wrong = Sha256Hex::of(b"not what upstream serves");
    let mut kernel = fx.plan.clone();
    kernel.kernel.sha256 = wrong;
    let mut fc = fx.plan.clone();
    fc.firecracker.binary_sha256 = wrong;
    for re_pinned in [kernel, fc] {
        let e = p.ensure(&re_pinned, &store, &NoProgress).unwrap_err();
        assert_eq!(e.exit_code(), 10, "{e}");
        assert_eq!(fs::read(&rt.kernel.path).unwrap(), KERNEL);
        assert_eq!(fs::read(&rt.firecracker.path).unwrap(), FC_BIN);
    }
    let (rt2, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(rt2, rt);
    assert_eq!(stats.downloads, 0, "the original install is intact");
}

#[test]
fn a_tampered_download_fails_with_exit_10_and_installs_nothing() {
    let mut fx = fixture(payload());
    fx.routes[1] = (KERNEL_URL.into(), vec![ok(b"tampered kernel")]);
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let e = provider(Fake::with(fx.routes))
        .ensure(&fx.plan, &store, &NoProgress)
        .unwrap_err();
    assert_eq!(e.exit_code(), 10);
    assert!(e.to_string().contains("sha256 mismatch"), "{e}");
    assert!(!store.kernel("6.1.155", Arch::X86_64).exists());
    assert!(!store.rootfs(&fx.plan.assets_hash()).exists());
    assert!(!store.dl(&fx.plan.kernel.sha256).exists());
}

#[test]
fn refuses_a_dev_build_before_touching_anything() {
    let fx = fixture(GuestPayload {
        guest_init: vec![],
        agent_jar: b"jar".to_vec(),
        flush_jar: b"flush".to_vec(),
    });
    let t = Fake::with(vec![]);
    let d = tempfile::tempdir().unwrap();
    let e = provider(t.clone())
        .ensure(&fx.plan, &AssetStore::new(d.path()), &NoProgress)
        .unwrap_err();
    assert_eq!(e.exit_code(), 8);
    assert_eq!(
        e.to_string(),
        "environment unsupported: dev build without guest init; use `cargo xtask dist`"
    );
    assert!(t.urls().is_empty());
    assert!(!d.path().join("runtime").exists());
}

#[test]
fn a_failed_pack_leaves_no_image_or_scratch() {
    let fx = fixture(payload());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = LocalBuildProvider {
        pack: failing_pack,
        ..provider(Fake::with(fx.routes.clone()))
    };
    let e = p.ensure(&fx.plan, &store, &NoProgress).unwrap_err();
    assert!(e.to_string().contains("no space"), "{e}");
    assert!(!store.rootfs(&fx.plan.assets_hash()).exists());
    assert!(!store.build_dir().exists());
    let leftovers: Vec<_> = fs::read_dir(store.runtime.join("rootfs")).unwrap().collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn a_jdk_without_java_is_rejected() {
    let mut fx = fixture(payload());
    let bad = Tar::new().file("jdk-25.0.5.1+2/README", b"", 0o644).gz();
    fx.plan.jdk.sha256 = Sha256Hex::of(&bad);
    fx.routes[2] = (JDK_URL.into(), vec![ok(&bad)]);
    let d = tempfile::tempdir().unwrap();
    let e = provider(Fake::with(fx.routes))
        .ensure(&fx.plan, &AssetStore::new(d.path()), &NoProgress)
        .unwrap_err();
    assert!(e.to_string().contains("has no jdk-25.0.5.1+2/bin/java"), "{e}");
}

#[test]
fn extract_member_checks_presence_and_digest() {
    let d = tempfile::tempdir().unwrap();
    let tgz = d.path().join("fc.tgz");
    fs::write(&tgz, Tar::new().file("a/fc", FC_BIN, 0o755).gz()).unwrap();
    let dst = d.path().join("out/fc");
    let bin = |sha: Sha256Hex| Expected {
        sha256: sha,
        size: None,
        mode: 0o755,
    };
    let e = extract_member(&tgz, FC_URL, "a/missing", &dst, &bin(Sha256Hex::of(FC_BIN))).unwrap_err();
    assert!(e.to_string().contains("has no member a/missing"), "{e}");
    // The tarball verified but its binary doesn't: the pinned bytes didn't arrive (exit 10).
    let e = extract_member(&tgz, FC_URL, "a/fc", &dst, &bin(Sha256Hex::of(b"other"))).unwrap_err();
    assert_eq!(e.exit_code(), 10);
    assert!(
        e.to_string()
            .contains(&format!("download of {FC_URL} failed: a/fc: sha256 mismatch")),
        "{e}"
    );
    assert!(!dst.exists() && !dst.with_extension("partial").exists());
    extract_member(&tgz, FC_URL, "a/fc", &dst, &bin(Sha256Hex::of(FC_BIN))).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), FC_BIN);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o755);
    let e = extract_member(
        &d.path().join("nope.tgz"),
        FC_URL,
        "a/fc",
        &dst,
        &bin(Sha256Hex::of(FC_BIN)),
    );
    assert!(e.is_err());
    // A corrupt archive is a local read error, not a download failure.
    let truncated = d.path().join("bad.tgz");
    let gz = Tar::new().file("a/fc", &vec![7u8; 1 << 16], 0o755).gz();
    fs::write(&truncated, &gz[..gz.len() / 2]).unwrap();
    let e = extract_member(&truncated, FC_URL, "a/fc", &dst, &bin(Sha256Hex::of(FC_BIN))).unwrap_err();
    assert_eq!(e.exit_code(), 1, "{e}");
}

#[test]
fn install_verified_links_and_replaces() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    fs::write(&src, KERNEL).unwrap();
    let dst = d.path().join("k/vmlinux");
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    fs::write(&dst, b"stale").unwrap();
    install_verified(&src, &dst, 0o444).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), KERNEL);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o444);
    let names: Vec<_> = fs::read_dir(dst.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(names, ["vmlinux"]);
    assert!(install_verified(&d.path().join("missing"), &dst, 0o444).is_err());
    assert_eq!(
        fs::read(&dst).unwrap(),
        KERNEL,
        "a failed install keeps the old file"
    );
}

#[test]
fn concurrent_installs_serialise_on_the_lock() {
    let fx = fixture(payload());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    fs::create_dir_all(&store.runtime).unwrap();
    let first = InstallLock::take(&store).unwrap();
    let s2 = store.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let _second = InstallLock::take(&s2).unwrap();
        tx.send(()).unwrap();
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(200)).is_err(),
        "blocked while held"
    );
    drop(first);
    rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    h.join().unwrap();
    let _ = fx;
}

#[test]
fn new_uses_mke2fs_and_the_euid() {
    let p = LocalBuildProvider::new(Fake::with(vec![]));
    assert!(std::ptr::fn_addr_eq(p.pack, rootfs::mke2fs as Pack));
    assert_eq!(p.preserve_owner, crate::is_root());
}
