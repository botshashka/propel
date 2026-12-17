//! `cargo xtask engine-manifest DIR --version-json FILE [--tag TAG]`: a release's `engine.json`
//! and `SHA256SUMS` (release.yml's `draft` job, before it signs both with minisign).
//!
//! DIR holds the four release binaries, [`TARGETS`]' files and no other `propel-engine-*`;
//! `--version-json` is the output of `propel-engine version --json` from one of them (the build
//! every binary of a release shares), which gives the manifest its `version`, `build_id` and `api`.
//! With `--tag`, the version must be the tag's (`v0.2.0` → `0.2.0`).
//!
//! `engine.json` (schema version [`SCHEMA_VERSION`]) is what the front door `propel` installs the
//! engine from: per target, the asset's file name and sha256, its targets in [`TARGETS`]' order.
//! `SHA256SUMS` has a `sha256sum` line for each binary (what the setup-engine action and the
//! install scripts check). Both are written, then read back and checked against the binaries
//! ([`verify`]) before the command succeeds.

use anyhow::{Context, Result, bail, ensure};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use std::fs;
use std::path::Path;

/// `engine.json`'s own version: a field that changes meaning gets a new one.
pub const SCHEMA_VERSION: u32 = 1;
/// The manifest's file name in a release.
pub const MANIFEST: &str = "engine.json";
/// The checksums' file name in a release.
pub const SUMS: &str = "SHA256SUMS";
/// The release binaries' common prefix.
const PREFIX: &str = "propel-engine-";

/// Every release target and its asset's file name.
pub const TARGETS: [(&str, &str); 4] = [
    (
        "x86_64-unknown-linux-musl",
        "propel-engine-x86_64-unknown-linux-musl",
    ),
    (
        "aarch64-unknown-linux-musl",
        "propel-engine-aarch64-unknown-linux-musl",
    ),
    ("aarch64-apple-darwin", "propel-engine-aarch64-apple-darwin"),
    (
        "x86_64-pc-windows-msvc",
        "propel-engine-x86_64-pc-windows-msvc.exe",
    ),
];

/// What `propel-engine version --json` says that the manifest needs (it says more).
#[derive(Debug, Deserialize)]
pub struct Version {
    pub version: String,
    pub build_id: String,
    pub api: u32,
}

/// One target's asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asset {
    pub file: String,
    pub sha256: String,
}

/// The targets, in [`TARGETS`]' order (a JSON object, written in that order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Targets(pub Vec<(String, Asset)>);

impl Serialize for Targets {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.0.len()))?;
        for (target, asset) in &self.0 {
            m.serialize_entry(target, asset)?;
        }
        m.end()
    }
}

impl<'de> Deserialize<'de> for Targets {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let m = std::collections::BTreeMap::<String, Asset>::deserialize(d)?;
        Ok(Targets(m.into_iter().collect()))
    }
}

/// `engine.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub version: String,
    pub build_id: String,
    pub api: u32,
    pub targets: Targets,
}

/// Reads `--version-json`, checked: a non-empty version (the tag's, with `tag`), build id and
/// an API version of at least 1.
pub fn read_version(path: &Path, tag: Option<&str>) -> Result<Version> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let v: Version = serde_json::from_str(&text)
        .with_context(|| format!("{}: not `propel-engine version --json`", path.display()))?;
    ensure!(
        is_version(&v.version),
        "{}: version {:?} is not MAJOR.MINOR.PATCH[-PRE]",
        path.display(),
        v.version
    );
    ensure!(
        !v.build_id.is_empty() && v.build_id.bytes().all(|b| b.is_ascii_alphanumeric()),
        "{}: build id {:?} is not alphanumeric",
        path.display(),
        v.build_id
    );
    ensure!(v.api >= 1, "{}: api {} is not a version", path.display(), v.api);
    if let Some(tag) = tag {
        ensure!(
            tag.strip_prefix('v') == Some(v.version.as_str()),
            "the binaries are version {}, the tag is {tag}",
            v.version
        );
    }
    Ok(v)
}

/// `MAJOR.MINOR.PATCH`, optionally with `-PRE` or `+BUILD` (letters, digits, `.`, `-`, `+`).
fn is_version(s: &str) -> bool {
    let (core, rest) = match s.find(['-', '+']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    nums.len() == 3
        && nums
            .iter()
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && rest.is_none_or(|r| {
            !r.is_empty()
                && r.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        })
}

/// The manifest for the binaries in `dir`: every [`TARGETS`] file a non-empty regular file, and
/// no other `propel-engine-*` beside them (an asset the manifest wouldn't name).
pub fn manifest(dir: &Path, v: &Version) -> Result<Manifest> {
    let mut stray = Vec::new();
    for e in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let n = e?.file_name().to_string_lossy().into_owned();
        if n.starts_with(PREFIX) && !TARGETS.iter().any(|(_, f)| *f == n) {
            stray.push(n);
        }
    }
    stray.sort();
    ensure!(
        stray.is_empty(),
        "{}: {} named by no release target",
        dir.display(),
        stray.join(", ")
    );
    let targets = TARGETS
        .iter()
        .map(|&(target, file)| {
            let p = dir.join(file);
            let m = fs::metadata(&p).with_context(|| format!("{target}: no {}", p.display()))?;
            ensure!(m.is_file() && m.len() > 0, "{}: not a binary", p.display());
            let asset = Asset {
                file: file.to_owned(),
                sha256: crate::sha256_file(&p)?,
            };
            Ok((target.to_owned(), asset))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Manifest {
        schema_version: SCHEMA_VERSION,
        version: v.version.clone(),
        build_id: v.build_id.clone(),
        api: v.api,
        targets: Targets(targets),
    })
}

/// `SHA256SUMS` for `m`: a `sha256sum` line per binary, in [`TARGETS`]' order.
pub fn sums(m: &Manifest) -> String {
    m.targets
        .0
        .iter()
        .map(|(_, a)| crate::sums_line(&a.sha256, &a.file))
        .collect()
}

/// Reads back `dir`'s [`MANIFEST`] and [`SUMS`]: the manifest of every [`TARGETS`] entry (in
/// any order, schema [`SCHEMA_VERSION`]), each hash its binary's, and the sums naming exactly the
/// manifest's files with its hashes. Returns the manifest.
pub fn verify(dir: &Path) -> Result<Manifest> {
    let path = dir.join(MANIFEST);
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let m: Manifest = serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    ensure!(
        m.schema_version == SCHEMA_VERSION,
        "{MANIFEST}: schema_version {}, not {SCHEMA_VERSION}",
        m.schema_version
    );
    let names: Vec<(&str, &str)> = m
        .targets
        .0
        .iter()
        .map(|(t, a)| (t.as_str(), a.file.as_str()))
        .collect();
    let mut want = TARGETS.to_vec();
    want.sort();
    ensure!(names == want, "{MANIFEST}: targets {names:?}, not {want:?}");
    for (target, a) in &m.targets.0 {
        let got = crate::sha256_file(&dir.join(&a.file))?;
        ensure!(
            got == a.sha256,
            "{MANIFEST}: {target} says sha256 {}, {} is {got}",
            a.sha256,
            a.file
        );
    }
    let path = dir.join(SUMS);
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let mut listed = crate::parse_sums(&text)?;
    let mut named: Vec<(String, String)> = m
        .targets
        .0
        .iter()
        .map(|(_, a)| (a.sha256.clone(), a.file.clone()))
        .collect();
    listed.sort();
    named.sort();
    if listed != named {
        bail!("{SUMS} lists {listed:?}, {MANIFEST} names {named:?}");
    }
    Ok(m)
}

/// Writes `dir`'s [`MANIFEST`] (pretty, with a final newline) and [`SUMS`], then [`verify`]s
/// them. Returns the manifest's text.
pub fn run(dir: &Path, version_json: &Path, tag: Option<&str>) -> Result<String> {
    let v = read_version(version_json, tag)?;
    let m = manifest(dir, &v)?;
    let text = serde_json::to_string_pretty(&m)? + "\n";
    fs::write(dir.join(MANIFEST), &text)?;
    fs::write(dir.join(SUMS), sums(&m))?;
    verify(dir)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A release dir with each target's binary (`binary FILE` its content) and a version file.
    fn release(version: &str) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        for (_, f) in TARGETS {
            fs::write(d.path().join(f), format!("binary {f}")).unwrap();
        }
        let v = d.path().join("version.json");
        fs::write(
            &v,
            format!(
                r#"{{"version":"{version}","build_id":"1e7c19e00000","api":1,"agent_sha256":"x","assets_hash":"y"}}"#
            ),
        )
        .unwrap();
        (d, v)
    }

    #[test]
    fn writes_the_spec_shaped_manifest_and_sums_and_reads_them_back() {
        let (d, v) = release("0.2.0");
        let text = run(d.path(), &v, Some("v0.2.0")).unwrap();
        let sha = |f: &str| crate::sha256_file(&d.path().join(f)).unwrap();
        // §4.1's shape, key for key, the targets in its order.
        let want = format!(
            r#"{{
  "schema_version": 1,
  "version": "0.2.0",
  "build_id": "1e7c19e00000",
  "api": 1,
  "targets": {{
    "x86_64-unknown-linux-musl": {{
      "file": "propel-engine-x86_64-unknown-linux-musl",
      "sha256": "{}"
    }},
    "aarch64-unknown-linux-musl": {{
      "file": "propel-engine-aarch64-unknown-linux-musl",
      "sha256": "{}"
    }},
    "aarch64-apple-darwin": {{
      "file": "propel-engine-aarch64-apple-darwin",
      "sha256": "{}"
    }},
    "x86_64-pc-windows-msvc": {{
      "file": "propel-engine-x86_64-pc-windows-msvc.exe",
      "sha256": "{}"
    }}
  }}
}}
"#,
            sha(TARGETS[0].1),
            sha(TARGETS[1].1),
            sha(TARGETS[2].1),
            sha(TARGETS[3].1)
        );
        assert_eq!(text, want);
        assert_eq!(fs::read_to_string(d.path().join(MANIFEST)).unwrap(), want);
        let sums = fs::read_to_string(d.path().join(SUMS)).unwrap();
        assert_eq!(sums.lines().count(), 4);
        assert!(sums.starts_with(&format!(
            "{}  propel-engine-x86_64-unknown-linux-musl\n",
            sha(TARGETS[0].1)
        )));
        assert!(sums.ends_with(&format!(
            "{}  propel-engine-x86_64-pc-windows-msvc.exe\n",
            sha(TARGETS[3].1)
        )));
        let m = verify(d.path()).unwrap();
        assert_eq!((m.version.as_str(), m.api, m.targets.0.len()), ("0.2.0", 1, 4));
        // Without a tag, any well-formed version.
        run(d.path(), &v, None).unwrap();
    }

    #[test]
    fn the_version_must_be_well_formed_and_match_the_tag() {
        let (d, v) = release("0.2.0");
        let e = run(d.path(), &v, Some("v0.3.0")).unwrap_err();
        assert!(
            e.to_string()
                .contains("the binaries are version 0.2.0, the tag is v0.3.0"),
            "{e}"
        );
        assert!(read_version(&v, Some("0.2.0")).is_err(), "a tag starts with v");
        for ok in ["0.2.0", "1.10.300", "0.2.0-rc.1", "0.2.0+build.5"] {
            assert!(is_version(ok), "{ok}");
        }
        for bad in [
            "",
            "0.2",
            "0.2.0.1",
            "v0.2.0",
            "0.2.x",
            "0..2",
            "0.2.0-",
            "0.2.0-a b",
            "0.2.0-é",
        ] {
            assert!(!is_version(bad), "{bad}");
        }
        let write = |body: &str| {
            fs::write(&v, body).unwrap();
            read_version(&v, None).unwrap_err().to_string()
        };
        assert!(write(r#"{"version":"x","build_id":"a","api":1}"#).contains("is not MAJOR.MINOR.PATCH"));
        assert!(write(r#"{"version":"1.0.0","build_id":"","api":1}"#).contains("is not alphanumeric"));
        assert!(write(r#"{"version":"1.0.0","build_id":"a/b","api":1}"#).contains("is not alphanumeric"));
        assert!(write(r#"{"version":"1.0.0","build_id":"a","api":0}"#).contains("api 0 is not a version"));
        assert!(write(r#"{"version":"1.0.0"}"#).contains("not `propel-engine version --json`"));
        assert!(read_version(&d.path().join("missing.json"), None).is_err());
    }

    #[test]
    fn every_target_is_required_and_nothing_else_named_like_one() {
        let (d, v) = release("0.2.0");
        fs::remove_file(d.path().join(TARGETS[2].1)).unwrap();
        let e = run(d.path(), &v, None).unwrap_err();
        assert!(e.to_string().contains("aarch64-apple-darwin: no "), "{e}");
        fs::write(d.path().join(TARGETS[2].1), "").unwrap();
        let e = run(d.path(), &v, None).unwrap_err();
        assert!(e.to_string().contains("not a binary"), "{e}");
        fs::write(d.path().join(TARGETS[2].1), "b").unwrap();
        fs::write(d.path().join("propel-engine-riscv64gc-unknown-linux-musl"), "b").unwrap();
        fs::write(d.path().join("propel-engine-x86_64-pc-windows-msvc"), "b").unwrap();
        let e = run(d.path(), &v, None).unwrap_err();
        assert!(
            e.to_string().contains(
                "propel-engine-riscv64gc-unknown-linux-musl, propel-engine-x86_64-pc-windows-msvc named by no release target"
            ),
            "{e}"
        );
        assert!(manifest(&d.path().join("missing"), &read_version(&v, None).unwrap()).is_err());
    }

    #[test]
    fn verify_catches_a_changed_binary_manifest_or_sums() {
        let (d, v) = release("0.2.0");
        run(d.path(), &v, None).unwrap();
        let good_manifest = fs::read_to_string(d.path().join(MANIFEST)).unwrap();
        let good_sums = fs::read_to_string(d.path().join(SUMS)).unwrap();
        let reset = || {
            fs::write(d.path().join(MANIFEST), &good_manifest).unwrap();
            fs::write(d.path().join(SUMS), &good_sums).unwrap();
        };
        let err = || verify(d.path()).unwrap_err().to_string();

        // A binary replaced after the manifest was written.
        let bin = d.path().join(TARGETS[1].1);
        fs::write(&bin, "tampered").unwrap();
        assert!(
            err().contains("aarch64-unknown-linux-musl says sha256"),
            "{}",
            err()
        );
        fs::write(&bin, format!("binary {}", TARGETS[1].1)).unwrap();
        verify(d.path()).unwrap();

        // A target missing, a schema from the future, an unknown field.
        let mut m: serde_json::Value = serde_json::from_str(&good_manifest).unwrap();
        m["targets"]
            .as_object_mut()
            .unwrap()
            .remove("aarch64-apple-darwin");
        fs::write(d.path().join(MANIFEST), m.to_string()).unwrap();
        assert!(err().contains("engine.json: targets"), "{}", err());
        let mut m: serde_json::Value = serde_json::from_str(&good_manifest).unwrap();
        m["schema_version"] = 2.into();
        fs::write(d.path().join(MANIFEST), m.to_string()).unwrap();
        assert!(err().contains("schema_version 2, not 1"), "{}", err());
        let mut m: serde_json::Value = serde_json::from_str(&good_manifest).unwrap();
        m["extra"] = 1.into();
        fs::write(d.path().join(MANIFEST), m.to_string()).unwrap();
        assert!(err().contains("parse "), "{}", err());
        reset();

        // Sums that leave a binary out, or list another.
        let short: String = good_sums.lines().skip(1).map(|l| format!("{l}\n")).collect();
        fs::write(d.path().join(SUMS), short).unwrap();
        assert!(err().contains("SHA256SUMS lists"), "{}", err());
        fs::write(d.path().join(SUMS), "not a sums line\n").unwrap();
        assert!(verify(d.path()).is_err());
        fs::remove_file(d.path().join(SUMS)).unwrap();
        assert!(err().contains("read "), "{}", err());
        reset();
        fs::remove_file(d.path().join(MANIFEST)).unwrap();
        assert!(err().contains("read "), "{}", err());
    }

    /// Each asset is `propel-engine-<target>` (`.exe` on Windows): what release.yml uploads and
    /// the setup-engine action downloads.
    #[test]
    fn every_asset_is_named_after_its_target() {
        for (t, f) in TARGETS {
            let exe = if t.contains("windows") { ".exe" } else { "" };
            assert_eq!(f, format!("{PREFIX}{t}{exe}"));
        }
    }

    /// release.yml builds exactly [`TARGETS`]: the dist matrix the non-Windows ones, the windows
    /// job the Windows one, and its draft uploads every `propel-engine-*` with both manifests.
    #[test]
    fn release_yml_builds_every_target() {
        let yml = fs::read_to_string(crate::root().join(".github/workflows/release.yml")).unwrap();
        let matrix: Vec<&str> = yml
            .lines()
            .filter_map(|l| l.trim().strip_prefix("- { target: "))
            .map(|l| l.split(',').next().unwrap())
            .collect();
        let want: Vec<&str> = TARGETS
            .iter()
            .map(|(t, _)| *t)
            .filter(|t| !t.contains("windows"))
            .collect();
        assert_eq!(matrix, want, "release.yml's dist matrix");
        let (win, exe) = TARGETS[3];
        assert!(yml.contains(&format!("cargo xtask dist --target {win}")));
        assert!(yml.contains(&format!("out/{exe}")));
        assert!(yml.contains(&format!(
            "propel-engine-* {MANIFEST} {SUMS} {MANIFEST}.minisig {SUMS}.minisig"
        )));
    }
}
