//! What runs without root: a restore's image dir, unpacking images (`debugfs rdump` of a test
//! image `mke2fs -d` made), the sandbox roots and their sweep. The sandbox itself (netns,
//! iptables, runsc) is IT-21's.

use super::*;
use crate::digest::Digest;
use std::os::unix::fs::MetadataExt;

/// An ext4 image of `tree` (`mke2fs -d`, no root needed), owned by the test's user so a
/// non-root `rdump` can recreate it.
fn image(tree: &Path, img: &Path) {
    let mke2fs = crate::tool::e2fsprogs("mke2fs").unwrap();
    // SAFETY: getuid/getgid never fail.
    let owner = unsafe { format!("root_owner={}:{}", libc::getuid(), libc::getgid()) };
    crate::tool::run(
        &mke2fs,
        &[
            "-q".into(),
            "-F".into(),
            "-t".into(),
            "ext4".into(),
            "-E".into(),
            owner,
            "-d".into(),
            tree.display().to_string(),
            img.display().to_string(),
            "8M".into(),
        ],
        &[0],
    )
    .unwrap();
    // mke2fs's lost+found is root's whatever root_owner says: gone, as rdump can't chown it.
    let debugfs = crate::tool::e2fsprogs("debugfs").unwrap();
    crate::tool::run(
        &debugfs,
        &[
            "-w".into(),
            "-R".into(),
            "rmdir lost+found".into(),
            img.display().to_string(),
        ],
        &[0],
    )
    .unwrap();
}

fn runtime(d: &Path) -> Runtime {
    let tree = d.join("rootfs-tree");
    std::fs::create_dir_all(tree.join("sbin")).unwrap();
    std::fs::create_dir_all(tree.join("srv/server")).unwrap();
    std::fs::write(tree.join("sbin/propel-guest-init"), b"init").unwrap();
    std::fs::write(tree.join("srv/server/stale"), b"replaced by the image's").unwrap();
    let img = d.join("rootfs.ext4");
    image(&tree, &img);
    Runtime {
        runsc: d.join("runsc"),
        rootfs_image: img,
        rootfs_dir: d.join("runtime/gvisor/rootfs/sha256-x"),
        roots: d.join("runtime/gvisor/roots"),
        assets_hash: Digest::of(b"gvisor"),
    }
}

#[test]
fn a_restore_image_holds_copies_and_a_link_to_the_hot_pages() {
    let d = tempfile::tempdir().unwrap();
    let (vm, meta, hot) = (
        d.path().join("vmstate"),
        d.path().join("pm"),
        d.path().join("hot.mem"),
    );
    std::fs::write(&vm, b"checkpoint").unwrap();
    std::fs::write(&meta, b"meta").unwrap();
    std::fs::write(&hot, b"pages").unwrap();
    let dir = d.path().join("img/ins_1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("leftover"), b"x").unwrap();
    assert_eq!(restore_image(&dir, &vm, &meta, &hot).unwrap(), dir);
    let (c, p, m) = checkpoint_files(&dir);
    assert_eq!(std::fs::read(&c).unwrap(), b"checkpoint");
    assert_eq!(std::fs::read(&m).unwrap(), b"meta");
    assert_eq!(std::fs::read(&p).unwrap(), b"pages");
    assert!(!dir.join("leftover").exists(), "rebuilt from nothing");
    let ino = |p: &Path| std::fs::metadata(p).unwrap().ino();
    assert_eq!(ino(&p), ino(&hot), "pages.img is the hot file itself");
    assert_ne!(ino(&c), ino(&vm), "the checkpoint is a copy");
    // Plain files, never links (runsc refuses them).
    assert!(std::fs::symlink_metadata(&c).unwrap().file_type().is_file());
    // A missing input fails it.
    let e = restore_image(&dir, &d.path().join("nope"), &meta, &hot).unwrap_err();
    assert!(e.to_string().contains("nope"), "{e}");
}

#[test]
fn images_unpack_once_and_roots_join_rootfs_and_server() {
    let d = tempfile::tempdir().unwrap();
    let rt = runtime(d.path());
    // The server image: what the bake left.
    let srv = d.path().join("server-tree");
    std::fs::create_dir_all(srv.join("world")).unwrap();
    std::fs::write(srv.join("server.properties"), b"motd=x\n").unwrap();
    std::fs::write(srv.join("world/level.dat"), b"level").unwrap();
    let simg = d.path().join("images/sha256-a.ext4");
    std::fs::create_dir_all(simg.parent().unwrap()).unwrap();
    image(&srv, &simg);

    let root = ensure_root(&rt, &simg).unwrap();
    assert_eq!(root, rt.root_dir(&simg));
    // The rootfs, unpacked once, without lost+found.
    assert_eq!(
        std::fs::read(rt.rootfs_dir.join("sbin/propel-guest-init")).unwrap(),
        b"init"
    );
    assert!(!rt.rootfs_dir.join("lost+found").exists());
    // The root: the rootfs's files hard-linked, the server dir the image's alone.
    assert_eq!(
        std::fs::metadata(root.join("sbin/propel-guest-init"))
            .unwrap()
            .ino(),
        std::fs::metadata(rt.rootfs_dir.join("sbin/propel-guest-init"))
            .unwrap()
            .ino()
    );
    assert_eq!(
        std::fs::read(root.join("srv/server/world/level.dat")).unwrap(),
        b"level"
    );
    assert!(!root.join("srv/server/stale").exists());
    assert!(!root.join("srv/server/lost+found").exists());
    assert_eq!(
        std::fs::read_to_string(root.with_extension("image")).unwrap(),
        simg.display().to_string()
    );
    // Built once: a second call finds it.
    std::fs::write(root.join("marker"), b"").unwrap();
    assert_eq!(ensure_root(&rt, &simg).unwrap(), root);
    assert!(root.join("marker").exists());
    ensure_rootfs(&rt).unwrap();

    // The sweep keeps roots whose image exists, removes the others and interrupted builds.
    let tmp = crate::fsx::temp_sibling(&rt.roots.join("r-half"));
    std::fs::create_dir_all(&tmp).unwrap();
    let orphan = rt.roots.join("r-orphan");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(rt.roots.join("r-lock.lock"), b"").unwrap();
    assert_eq!(sweep_roots(&rt.roots), 2);
    assert!(root.is_dir() && !tmp.exists() && !orphan.exists());
    assert!(rt.roots.join("r-lock.lock").exists(), "plain files stay");
    std::fs::remove_file(&simg).unwrap();
    assert_eq!(sweep_roots(&rt.roots), 1);
    assert!(!root.exists() && !root.with_extension("image").exists());
    assert_eq!(sweep_roots(&d.path().join("none")), 0);
}

#[test]
fn a_bad_image_fails_the_unpack_and_leaves_nothing() {
    let d = tempfile::tempdir().unwrap();
    let img = d.path().join("bad.ext4");
    std::fs::write(&img, vec![0u8; 1 << 20]).unwrap();
    let dst = d.path().join("out");
    assert!(unpack(&img, &dst).is_err());
    assert!(!dst.exists());
    let left: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(left, [std::ffi::OsString::from("bad.ext4")], "no temp dir left");
}

#[test]
fn nothing_to_unmount_is_zero() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(unmount_null_netns(d.path()), 0);
}
