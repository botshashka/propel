//! A Paperclip patched once, on the host, and the direct launch it enables.
//!
//! A Paperclip (Paper, Purpur, Folia) carries bsdiff patches against the vanilla server jar and
//! the libraries the server needs. On every start it hashes the vanilla jar, every library and
//! the patched server jar again (~1.5 s), then starts the server's main class in a class loader
//! over them. Propel does that work once per `(server jar, vanilla jar)`: [`patch`] writes
//! `versions/` and `libraries/` exactly as Paperclip would — each file checked against the
//! sha256 the Paperclip's own `versions.list` / `libraries.list` / `patches.list` pin — into
//! `$PROPEL_HOME/patched/sha256-<key>/`, and its [`Record`] names the main class and the class
//! path, so the image can start `java … -cp <class path> <main class>` without Paperclip.
//!
//! Every path a list names must be a plain relative path ([`crate::jar::plain_rel_path`]), the
//! main class a Java class name, and the record is written last (temp + rename): an absent or
//! unreadable record is a tree to redo, never one to trust. Anything unexpected — no
//! `main-class`, an unknown patch location, a hash that doesn't match — is an error the build
//! answers by baking the classic way (`-jar`, Paperclip in the guest).

use crate::digest::{Digest, Sha256Hex};
use crate::jar::{self, Bundled, Jar, PatchLine};
use crate::store::Store;
use crate::{PropelError, Result};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;

pub const SCHEMA: &str = "propel.patched/v1";
/// The largest file a patch may produce, or a jar entry Propel copies out (Paper's server jar is
/// ~31 MB, its largest library a few MB).
pub const MAX_FILE: u64 = 512 << 20;
/// A Paperclip's list files are small.
const MAX_LIST: u64 = 1 << 20;

/// One file of a patched tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchedFile {
    /// Relative to the server directory (`versions/26.3/paper-26.3.jar`).
    pub path: String,
    pub sha256: Sha256Hex,
    pub bytes: u64,
}

/// `patched/sha256-<key>.json`: what was patched, and how to start it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub schema: String,
    pub server_sha256: Sha256Hex,
    pub vanilla_sha256: Sha256Hex,
    /// `META-INF/main-class`.
    pub main_class: String,
    /// The Paperclip's manifest says `Enable-Native-Access: ALL-UNNAMED`: the direct launch
    /// passes `--enable-native-access=ALL-UNNAMED`, as `-jar` would have granted it.
    pub native_access: bool,
    /// The class path, in Paperclip's order: `versions/…` then `libraries/…`.
    pub classpath: Vec<String>,
    /// Every file of the tree (the class path's, in its order).
    pub files: Vec<PatchedFile>,
}

impl Record {
    /// A record this build can use: its schema, inputs, and only plain relative paths.
    pub fn check(&self, server: &Sha256Hex, vanilla: &Sha256Hex) -> std::result::Result<(), String> {
        if self.schema != SCHEMA {
            return Err(format!("schema {:?}", self.schema));
        }
        if self.server_sha256 != *server || self.vanilla_sha256 != *vanilla {
            return Err("it records other inputs".into());
        }
        jar::parse_main_class(&self.main_class)?;
        let paths: BTreeSet<&str> = self.files.iter().map(|f| f.path.as_str()).collect();
        if paths.len() != self.files.len() || self.files.is_empty() {
            return Err("its file list is empty or repeats a path".into());
        }
        for p in &paths {
            if !jar::plain_rel_path(p) || !(p.starts_with("versions/") || p.starts_with("libraries/")) {
                return Err(format!("{p:?} is not a versions/ or libraries/ path"));
            }
        }
        if self.classpath.iter().any(|c| !paths.contains(c.as_str())) {
            return Err("its class path names a file it doesn't hold".into());
        }
        Ok(())
    }
}

/// The cache key of a patched Paperclip: its jar and the vanilla jar it patches.
pub fn key(server: &Sha256Hex, vanilla: &Sha256Hex) -> Digest {
    Digest::of(format!("{SCHEMA}\0{server}\0{vanilla}").as_bytes())
}

/// What a Paperclip says about itself, read before any patching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub context: jar::DownloadContext,
    pub versions: Vec<Bundled>,
    pub libraries: Vec<Bundled>,
    pub patches: Vec<PatchLine>,
    pub main_class: String,
    pub native_access: bool,
}

/// Reads and checks a Paperclip's metadata. `Ok(None)`: not a Paperclip (no download context).
pub fn meta<R: Read + std::io::Seek>(clip: &mut Jar<R>) -> std::result::Result<Option<Meta>, String> {
    let mut text = |name: &str, required: bool| -> std::result::Result<Option<String>, String> {
        match clip.read(name, MAX_LIST)? {
            Some(b) => String::from_utf8(b)
                .map(Some)
                .map_err(|_| format!("{name} is not UTF-8")),
            None if required => Err(format!("the Paperclip has no {name}")),
            None => Ok(None),
        }
    };
    let Some(ctx) = text(jar::DOWNLOAD_CONTEXT, false)? else {
        return Ok(None);
    };
    let context = jar::parse_download_context(&ctx)?;
    let bundled = |t: &str, what: &str| -> std::result::Result<Vec<Bundled>, String> {
        let list = jar::parse_bundled(t, what)?;
        if let Some(b) = list.iter().find(|b| !jar::plain_rel_path(&b.path)) {
            return Err(format!("{what}: {:?} is not a plain relative path", b.path));
        }
        Ok(list)
    };
    let versions = bundled(
        &text(jar::VERSIONS_LIST, true)?.unwrap_or_default(),
        jar::VERSIONS_LIST,
    )?;
    let libraries = bundled(
        &text(jar::LIBRARIES_LIST, false)?.unwrap_or_default(),
        jar::LIBRARIES_LIST,
    )?;
    if versions.is_empty() {
        return Err(format!("{} names no server jar", jar::VERSIONS_LIST));
    }
    let patches = jar::parse_patches(&text(jar::PATCHES_LIST, false)?.unwrap_or_default())?;
    let main_class = jar::parse_main_class(&text(jar::MAIN_CLASS, true)?.unwrap_or_default())?;
    let native_access = text(jar::MANIFEST, false)?
        .and_then(|m| jar::manifest_attribute(&m, "Enable-Native-Access"))
        .is_some_and(|v| v.split(',').any(|m| m.trim() == "ALL-UNNAMED"));
    Ok(Some(Meta {
        context,
        versions,
        libraries,
        patches,
        main_class,
        native_access,
    }))
}

/// Hashes and counts what passes through.
struct Hashing<W> {
    out: W,
    h: sha2::Sha256,
    n: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.out.write(buf)?;
        self.h.update(&buf[..n]);
        self.n += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

fn sha_of(b: &[u8]) -> Sha256Hex {
    Sha256Hex::of(b)
}

/// The content of `META-INF/<location>/<path>` in `j`, checked against `want`.
fn entry_checked<R: Read + std::io::Seek>(
    j: &mut Jar<R>,
    what: &str,
    name: &str,
    want: &Sha256Hex,
) -> std::result::Result<Vec<u8>, String> {
    let b = j
        .read(name, MAX_FILE)?
        .ok_or_else(|| format!("the {what} has no {name}"))?;
    let got = sha_of(&b);
    if got != *want {
        return Err(format!("{what} {name}: sha256 {got}, expected {want}"));
    }
    Ok(b)
}

/// `bsdiff`'s signed 64-bit integer: little-endian magnitude, the top bit the sign.
fn offtin(b: &[u8]) -> i64 {
    let mut y = [0u8; 8];
    y.copy_from_slice(&b[..8]);
    let neg = y[7] & 0x80 != 0;
    y[7] &= 0x7f;
    let v = i64::from_le_bytes(y);
    if neg { -v } else { v }
}

/// Applies a `BSDIFF40` patch (bzip2-compressed control, diff and extra blocks — the format
/// Paperclip's jbsdiff writes) to `old`. Every length is bounded by the patch's own header and
/// [`MAX_FILE`]; a patch that reads or writes out of range is refused.
pub fn bspatch(old: &[u8], patch: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let corrupt = |m: &str| format!("a corrupt patch: {m}");
    if patch.len() < 32 || &patch[..8] != b"BSDIFF40" {
        return Err(corrupt("no BSDIFF40 header"));
    }
    let (ctrl_len, diff_len, new_len) = (offtin(&patch[8..]), offtin(&patch[16..]), offtin(&patch[24..]));
    let body = patch.len() as i64 - 32;
    if ctrl_len < 0 || diff_len < 0 || new_len < 0 || ctrl_len.saturating_add(diff_len) > body {
        return Err(corrupt("its block lengths don't fit"));
    }
    if new_len as u64 > MAX_FILE {
        return Err(corrupt(&format!("a {new_len}-byte output")));
    }
    let (c, d) = (32 + ctrl_len as usize, 32 + (ctrl_len + diff_len) as usize);
    // No block is ever longer than the output needs (a control triple per output byte at most;
    // Paperclip's jbsdiff allocates `newsize + 1` for both diff and extra and writes the whole
    // buffer), so a small patch never inflates into more than that.
    let new_len = new_len as u64;
    let block = |b: &[u8], what: &str, cap: u64| -> std::result::Result<Vec<u8>, String> {
        let mut out = Vec::new();
        bzip2::read::BzDecoder::new(b)
            .take(cap + 1)
            .read_to_end(&mut out)
            .map_err(|e| corrupt(&format!("bzip2: {e}")))?;
        if out.len() as u64 > cap {
            return Err(corrupt(&format!("its {what} block inflates past {cap} bytes")));
        }
        Ok(out)
    };
    let ctrl = block(&patch[32..c], "control", 24 * (new_len + 1))?;
    let diff = block(&patch[c..d], "diff", new_len + 1)?;
    let extra = block(&patch[d..], "extra", new_len + 1)?;
    let new_len = new_len as usize;
    let mut new = vec![0u8; new_len];
    let (mut newpos, mut oldpos, mut ci, mut di, mut ei) = (0usize, 0i64, 0usize, 0usize, 0usize);
    while newpos < new_len {
        let triple = ctrl
            .get(ci..ci + 24)
            .ok_or_else(|| corrupt("its control block ends early"))?;
        ci += 24;
        let (x, y, z) = (
            offtin(&triple[..8]),
            offtin(&triple[8..16]),
            offtin(&triple[16..]),
        );
        if x < 0 || y < 0 {
            return Err(corrupt("a negative length"));
        }
        let (x, y) = (x as usize, y as usize);
        if newpos + x > new_len || di + x > diff.len() {
            return Err(corrupt("a diff run past the end"));
        }
        for i in 0..x {
            let mut byte = diff[di + i];
            let o = oldpos.saturating_add(i as i64);
            if o >= 0 && (o as usize) < old.len() {
                byte = byte.wrapping_add(old[o as usize]);
            }
            new[newpos + i] = byte;
        }
        newpos += x;
        di += x;
        oldpos = oldpos.saturating_add(x as i64);
        if newpos + y > new_len || ei + y > extra.len() {
            return Err(corrupt("an extra run past the end"));
        }
        new[newpos..newpos + y].copy_from_slice(&extra[ei..ei + y]);
        newpos += y;
        ei += y;
        oldpos = oldpos
            .checked_add(z)
            .ok_or_else(|| corrupt("an offset overflow"))?;
    }
    Ok(new)
}

/// Writes `bytes` at `dir/rel` (0644), creating its parents.
fn write_file(dir: &Path, rel: &str, bytes: &[u8]) -> std::result::Result<(), String> {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    // Synced before the tree is renamed into place and its record written.
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&p)?;
        std::io::Write::write_all(&mut f, bytes)?;
        crate::fsx::fsync(&f)
    };
    write().map_err(|e| format!("write {}: {e}", p.display()))
}

/// Patches the Paperclip `clip` against the vanilla jar `vanilla` into `out` (`versions/`,
/// `libraries/`), as Paperclip's own first start would: a listed file is the output of its
/// patch (the original out of the vanilla jar, the patch out of the Paperclip, all three hashes
/// checked), else copied from the Paperclip's `META-INF/<location>/<path>`, else from the
/// vanilla jar's; every file must hash to what its list pins.
pub fn patch(
    clip_path: &Path,
    vanilla_path: &Path,
    server_sha256: Sha256Hex,
    vanilla_sha256: Sha256Hex,
    out: &Path,
) -> std::result::Result<Record, String> {
    let mut clip = jar::open(clip_path)?;
    let m = meta(&mut clip)?.ok_or("not a Paperclip (no META-INF/download-context)")?;
    if m.context.sha256 != vanilla_sha256 {
        return Err(format!(
            "its download context pins vanilla jar {}, not {vanilla_sha256}",
            m.context.sha256
        ));
    }
    let mut vanilla = jar::open(vanilla_path)?;
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for (location, list) in [("versions", &m.versions), ("libraries", &m.libraries)] {
        for b in list {
            let rel = format!("{location}/{}", b.path);
            if !seen.insert(rel.clone()) {
                return Err(format!("{location}.list names {} twice", b.path));
            }
            let name = format!("META-INF/{location}/{}", b.path);
            let p = m
                .patches
                .iter()
                .find(|p| p.location == location && p.output == b.path);
            let bytes = match p {
                Some(p) => {
                    if p.output_sha256 != b.sha256 {
                        return Err(format!(
                            "{}: patches.list and {location}.list disagree on its sha256",
                            b.path
                        ));
                    }
                    let original = entry_checked(
                        &mut vanilla,
                        "vanilla jar",
                        &format!("META-INF/{location}/{}", p.original),
                        &p.original_sha256,
                    )?;
                    let diff = entry_checked(
                        &mut clip,
                        "Paperclip",
                        &format!("META-INF/{location}/{}", p.patch),
                        &p.patch_sha256,
                    )?;
                    bspatch(&original, &diff).map_err(|e| format!("{}: {e}", p.patch))?
                }
                None if clip.contains(&name) => entry_checked(&mut clip, "Paperclip", &name, &b.sha256)?,
                None => entry_checked(&mut vanilla, "vanilla jar", &name, &b.sha256)?,
            };
            let got = sha_of(&bytes);
            if got != b.sha256 {
                return Err(format!("{rel}: sha256 {got}, its list pins {}", b.sha256));
            }
            write_file(out, &rel, &bytes)?;
            files.push(PatchedFile {
                path: rel,
                sha256: got,
                bytes: bytes.len() as u64,
            });
        }
    }
    // Paperclip puts every patch's output on its class path: one no list names would be missing
    // from a direct launch's.
    if let Some(p) = m
        .patches
        .iter()
        .find(|p| !seen.contains(&format!("{}/{}", p.location, p.output)))
    {
        return Err(format!(
            "patches.list patches {}/{}, which no list names",
            p.location, p.output
        ));
    }
    Ok(Record {
        schema: SCHEMA.into(),
        server_sha256,
        vanilla_sha256,
        main_class: m.main_class,
        native_access: m.native_access,
        classpath: files.iter().map(|f| f.path.clone()).collect(),
        files,
    })
}

/// The patched tree of `(server, vanilla)` in `store`, patched now unless a complete one is
/// cached. One patch per key at a time (`locks/patch-<key>.lock`); the tree is written beside
/// it and renamed into place, then its record. Errors are plain messages: the build falls back
/// to the classic bake on any of them.
pub fn ensure(
    store: &Store,
    server: Sha256Hex,
    vanilla: Sha256Hex,
) -> std::result::Result<(Record, bool), String> {
    let key = key(&server, &vanilla);
    let _lock = crate::fsx::lock_file(&store.patch_lock(&key), true)
        .map_err(|e| e.to_string())?
        .expect("a blocking lock is always taken");
    if let Some(r) = cached(store, &key, &server, &vanilla) {
        return Ok((r, true));
    }
    let dir = store.patched(&key);
    crate::fsx::remove_any(&dir).map_err(|e| e.to_string())?;
    let tmp = store.patched_tmp(&crate::store::op_id());
    let guard = crate::fsx::RemoveOnDrop::new(&tmp);
    let record = patch(&store.blob(&server), &store.blob(&vanilla), server, vanilla, &tmp)?;
    std::fs::rename(&tmp, &dir).map_err(|e| format!("rename {}: {e}", tmp.display()))?;
    guard.disarm();
    crate::fsx::sync_dir(&store.patched_dir()).map_err(|e| e.to_string())?;
    crate::fsx::write_json(&store.patched_meta(&key), &record, 0o444).map_err(|e| e.to_string())?;
    Ok((record, false))
}

/// A complete cached tree's record: readable, for these inputs, every file present at its size.
pub fn cached(store: &Store, key: &Digest, server: &Sha256Hex, vanilla: &Sha256Hex) -> Option<Record> {
    let r: Record = serde_json::from_slice(&std::fs::read(store.patched_meta(key)).ok()?).ok()?;
    r.check(server, vanilla).ok()?;
    let dir = store.patched(key);
    r.files
        .iter()
        .all(|f| {
            std::fs::symlink_metadata(dir.join(&f.path))
                .is_ok_and(|m| m.file_type().is_file() && m.len() == f.bytes)
        })
        .then_some(r)
}

/// Copies the patched tree into the server directory `dst`, hashing every file on the way: a
/// file that changed since it was patched fails the build (`Internal`) and the tree is dropped,
/// so the next build patches it again.
pub fn stage(store: &Store, r: &Record, dst: &Path) -> Result<()> {
    let key = key(&r.server_sha256, &r.vanilla_sha256);
    let src = store.patched(&key);
    for f in &r.files {
        crate::fsx::check_no_symlinks(dst, Path::new(&f.path))?;
        let from = src.join(&f.path);
        let to = dst.join(&f.path);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| PropelError::io("create", parent, e))?;
        }
        let mut input = std::fs::File::open(&from).map_err(|e| PropelError::io("read", &from, e))?;
        let file = std::fs::File::create(&to).map_err(|e| PropelError::io("write", &to, e))?;
        let mut w = Hashing {
            out: std::io::BufWriter::new(file),
            h: sha2::Sha256::new(),
            n: 0,
        };
        std::io::copy(&mut input, &mut w).map_err(|e| PropelError::io("copy", &from, e))?;
        w.flush().map_err(|e| PropelError::io("write", &to, e))?;
        let got = Sha256Hex(w.h.finalize().into());
        if got != f.sha256 || w.n != f.bytes {
            let _ = crate::fsx::remove_any(&store.patched_meta(&key));
            return Err(PropelError::Internal(format!(
                "the patched {} changed since it was patched (sha256 {got}, recorded {}); \
                 build again to patch it anew",
                f.path, f.sha256
            )));
        }
        crate::fsx::chmod(&to, 0o644)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
