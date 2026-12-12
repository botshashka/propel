//! Reading single entries out of a jar (a zip): a Paperclip's `META-INF/download-context`, a
//! plugin's `plugin.yml`, the vanilla bundler's `META-INF/libraries.list`.
//!
//! Only what those need: the central directory (no zip64, no encryption), stored and deflated
//! entries, every entry's CRC checked, and a size cap on what is inflated.

use crate::digest::Sha256Hex;
use std::io::{Read, Seek, SeekFrom};

/// One central directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    method: u16,
    flags: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    offset: u64,
}

/// An open jar.
#[derive(Debug)]
pub struct Jar<R> {
    r: R,
    entries: Vec<Entry>,
}

const EOCD: u32 = 0x0605_4b50;
const CDH: u32 = 0x0201_4b50;
const LFH: u32 = 0x0403_4b50;

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn io(e: std::io::Error) -> String {
    format!("reading the jar: {e}")
}

impl<R: Read + Seek> Jar<R> {
    /// Reads the central directory.
    pub fn open(mut r: R) -> Result<Jar<R>, String> {
        let len = r.seek(SeekFrom::End(0)).map_err(io)?;
        // The end record is 22 bytes plus a comment of at most 65535.
        let tail_len = len.min(22 + 65_535);
        r.seek(SeekFrom::Start(len - tail_len)).map_err(io)?;
        let mut tail = vec![0u8; usize::try_from(tail_len).expect("≤ 64 KiB")];
        r.read_exact(&mut tail).map_err(io)?;
        let at = (0..tail.len().saturating_sub(21))
            .rev()
            .find(|&i| u32_at(&tail, i) == EOCD)
            .ok_or("not a zip file (no end of central directory)")?;
        let e = &tail[at..];
        let count = u16_at(e, 10);
        let (cd_size, cd_off) = (u64::from(u32_at(e, 12)), u64::from(u32_at(e, 16)));
        if count == 0xffff || cd_off == 0xffff_ffff || cd_size == 0xffff_ffff {
            return Err("zip64 jars are not supported".into());
        }
        if cd_off.checked_add(cd_size).is_none_or(|end| end > len) {
            return Err("the central directory lies outside the file".into());
        }
        r.seek(SeekFrom::Start(cd_off)).map_err(io)?;
        let mut cd = vec![0u8; usize::try_from(cd_size).map_err(|_| "central directory too large")?];
        r.read_exact(&mut cd).map_err(io)?;
        let mut entries = Vec::with_capacity(usize::from(count));
        let mut i = 0;
        for _ in 0..count {
            if i + 46 > cd.len() || u32_at(&cd, i) != CDH {
                return Err("a corrupt central directory".into());
            }
            let (n, x, c) = (
                usize::from(u16_at(&cd, i + 28)),
                usize::from(u16_at(&cd, i + 30)),
                usize::from(u16_at(&cd, i + 32)),
            );
            let name = cd.get(i + 46..i + 46 + n).ok_or("a corrupt central directory")?;
            entries.push(Entry {
                name: String::from_utf8_lossy(name).into_owned(),
                flags: u16_at(&cd, i + 8),
                method: u16_at(&cd, i + 10),
                crc: u32_at(&cd, i + 16),
                compressed: u64::from(u32_at(&cd, i + 20)),
                size: u64::from(u32_at(&cd, i + 24)),
                offset: u64::from(u32_at(&cd, i + 42)),
            });
            i += 46 + n + x + c;
        }
        Ok(Jar { r, entries })
    }

    /// Every entry's name, in directory order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    /// The content of entry `name`, `None` when there is none. Refused when it inflates past
    /// `max` bytes, and when two entries carry the name: Java reads one of them, Propel can't
    /// know it checked the same one.
    pub fn read(&mut self, name: &str, max: u64) -> Result<Option<Vec<u8>>, String> {
        let mut named = self.entries.iter().filter(|e| e.name == name);
        let Some(e) = named.next().cloned() else {
            return Ok(None);
        };
        if named.next().is_some() {
            return Err(format!("{name}: the jar has more than one entry by that name"));
        }
        if e.size > max {
            return Err(format!("{name}: {} bytes, more than the {max} read", e.size));
        }
        if e.flags & 1 != 0 {
            return Err(format!("{name}: encrypted"));
        }
        self.r.seek(SeekFrom::Start(e.offset)).map_err(io)?;
        let mut h = [0u8; 30];
        self.r.read_exact(&mut h).map_err(io)?;
        if u32_at(&h, 0) != LFH {
            return Err(format!("{name}: a corrupt local header"));
        }
        let skip = i64::from(u16_at(&h, 26)) + i64::from(u16_at(&h, 28));
        self.r.seek(SeekFrom::Current(skip)).map_err(io)?;
        let raw = (&mut self.r).take(e.compressed);
        let mut out = Vec::new();
        let n = match e.method {
            0 => raw.take(max + 1).read_to_end(&mut out),
            8 => flate2::read::DeflateDecoder::new(raw)
                .take(max + 1)
                .read_to_end(&mut out),
            m => return Err(format!("{name}: compression method {m} is not supported")),
        }
        .map_err(|e| format!("{name}: {e}"))?;
        if n as u64 != e.size {
            return Err(format!("{name}: {n} bytes, the directory says {}", e.size));
        }
        let mut crc = flate2::Crc::new();
        crc.update(&out);
        if crc.sum() != e.crc {
            return Err(format!("{name}: CRC mismatch"));
        }
        Ok(Some(out))
    }
}

/// Opens the jar at `path`.
pub fn open(path: &std::path::Path) -> Result<Jar<std::fs::File>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Jar::open(f)
}

/// Cap for the small text entries read here.
const MAX_TEXT: u64 = 1 << 20;

/// A Paperclip's `META-INF/download-context`: the vanilla jar it patches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadContext {
    pub sha256: Sha256Hex,
    pub url: String,
    /// Its name under `cache/` (`mojang_26.3.jar`).
    pub file: String,
}

pub const DOWNLOAD_CONTEXT: &str = "META-INF/download-context";

/// Parses `sha256<TAB>url<TAB>filename`.
pub fn parse_download_context(text: &str) -> Result<DownloadContext, String> {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
    let parts: Vec<&str> = line.trim().split('\t').collect();
    let [sha, url, file] = parts.as_slice() else {
        return Err(format!(
            "{DOWNLOAD_CONTEXT}: expected sha256<TAB>url<TAB>file, got {line:?}"
        ));
    };
    let sha256 = sha
        .parse()
        .map_err(|_| format!("{DOWNLOAD_CONTEXT}: {sha:?} is not a sha256"))?;
    let plain = !file.is_empty()
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && !file.starts_with('.');
    if !url.starts_with("https://") || !plain {
        return Err(format!("{DOWNLOAD_CONTEXT}: unexpected {line:?}"));
    }
    Ok(DownloadContext {
        sha256,
        url: (*url).to_owned(),
        file: (*file).to_owned(),
    })
}

/// The download context of the Paperclip at `path`; `None` when it has none (not a Paperclip).
pub fn download_context(path: &std::path::Path) -> Result<Option<DownloadContext>, String> {
    let mut jar = open(path)?;
    match jar.read(DOWNLOAD_CONTEXT, MAX_TEXT)? {
        None => Ok(None),
        Some(b) => parse_download_context(&String::from_utf8_lossy(&b)).map(Some),
    }
}

/// One `sha256<TAB>id<TAB>path` line of the vanilla bundler's `META-INF/libraries.list` /
/// `versions.list`: the file it unpacks to `libraries/<path>` / `versions/<path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundled {
    pub sha256: Sha256Hex,
    pub id: String,
    pub path: String,
}

pub const LIBRARIES_LIST: &str = "META-INF/libraries.list";
pub const VERSIONS_LIST: &str = "META-INF/versions.list";

pub fn parse_bundled(text: &str, what: &str) -> Result<Vec<Bundled>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let parts: Vec<&str> = l.trim_end().split('\t').collect();
            let [sha, id, path] = parts.as_slice() else {
                return Err(format!("{what}: expected sha256<TAB>id<TAB>path, got {l:?}"));
            };
            Ok(Bundled {
                sha256: sha
                    .parse()
                    .map_err(|_| format!("{what}: {sha:?} is not a sha256"))?,
                id: (*id).to_owned(),
                path: (*path).to_owned(),
            })
        })
        .collect()
}

/// The vanilla bundler's `(libraries.list, versions.list)`.
pub fn bundled(path: &std::path::Path) -> Result<(Vec<Bundled>, Vec<Bundled>), String> {
    let mut jar = open(path)?;
    let mut list = |name: &str| -> Result<Vec<Bundled>, String> {
        let b = jar
            .read(name, MAX_TEXT)?
            .ok_or_else(|| format!("the vanilla jar has no {name}"))?;
        parse_bundled(&String::from_utf8_lossy(&b), name)
    };
    Ok((list(LIBRARIES_LIST)?, list(VERSIONS_LIST)?))
}

/// Folia runs only plugins that declare `folia-supported: true` in their `paper-plugin.yml`
/// (read first) or `plugin.yml`. `Ok(())`, or why not.
pub fn folia_supported(path: &std::path::Path) -> Result<(), String> {
    let mut jar = open(path)?;
    for name in ["paper-plugin.yml", "plugin.yml"] {
        if let Some(b) = jar.read(name, MAX_TEXT)? {
            return match yaml_top_level(&String::from_utf8_lossy(&b), "folia-supported") {
                Some(v) if yaml_true(&v) => Ok(()),
                Some(v) => Err(format!("its {name} says folia-supported: {v}")),
                None => Err(format!("its {name} does not declare folia-supported: true")),
            };
        }
    }
    Err("it has no plugin.yml or paper-plugin.yml".into())
}

/// The scalar of top-level key `key` (plain or quoted) in a YAML document, comments stripped
/// (enough for the one flat key read here; a nested key is not top-level). A repeated key is
/// its last value, as SnakeYAML reads it.
fn yaml_top_level(doc: &str, key: &str) -> Option<String> {
    let keys = [key.to_owned(), format!("\"{key}\""), format!("'{key}'")];
    doc.lines()
        .rev()
        .find_map(|l| {
            let rest = keys.iter().find_map(|k| l.strip_prefix(k.as_str()))?;
            let v = rest.trim_start().strip_prefix(':')?;
            if !v.is_empty() && !v.starts_with([' ', '\t']) {
                return None;
            }
            let v = match v.find(" #") {
                Some(i) => &v[..i],
                None => v,
            };
            let v = v.trim();
            Some((!v.is_empty() && !v.starts_with('#')).then(|| v.to_owned()))
        })
        .flatten()
}

/// Whether Folia reads the value as true. Bukkit's `plugin.yml` loader takes
/// `String.valueOf(value).equalsIgnoreCase("true")` over SnakeYAML's YAML 1.1 types, so a plain
/// `yes`/`on` (a boolean `true` there), and any plain or quoted `true` whatever its case, count;
/// `paper-plugin.yml`'s boolean is read alike.
fn yaml_true(v: &str) -> bool {
    let unquoted = ['"', '\'']
        .iter()
        .find_map(|q| v.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)));
    match unquoted {
        Some(s) => s.eq_ignore_ascii_case("true"),
        None => v.eq_ignore_ascii_case("true") || matches!(v, "yes" | "Yes" | "YES" | "on" | "On" | "ON"),
    }
}

#[cfg(test)]
pub(crate) mod tests;
