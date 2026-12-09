use super::*;
use crate::assets::download::tests::{Fake, Reply, http, ok};
use crate::assets::rootfs::tests::{Tar, debian_like, payload};
use crate::assets::{
    AssetLock, FileAsset, FirecrackerAsset, GuestPayload, JdkAsset, Layer, NoProgress, RegistrySource,
};
use crate::digest::Digest;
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
    assert_eq!(p.id(), "local-build");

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

    // Second run: everything is already there — zero requests, no rebuild.
    let (rt2, stats2) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(rt2, rt);
    assert_eq!((stats2.downloads, stats2.bytes, stats2.cached), (0, 0, 4));
    assert_eq!(t.urls().len(), requests);
    assert_eq!(PACKS.with(Cell::get), 1);
}

#[test]
fn a_corrupted_cache_entry_is_downloaded_again() {
    let fx = fixture(payload());
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = provider(t.clone());
    p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    fs::write(store.dl(&fx.plan.kernel.sha256), b"bit rot").unwrap();
    fs::write(store.dl(&Sha256Hex(fx.plan.base.layers[0].digest.0)), b"bit rot").unwrap();
    fs::remove_file(store.firecracker("1.18.0", Arch::X86_64)).unwrap();
    let (_, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((stats.downloads, stats.cached), (2, 2));
    assert_eq!(
        fs::read(store.firecracker("1.18.0", Arch::X86_64)).unwrap(),
        FC_BIN
    );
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
    let e = extract_member(&tgz, "a/missing", &dst, &Sha256Hex::of(FC_BIN), 0o755).unwrap_err();
    assert!(e.to_string().contains("has no member a/missing"), "{e}");
    let e = extract_member(&tgz, "a/fc", &dst, &Sha256Hex::of(b"other"), 0o755).unwrap_err();
    assert!(e.to_string().contains("the lock pins"), "{e}");
    assert!(!dst.exists() && !dst.with_extension("partial").exists());
    extract_member(&tgz, "a/fc", &dst, &Sha256Hex::of(FC_BIN), 0o755).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), FC_BIN);
    assert!(
        extract_member(
            &d.path().join("nope.tgz"),
            "a/fc",
            &dst,
            &Sha256Hex::of(FC_BIN),
            0o755
        )
        .is_err()
    );
}

#[test]
fn install_copy_is_idempotent() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    fs::write(&src, KERNEL).unwrap();
    let dst = d.path().join("k/vmlinux");
    install_copy(&src, &dst, &Sha256Hex::of(KERNEL), 0o444).unwrap();
    let before = fs::metadata(&dst).unwrap().modified().unwrap();
    install_copy(&src, &dst, &Sha256Hex::of(KERNEL), 0o444).unwrap();
    assert_eq!(
        fs::metadata(&dst).unwrap().modified().unwrap(),
        before,
        "not rewritten"
    );
    assert_eq!(fs::read(&dst).unwrap(), KERNEL);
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
    assert_eq!(p.preserve_owner, is_root());
}
