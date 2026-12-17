use super::*;
use crate::jar::tests::{CONTEXT, write_jar};
use std::io::Write;

fn bz(b: &[u8]) -> Vec<u8> {
    let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

fn offtout(v: i64) -> [u8; 8] {
    let mut b = v.unsigned_abs().to_le_bytes();
    if v < 0 {
        b[7] |= 0x80;
    }
    b
}

/// A `BSDIFF40` patch from `(diff run, extra run, seek)` triples over `old` that yields `new`.
fn bsdiff(ctrl: &[(i64, i64, i64)], diff: &[u8], extra: &[u8], new_len: i64) -> Vec<u8> {
    let mut c = Vec::new();
    for (x, y, z) in ctrl {
        c.extend(offtout(*x));
        c.extend(offtout(*y));
        c.extend(offtout(*z));
    }
    let (c, d, e) = (bz(&c), bz(diff), bz(extra));
    let mut p = b"BSDIFF40".to_vec();
    p.extend(offtout(c.len() as i64));
    p.extend(offtout(d.len() as i64));
    p.extend(offtout(new_len));
    p.extend(c);
    p.extend(d);
    p.extend(e);
    p
}

/// A patch turning `old` into `new`: a byte-wise diff over their common length, the rest extra.
fn simple_patch(old: &[u8], new: &[u8]) -> Vec<u8> {
    let n = old.len().min(new.len());
    let diff: Vec<u8> = (0..n).map(|i| new[i].wrapping_sub(old[i])).collect();
    bsdiff(
        &[(n as i64, (new.len() - n) as i64, 0)],
        &diff,
        &new[n..],
        new.len() as i64,
    )
}

#[test]
fn offtin_reads_sign_magnitude() {
    for v in [0i64, 1, 255, 1 << 40, -1, -(1 << 33)] {
        assert_eq!(offtin(&offtout(v)), v);
    }
}

#[test]
fn bspatch_applies_diff_extra_and_seeks() {
    let old = b"the quick brown fox jumps".to_vec();
    let new = b"the quick red fox jumps over it".to_vec();
    assert_eq!(bspatch(&old, &simple_patch(&old, &new)).unwrap(), new);
    // A seek back reads `old` again; a diff run past `old`'s end adds nothing.
    let p = bsdiff(&[(3, 1, -3), (5, 0, 0)], &[0, 0, 0, 0, 0, 0, 0, 1], b"-", 9);
    assert_eq!(bspatch(b"abc", &p).unwrap(), b"abc-abc\0\x01");
    // An empty output needs no control triple.
    assert_eq!(bspatch(b"x", &bsdiff(&[], &[], &[], 0)).unwrap(), b"");
    // Paperclip's jbsdiff writes `newsize + 1` bytes for both diff and extra (trailing zeros).
    let padded = bsdiff(&[(3, 2, 0)], &[0, 0, 0, 0, 0, 0], b"de\0\0\0\0", 5);
    assert_eq!(bspatch(b"abc", &padded).unwrap(), b"abcde");
}

#[test]
fn bspatch_refuses_corrupt_patches() {
    let old = b"0123456789";
    let good = simple_patch(old, b"0123456789AB");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "no BSDIFF40 header",
            b"BSDIFF39".iter().copied().chain([0; 24]).collect(),
        ),
        ("no BSDIFF40 header", b"short".to_vec()),
        ("block lengths", {
            let mut p = good.clone();
            p[8..16].copy_from_slice(&offtout(1 << 40));
            p
        }),
        ("block lengths", {
            let mut p = good.clone();
            p[24..32].copy_from_slice(&offtout(-5));
            p
        }),
        ("-byte output", {
            let mut p = good.clone();
            p[24..32].copy_from_slice(&offtout((MAX_FILE + 1) as i64));
            p
        }),
        ("bzip2", {
            let mut p = good.clone();
            p[34] ^= 0xff;
            p
        }),
        ("control block ends early", bsdiff(&[(1, 0, 0)], &[0], &[], 5)),
        ("negative length", bsdiff(&[(-1, 0, 0)], &[], &[], 5)),
        ("diff run past the end", bsdiff(&[(6, 0, 0)], &[0; 5], &[], 5)),
        // No block inflates past what the output needs (`new_len + 1` for jbsdiff's padded
        // diff/extra buffers): a bzip2 bomb is cut off.
        (
            "diff block inflates past 6 bytes",
            bsdiff(&[(5, 0, 0)], &[0; 7], &[], 5),
        ),
        (
            "extra block inflates past 6 bytes",
            bsdiff(&[(0, 5, 0)], &[], &[0; 1 << 20], 5),
        ),
        (
            "control block inflates past 144 bytes",
            bsdiff(&[(0, 0, 0); 7], &[], &[], 5),
        ),
        ("diff run past the end", bsdiff(&[(4, 0, 0)], &[0; 2], &[], 5)),
        ("extra run past the end", bsdiff(&[(0, 6, 0)], &[], &[0; 5], 5)),
        ("extra run past the end", bsdiff(&[(0, 3, 0)], &[], &[0; 2], 5)),
        (
            "offset overflow",
            bsdiff(&[(0, 1, i64::MAX), (0, 1, 1)], &[], &[0, 0], 5),
        ),
    ];
    for (want, p) in cases {
        let e = bspatch(old, &p).unwrap_err();
        assert!(e.contains(want), "{want}: {e}");
    }
}

const MAIN: &[u8] = b"org.bukkit.craftbukkit.Main\n";

/// A fake Paperclip and its vanilla jar: `versions/1.0/server-1.0.jar` patched into
/// `versions/1.0/paper-1.0.jar`, one library bundled in the Paperclip, one only in the vanilla.
pub(crate) struct Fixture {
    _dir: tempfile::TempDir,
    pub(crate) clip: std::path::PathBuf,
    pub(crate) vanilla: std::path::PathBuf,
    vanilla_sha: Sha256Hex,
    pub(crate) paper: Vec<u8>,
}

fn line(sha: &Sha256Hex, id: &str, path: &str) -> String {
    format!("{sha}\t{id}\t{path}\n")
}

fn fixture_with(edit: impl FnOnce(&mut Vec<(String, Vec<u8>)>, &mut Vec<(String, Vec<u8>)>)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let server = b"vanilla server classes".to_vec();
    let paper = b"vanilla server classes, patched by Paper".to_vec();
    let lib_a = b"library a".to_vec();
    let lib_b = b"library b".to_vec();
    let diff = simple_patch(&server, &paper);
    let mut vanilla = vec![
        ("META-INF/versions/1.0/server-1.0.jar".to_owned(), server.clone()),
        ("META-INF/libraries/org/b/b-1.jar".to_owned(), lib_b.clone()),
    ];
    let mut entries: Vec<(String, Vec<u8>)> =
        vec![("META-INF/libraries/org/a/a-1.jar".into(), lib_a.clone())];
    edit(&mut entries, &mut vanilla);
    let vrefs: Vec<(&str, &[u8], bool)> = vanilla
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice(), true))
        .collect();
    let vanilla_path = write_jar(dir.path(), "vanilla.jar", &vrefs);
    let vanilla_sha = Sha256Hex::of(&std::fs::read(&vanilla_path).unwrap());
    let ctx = format!("{vanilla_sha}\thttps://example.invalid/server.jar\tmojang_1.0.jar\n");
    let patches = format!(
        "versions\t{}\t{}\t{}\t1.0/server-1.0.jar\t1.0/server-1.0.jar.patch\t1.0/paper-1.0.jar\n",
        Sha256Hex::of(&server),
        Sha256Hex::of(&diff),
        Sha256Hex::of(&paper)
    );
    let mut all: Vec<(String, Vec<u8>)> = vec![
        ("META-INF/MANIFEST.MF".into(), b"Manifest-Version: 1.0\r\nMain-Class: io.papermc.paperclip.Main\r\nEnable-Native-Access: ALL-UNNAMED\r\n\r\n".to_vec()),
        ("META-INF/download-context".into(), ctx.into_bytes()),
        ("META-INF/versions.list".into(), line(&Sha256Hex::of(&paper), "1.0", "1.0/paper-1.0.jar").into_bytes()),
        ("META-INF/libraries.list".into(), (line(&Sha256Hex::of(&lib_a), "org:a:1", "org/a/a-1.jar") + &line(&Sha256Hex::of(&lib_b), "org:b:1", "org/b/b-1.jar")).into_bytes()),
        ("META-INF/patches.list".into(), patches.into_bytes()),
        ("META-INF/main-class".into(), MAIN.to_vec()),
        ("META-INF/versions/1.0/server-1.0.jar.patch".into(), diff),
    ];
    // Overrides by name, additions at the end.
    for (n, b) in entries {
        match all.iter_mut().find(|(m, _)| *m == n) {
            Some(e) => e.1 = b,
            None => all.push((n, b)),
        }
    }
    all.retain(|(_, b)| b != b"<drop>");
    let refs: Vec<(&str, &[u8], bool)> = all
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice(), true))
        .collect();
    let clip = write_jar(dir.path(), "paper.jar", &refs);
    Fixture {
        clip,
        vanilla: vanilla_path,
        vanilla_sha,
        paper,
        _dir: dir,
    }
}

pub(crate) fn fixture() -> Fixture {
    fixture_with(|_, _| {})
}

fn run(f: &Fixture, out: &Path) -> std::result::Result<Record, String> {
    patch(
        &f.clip,
        &f.vanilla,
        Sha256Hex::of(&std::fs::read(&f.clip).unwrap()),
        f.vanilla_sha,
        out,
    )
}

#[test]
fn patches_like_paperclip_and_records_the_direct_launch() {
    let f = fixture();
    let out = tempfile::tempdir().unwrap();
    let r = run(&f, out.path()).unwrap();
    assert_eq!(r.main_class, "org.bukkit.craftbukkit.Main");
    assert!(r.native_access);
    assert_eq!(
        r.classpath,
        [
            "versions/1.0/paper-1.0.jar",
            "libraries/org/a/a-1.jar",
            "libraries/org/b/b-1.jar"
        ]
    );
    assert_eq!(
        std::fs::read(out.path().join("versions/1.0/paper-1.0.jar")).unwrap(),
        f.paper
    );
    assert_eq!(
        std::fs::read(out.path().join("libraries/org/a/a-1.jar")).unwrap(),
        b"library a"
    );
    // Not in the Paperclip: out of the vanilla bundler.
    assert_eq!(
        std::fs::read(out.path().join("libraries/org/b/b-1.jar")).unwrap(),
        b"library b"
    );
    r.check(&r.server_sha256, &f.vanilla_sha).unwrap();
}

#[test]
fn refuses_anything_unexpected() {
    let bad = Sha256Hex([7; 32]);
    type Entries = Vec<(String, Vec<u8>)>;
    type Edit = Box<dyn FnOnce(&mut Entries, &mut Entries)>;
    let cases: Vec<(&str, Edit)> = vec![
        (
            "no META-INF/main-class",
            Box::new(|c, _| c.push(("META-INF/main-class".into(), b"<drop>".to_vec()))),
        ),
        (
            "not a Java class name",
            Box::new(|c, _| c.push(("META-INF/main-class".into(), b"../evil".to_vec()))),
        ),
        (
            "not a plain relative path",
            Box::new(move |c, _| {
                c.push((
                    "META-INF/libraries.list".into(),
                    line(&bad, "x", "../x.jar").into_bytes(),
                ))
            }),
        ),
        (
            "names no server jar",
            Box::new(|c, _| c.push(("META-INF/versions.list".into(), b"\n".to_vec()))),
        ),
        (
            "names org/a/a-1.jar twice",
            Box::new(|c, _| {
                let l = line(&Sha256Hex::of(b"library a"), "org:a:1", "org/a/a-1.jar");
                c.push(("META-INF/libraries.list".into(), format!("{l}{l}").into_bytes()));
            }),
        ),
        (
            "expected 0707",
            Box::new(move |c, _| {
                c.push((
                    "META-INF/libraries.list".into(),
                    line(&bad, "org:a:1", "org/a/a-1.jar").into_bytes(),
                ))
            }),
        ),
        (
            "has no META-INF/libraries/org/z.jar",
            Box::new(move |c, _| {
                c.push((
                    "META-INF/libraries.list".into(),
                    line(&bad, "z", "org/z.jar").into_bytes(),
                ))
            }),
        ),
        (
            "vanilla jar META-INF/versions/1.0/server-1.0.jar: sha256",
            Box::new(|_, v| v[0].1 = b"tampered".to_vec()),
        ),
        (
            "Paperclip META-INF/versions/1.0/server-1.0.jar.patch: sha256",
            Box::new(|c, _| {
                c.push((
                    "META-INF/versions/1.0/server-1.0.jar.patch".into(),
                    b"tampered".to_vec(),
                ))
            }),
        ),
        (
            "disagree on its sha256",
            Box::new(move |c, _| {
                c.push((
                    "META-INF/versions.list".into(),
                    line(&bad, "1.0", "1.0/paper-1.0.jar").into_bytes(),
                ))
            }),
        ),
        (
            // Both lists pin an output the patch doesn't produce.
            "1.0/paper-1.0.jar: sha256",
            Box::new(move |c, _| {
                let server = b"vanilla server classes".to_vec();
                let diff = simple_patch(&server, b"vanilla server classes, patched by Paper");
                c.push((
                    "META-INF/versions.list".into(),
                    line(&bad, "1.0", "1.0/paper-1.0.jar").into_bytes(),
                ));
                c.push((
                    "META-INF/patches.list".into(),
                    format!(
                        "versions\t{}\t{}\t{bad}\t1.0/server-1.0.jar\t1.0/server-1.0.jar.patch\t1.0/paper-1.0.jar\n",
                        Sha256Hex::of(&server),
                        Sha256Hex::of(&diff),
                    )
                    .into_bytes(),
                ));
            }),
        ),
        (
            // Paperclip would put its output on the class path: a direct launch can't leave it out.
            "patches libraries/org/c/c-1.jar, which no list names",
            Box::new(|c, _| {
                let server = b"vanilla server classes".to_vec();
                let paper = b"vanilla server classes, patched by Paper".to_vec();
                let diff = simple_patch(&server, &paper);
                let line = |out: &str| {
                    format!(
                        "{{loc}}\t{}\t{}\t{}\t1.0/server-1.0.jar\t1.0/server-1.0.jar.patch\t{out}\n",
                        Sha256Hex::of(&server),
                        Sha256Hex::of(&diff),
                        Sha256Hex::of(&paper)
                    )
                };
                c.push((
                    "META-INF/patches.list".into(),
                    (line("1.0/paper-1.0.jar").replace("{loc}", "versions")
                        + &line("org/c/c-1.jar").replace("{loc}", "libraries"))
                        .into_bytes(),
                ));
            }),
        ),
        (
            "unknown location",
            Box::new(|c, _| {
                c.push((
                    "META-INF/patches.list".into(),
                    format!("other\t{0}\t{0}\t{0}\ta\tb\tc\n", Sha256Hex([1; 32])).into_bytes(),
                ))
            }),
        ),
        (
            "not a Paperclip",
            Box::new(|c, _| c.push(("META-INF/download-context".into(), b"<drop>".to_vec()))),
        ),
        (
            "download context pins",
            Box::new(|c, _| c.push(("META-INF/download-context".into(), CONTEXT.as_bytes().to_vec()))),
        ),
    ];
    for (want, edit) in cases {
        let f = fixture_with(edit);
        let out = tempfile::tempdir().unwrap();
        let e = run(&f, out.path()).unwrap_err();
        assert!(e.contains(want), "{want}: {e}");
    }
}

#[test]
fn records_are_checked_before_they_are_trusted() {
    let f = fixture();
    let out = tempfile::tempdir().unwrap();
    let r = run(&f, out.path()).unwrap();
    let (s, v) = (r.server_sha256, r.vanilla_sha256);
    let mut cases: Vec<(&str, Record)> = Vec::new();
    let mut with = |want, edit: &dyn Fn(&mut Record)| {
        let mut x = r.clone();
        edit(&mut x);
        cases.push((want, x));
    };
    with("schema", &|x| x.schema = "propel.patched/v0".into());
    with("other inputs", &|x| x.vanilla_sha256 = Sha256Hex([0; 32]));
    with("Java class name", &|x| x.main_class = "a b".into());
    with("repeats a path", &|x| x.files.push(x.files[0].clone()));
    with("repeats a path", &|x| x.files.clear());
    with("not a versions/ or libraries/ path", &|x| {
        x.files[0].path = "plugins/x.jar".into()
    });
    with("not a versions/ or libraries/ path", &|x| {
        x.files[0].path = "versions/../x.jar".into()
    });
    with("doesn't hold", &|x| x.classpath.push("libraries/none.jar".into()));
    for (want, x) in cases {
        let e = x.check(&s, &v).unwrap_err();
        assert!(e.contains(want), "{want}: {e}");
    }
}

// Patched trees live in the Linux daemon's store (records are read-only files, replaced in place).
#[cfg(unix)]
#[test]
fn ensure_patches_once_and_stage_verifies_every_file() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(&home.path().join("home"), &home.path().join("run"));
    let f = fixture();
    let (server, _) = store.put_blob_file(&f.clip).unwrap();
    let (vanilla, _) = store.put_blob_file(&f.vanilla).unwrap();
    let (r, cached) = ensure(&store, server, vanilla).unwrap();
    assert!(!cached);
    let (again, cached) = ensure(&store, server, vanilla).unwrap();
    assert!(cached);
    assert_eq!(again, r);
    let k = key(&server, &vanilla);
    assert!(store.patched_meta(&k).is_file());
    assert_eq!(Store::cache_key(&format!("{}.json", k.file_stem())), Some(k));
    assert_eq!(Store::cache_key(&k.file_stem()), Some(k));

    let dst = tempfile::tempdir().unwrap();
    stage(&store, &r, dst.path()).unwrap();
    assert_eq!(
        std::fs::read(dst.path().join("versions/1.0/paper-1.0.jar")).unwrap(),
        f.paper
    );

    // A file of another size isn't a complete tree: patched again.
    let lib = store.patched(&k).join("libraries/org/a/a-1.jar");
    std::fs::write(&lib, b"short").unwrap();
    assert!(cached_after(&store, &k, &server, &vanilla).is_none());
    let (_, cached) = ensure(&store, server, vanilla).unwrap();
    assert!(!cached);
    // Same size, other bytes: staging catches it and drops the record.
    std::fs::write(&lib, b"library A").unwrap();
    let dst = tempfile::tempdir().unwrap();
    let e = stage(&store, &r, dst.path()).unwrap_err().to_string();
    assert!(e.contains("changed since it was patched"), "{e}");
    assert!(!store.patched_meta(&k).exists());
    // A failed patch leaves nothing behind.
    let (bad, _) = store.put_blob_file(&f.vanilla).unwrap();
    let e = ensure(&store, bad, bad).unwrap_err();
    assert!(e.contains("not a Paperclip"), "{e}");
    assert_eq!(
        std::fs::read_dir(store.patched_dir())
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp-"))
            .count(),
        0
    );
}

#[cfg(unix)]
fn cached_after(store: &Store, k: &Digest, s: &Sha256Hex, v: &Sha256Hex) -> Option<Record> {
    cached(store, k, s, v)
}

/// Patches a real Paperclip: `PROPEL_PAPERCLIP=<paper.jar> PROPEL_VANILLA=<mojang jar>`
/// `cargo test -p propel-core paperclip -- --ignored`, compared with what Paperclip itself wrote
/// when `PROPEL_PAPERCLIP_OUT` names its server directory.
#[test]
#[ignore = "needs a real Paperclip and vanilla jar"]
fn patches_a_real_paperclip() {
    let (Ok(clip), Ok(vanilla)) = (std::env::var("PROPEL_PAPERCLIP"), std::env::var("PROPEL_VANILLA")) else {
        // The root-only `--ignored` run doesn't set them: nothing to compare.
        crate::logln!("skipped: set PROPEL_PAPERCLIP and PROPEL_VANILLA");
        return;
    };
    let s = Sha256Hex::of(&std::fs::read(&clip).unwrap());
    let v = Sha256Hex::of(&std::fs::read(&vanilla).unwrap());
    let out = tempfile::tempdir().unwrap();
    let t = std::time::Instant::now();
    let r = patch(Path::new(&clip), Path::new(&vanilla), s, v, out.path()).unwrap();
    crate::logln!(
        "patched {} files in {:?}: {}",
        r.files.len(),
        t.elapsed(),
        r.main_class
    );
    if let Ok(theirs) = std::env::var("PROPEL_PAPERCLIP_OUT") {
        for f in &r.files {
            let b = std::fs::read(Path::new(&theirs).join(&f.path)).unwrap();
            assert_eq!(Sha256Hex::of(&b), f.sha256, "{}", f.path);
        }
    }
}
