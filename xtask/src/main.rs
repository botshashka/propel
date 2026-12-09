//! `cargo xtask` — build orchestration that doesn't belong in `build.rs`.
//!
//! - `cargo xtask agent [--check] [--jdk JAVA_HOME]`: reproducibly builds
//!   `guest/propel-guard-agent.jar` from the verbatim Gate B sources with the pinned JDK
//!   (`guest/agent/jdk.toml`, downloaded and sha256-verified into `.xtask/`), and writes
//!   `guest/agent/SHA256`. `--check` rebuilds into scratch space and fails unless the result is
//!   byte-identical to the committed jar (the CI `agent-repro` job).
//! - `cargo xtask dist [--target TRIPLE]`: builds the same-arch static-musl guest init, then
//!   `propel` with it embedded (`PROPEL_GUEST_INIT`), into `<target-dir>/dist/<triple>/`.

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Normalised timestamp for every jar entry (JDK `jar --date`).
const JAR_DATE: &str = "2026-01-01T00:00:00Z";
const JAR_PATH: &str = "guest/propel-guard-agent.jar";
const AGENT_DIR: &str = "guest/agent";

#[derive(Parser)]
#[command(name = "cargo xtask")]
enum Xtask {
    /// Reproducibly build the guard agent jar with the pinned JDK.
    Agent {
        /// Rebuild into scratch space and fail unless it is byte-identical to the committed jar.
        #[arg(long)]
        check: bool,
        /// Build with this JAVA_HOME instead of downloading the pinned JDK.
        #[arg(long, value_name = "JAVA_HOME")]
        jdk: Option<PathBuf>,
    },
    /// Build the static guest init and `propel` with it embedded.
    Dist {
        /// Target triple (default: the host's).
        #[arg(long, value_name = "TRIPLE")]
        target: Option<String>,
    },
}

fn main() -> Result<()> {
    match Xtask::parse() {
        Xtask::Agent { check, jdk } => agent(check, jdk),
        Xtask::Dist { target } => dist(target),
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn run(cmd: &mut Command) -> Result<()> {
    eprintln!("+ {cmd:?}");
    let st = cmd.status().with_context(|| format!("spawn {cmd:?}"))?;
    ensure!(st.success(), "{cmd:?} failed: {st}");
    Ok(())
}

/// One `SHA256SUMS`-style line: `<hex>  <name>`.
fn sums_line(sha: &str, name: &str) -> String {
    format!("{sha}  {name}\n")
}

/// Parses `SHA256SUMS`-style text into `(hex, name)` pairs, skipping blank lines.
fn parse_sums(text: &str) -> Result<Vec<(String, String)>> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (sha, name) = l
                .split_once("  ")
                .with_context(|| format!("bad checksum line {l:?}"))?;
            ensure!(
                sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "bad sha256 in {l:?}"
            );
            Ok((sha.to_owned(), name.to_owned()))
        })
        .collect()
}

// ---- agent -----------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JdkPin {
    version: String,
    runtime_version: String,
    implementor: String,
    platform: BTreeMap<String, JdkAsset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JdkAsset {
    url: String,
    sha256: String,
}

fn agent(check: bool, jdk: Option<PathBuf>) -> Result<()> {
    let root = root();
    let agent_dir = root.join(AGENT_DIR);
    let sources = verify_gate_b_sources(&agent_dir)?;

    let pin: JdkPin =
        toml::from_str(&fs::read_to_string(agent_dir.join("jdk.toml"))?).context("guest/agent/jdk.toml")?;
    let java_home = match jdk {
        Some(h) => h,
        None => ensure_jdk(&root, &pin)?,
    };
    verify_jdk(&java_home, &pin)?;

    let scratch = root.join(".xtask/agent-build");
    if scratch.exists() {
        fs::remove_dir_all(&scratch)?;
    }
    let classes = scratch.join("classes");
    fs::create_dir_all(&classes)?;

    let release = pin
        .version
        .split(['.', '+'])
        .next()
        .filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_digit()))
        .with_context(|| format!("jdk.toml version {:?} has no major version", pin.version))?;
    let mut javac = Command::new(java_home.join("bin/javac"));
    javac
        .current_dir(agent_dir.join("src"))
        .args(["--release", release, "-Xlint:all", "-d"])
        .arg(&classes)
        .args(&sources);
    run(&mut javac)?;

    // Entries are listed explicitly in sorted order (directory traversal order differs between
    // filesystems), stored uncompressed (deflate output depends on the zlib the JDK links), and
    // stamped with a fixed date.
    let class_files = sorted_files(&classes, Some("class"))?;
    let jar_out = scratch.join("propel-guard-agent.jar");
    let mut jar = Command::new(java_home.join("bin/jar"));
    jar.arg("--create")
        .arg(format!("--file={}", jar_out.display()))
        .arg(format!("--manifest={}", agent_dir.join("MANIFEST.MF").display()))
        .arg(format!("--date={JAR_DATE}"))
        .arg("--no-compress");
    for c in &class_files {
        jar.arg("-C").arg(&classes).arg(c);
    }
    run(&mut jar)?;

    let built = sha256_file(&jar_out)?;
    let committed_jar = root.join(JAR_PATH);
    let sha_file = agent_dir.join("SHA256");
    if check {
        let committed = sha256_file(&committed_jar).context("committed jar")?;
        let pinned = match parse_sums(&fs::read_to_string(&sha_file)?)?.as_slice() {
            [(sha, _)] => sha.clone(),
            other => anyhow::bail!(
                "guest/agent/SHA256 must hold exactly one line, not {}",
                other.len()
            ),
        };
        ensure!(
            pinned == committed,
            "guest/agent/SHA256 ({pinned}) does not match {JAR_PATH} ({committed})"
        );
        ensure!(
            built == committed,
            "agent rebuild is NOT byte-identical: rebuilt {built}, committed {committed} (JDK {})",
            pin.runtime_version
        );
        println!("agent-repro OK: {built} (JDK {})", pin.runtime_version);
    } else {
        let before = sha256_file(&committed_jar).ok();
        fs::copy(&jar_out, &committed_jar)?;
        fs::write(&sha_file, sums_line(&built, "propel-guard-agent.jar"))?;
        let note = if before.as_deref() == Some(built.as_str()) {
            "unchanged"
        } else {
            "UPDATED"
        };
        println!("{JAR_PATH}: {built} ({note}; JDK {})", pin.runtime_version);
    }
    Ok(())
}

/// T8: the agent ships byte-identical to Gate B's sources; any rewrite reopens Gate B. The pin
/// file must list `MANIFEST.MF` and exactly the files under `src/`, so an added source can't be
/// compiled in unpinned. Returns the pinned sources, relative to `src/`, in pin order.
fn verify_gate_b_sources(agent_dir: &Path) -> Result<Vec<String>> {
    let pins = parse_sums(&fs::read_to_string(agent_dir.join("GATE-B.sha256"))?)?;
    ensure!(!pins.is_empty(), "{AGENT_DIR}/GATE-B.sha256 pins nothing");
    for (sha, rel) in &pins {
        let actual = sha256_file(&agent_dir.join(rel))?;
        ensure!(
            actual == *sha,
            "{AGENT_DIR}/{rel} differs from Gate B ({actual} != {sha}); T8 requires verbatim sources"
        );
    }
    ensure!(
        pins.iter().any(|(_, rel)| rel == "MANIFEST.MF"),
        "{AGENT_DIR}/GATE-B.sha256 must pin MANIFEST.MF"
    );
    let mut pinned: Vec<String> = pins
        .iter()
        .filter_map(|(_, rel)| rel.strip_prefix("src/").map(str::to_owned))
        .collect();
    pinned.sort();
    let present = sorted_files(&agent_dir.join("src"), None)?;
    ensure!(
        present == pinned,
        "{AGENT_DIR}/src holds {present:?} but GATE-B.sha256 pins {pinned:?}; T8 requires exactly the Gate B sources"
    );
    let sources: Vec<String> = pinned.into_iter().filter(|r| r.ends_with(".java")).collect();
    ensure!(!sources.is_empty(), "no agent sources under {AGENT_DIR}/src");
    Ok(sources)
}

/// Relative paths (with `/`) of every file under `dir` (only `*.ext` ones if given), sorted.
fn sorted_files(dir: &Path, ext: Option<&str>) -> Result<Vec<String>> {
    fn walk(base: &Path, dir: &Path, ext: Option<&str>, out: &mut Vec<String>) -> Result<()> {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            if p.is_dir() {
                walk(base, &p, ext, out)?;
            } else if ext.is_none_or(|ext| p.extension().is_some_and(|x| x == ext)) {
                let rel = p
                    .strip_prefix(base)?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>();
                out.push(rel.join("/"));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, ext, &mut out)?;
    out.sort();
    Ok(out)
}

fn platform_key() -> Result<String> {
    let os = std::env::consts::OS;
    ensure!(
        matches!(os, "linux" | "macos"),
        "cargo xtask agent supports linux and macos hosts, not {os}"
    );
    Ok(format!("{os}-{}", std::env::consts::ARCH))
}

fn ensure_jdk(root: &Path, pin: &JdkPin) -> Result<PathBuf> {
    let key = platform_key()?;
    let asset = pin
        .platform
        .get(&key)
        .with_context(|| format!("no pinned JDK for {key} in jdk.toml"))?;
    let home_dir = root.join(".xtask/jdk").join(format!("{}-{key}", pin.version));
    if let Some(home) = find_java_home(&home_dir) {
        return Ok(home);
    }
    let dl = root.join(".xtask/dl");
    fs::create_dir_all(&dl)?;
    let file = dl.join(asset.url.rsplit('/').next().unwrap_or("jdk.tar.gz"));
    if sha256_file(&file).ok().as_deref() != Some(asset.sha256.as_str()) {
        let part = file.with_extension("part");
        run(Command::new("curl")
            .args([
                "-fsSL",
                "--retry",
                "5",
                "--retry-all-errors",
                "--retry-delay",
                "2",
                "-o",
            ])
            .arg(&part)
            .arg(&asset.url))?;
        let got = sha256_file(&part)?;
        ensure!(
            got == asset.sha256,
            "JDK download sha256 {got} != pinned {}",
            asset.sha256
        );
        fs::rename(&part, &file)?;
    }
    let staging = home_dir.with_file_name(format!("{}-{key}.staging", pin.version));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    fs::create_dir_all(&staging)?;
    run(Command::new("tar").arg("-xzf").arg(&file).arg("-C").arg(&staging))?;
    if home_dir.exists() {
        fs::remove_dir_all(&home_dir)?;
    }
    fs::rename(&staging, &home_dir)?;
    find_java_home(&home_dir).with_context(|| format!("no bin/javac under {}", home_dir.display()))
}

/// The JAVA_HOME inside an extracted Temurin tarball (`jdk-…/` on Linux, `jdk-…/Contents/Home/` on macOS).
fn find_java_home(dir: &Path) -> Option<PathBuf> {
    for e in fs::read_dir(dir).ok()?.flatten() {
        for cand in [e.path(), e.path().join("Contents/Home")] {
            if cand.join("bin/javac").is_file() && cand.join("release").is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn verify_jdk(home: &Path, pin: &JdkPin) -> Result<()> {
    let release =
        fs::read_to_string(home.join("release")).with_context(|| format!("{}/release", home.display()))?;
    let field = |k: &str| {
        release.lines().find_map(|l| {
            l.strip_prefix(&format!("{k}="))
                .map(|v| v.trim_matches('"').to_owned())
        })
    };
    let rv = field("JAVA_RUNTIME_VERSION").unwrap_or_default();
    let imp = field("IMPLEMENTOR").unwrap_or_default();
    ensure!(
        rv == pin.runtime_version && imp == pin.implementor,
        "JDK at {} is {imp} {rv}; the agent must be built with {} {} (omit --jdk to download it)",
        home.display(),
        pin.implementor,
        pin.runtime_version
    );
    Ok(())
}

// ---- dist ------------------------------------------------------------------------------------

fn host_triple() -> Result<String> {
    let out = Command::new("rustc").arg("-vV").output()?;
    String::from_utf8(out.stdout)?
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
        .context("rustc -vV has no host line")
}

fn has_zigbuild() -> bool {
    Command::new("cargo")
        .args(["zigbuild", "--help"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Cargo's target directory, honouring `CARGO_TARGET_DIR` and `build.target-dir`.
fn target_dir(root: &Path) -> Result<PathBuf> {
    #[derive(Deserialize)]
    struct Metadata {
        target_directory: PathBuf,
    }
    let out = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .context("spawn cargo metadata")?;
    ensure!(out.status.success(), "cargo metadata failed: {}", out.status);
    let m: Metadata = serde_json::from_slice(&out.stdout).context("cargo metadata output")?;
    Ok(m.target_directory)
}

fn dist(target: Option<String>) -> Result<()> {
    let root = root();
    let target = match target {
        Some(t) => t,
        None => host_triple()?,
    };
    let target_dir = target_dir(&root)?;
    let arch = target.split('-').next().context("target triple")?;
    ensure!(
        matches!(arch, "x86_64" | "aarch64"),
        "propel targets x86_64 and aarch64, not {arch}"
    );
    // KVM guest arch = host arch, so the guest init is built for the target's own arch.
    let guest_target = format!("{arch}-unknown-linux-musl");
    let zig = has_zigbuild();
    let builder = |linux: bool| if linux && zig { "zigbuild" } else { "build" };

    run(Command::new("cargo").current_dir(&root).args([
        builder(true),
        "-p",
        "propel-guest-init",
        "--profile",
        "guest",
        "--target",
        &guest_target,
    ]))?;
    let init = target_dir.join(&guest_target).join("guest/propel-guest-init");
    ensure!(init.is_file(), "missing {}", init.display());

    run(Command::new("cargo")
        .current_dir(&root)
        .env("PROPEL_GUEST_INIT", &init)
        .args([
            builder(target.contains("linux")),
            "-p",
            "propel-cli",
            "--release",
            "--target",
            &target,
        ]))?;
    let bin = target_dir.join(&target).join("release/propel");

    let out = target_dir.join("dist").join(&target);
    fs::create_dir_all(&out)?;
    fs::copy(&bin, out.join("propel"))?;
    fs::copy(&init, out.join("propel-guest-init"))?;
    let sums = sums_line(&sha256_file(&out.join("propel"))?, "propel")
        + &sums_line(&sha256_file(&out.join("propel-guest-init"))?, "propel-guest-init");
    fs::write(out.join("SHA256SUMS"), &sums)?;
    print!("{}:\n{sums}", out.display());
    if target.contains("apple-darwin") {
        println!(
            "note: this darwin build does not embed the linux-aarch64 propel the Lima bridge runs (spec §5.5)"
        );
    }
    Ok(())
}

// The subcommands themselves are exercised end-to-end by CI (`agent-repro` runs `agent --check`,
// `musl` runs `dist` for both arches). These tests pin the pure helpers they rely on.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_and_rejects_typos() {
        use clap::CommandFactory;
        Xtask::command().debug_assert();
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "agent", "--check", "--jdk", "/opt/jdk"]).unwrap(),
            Xtask::Agent { check: true, jdk: Some(p) } if p == Path::new("/opt/jdk")
        ));
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "dist"]).unwrap(),
            Xtask::Dist { target: None }
        ));
        for bad in [
            &["xtask", "agent", "--chek"][..],
            &["xtask", "agent", "--jdk"],
            &["xtask", "nope"],
        ] {
            assert!(Xtask::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn checksum_lines_round_trip_and_reject_garbage() {
        let sha = "a".repeat(64);
        let text = sums_line(&sha, "x") + "\n" + &sums_line(&sha, "dir/y");
        assert_eq!(
            parse_sums(&text).unwrap(),
            [(sha.clone(), "x".to_owned()), (sha.clone(), "dir/y".to_owned())]
        );
        for bad in ["no-separator", "abc  x", &format!("{}  x", "g".repeat(64))] {
            assert!(parse_sums(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn finds_the_target_dir() {
        assert!(target_dir(&root()).unwrap().is_absolute());
    }

    #[test]
    fn sorted_files_is_stable_and_relative() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("dev/propel/guard")).unwrap();
        for f in [
            "dev/propel/guard/B.class",
            "dev/propel/guard/A$1.class",
            "dev/propel/guard/A.class",
            "x.txt",
        ] {
            fs::write(d.path().join(f), b"").unwrap();
        }
        assert_eq!(
            sorted_files(d.path(), Some("class")).unwrap(),
            [
                "dev/propel/guard/A$1.class",
                "dev/propel/guard/A.class",
                "dev/propel/guard/B.class"
            ]
        );
    }

    #[test]
    fn gate_b_sources_in_this_repo_are_verbatim() {
        let sources = verify_gate_b_sources(&root().join(AGENT_DIR)).unwrap();
        assert_eq!(
            sources,
            [
                "dev/propel/guard/GuardAgent.java",
                "dev/propel/guard/PropelClock.java"
            ]
        );
    }

    #[test]
    fn gate_b_check_rejects_changed_unpinned_and_empty_pins() {
        let pin = |d: &Path, files: &[(&str, &[u8])]| {
            let mut pins = String::new();
            for (rel, body) in files {
                let p = d.join(rel);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, body).unwrap();
                pins += &sums_line(&sha256_file(&p).unwrap(), rel);
            }
            fs::write(d.join("GATE-B.sha256"), pins).unwrap();
        };
        let err = |d: &Path| verify_gate_b_sources(d).unwrap_err().to_string();

        let d = tempfile::tempdir().unwrap();
        pin(d.path(), &[("MANIFEST.MF", b"m"), ("src/a/A.java", b"a")]);
        assert_eq!(verify_gate_b_sources(d.path()).unwrap(), ["a/A.java"]);

        fs::write(d.path().join("src/a/A.java"), b"changed").unwrap();
        assert!(err(d.path()).contains("differs from Gate B"));

        pin(d.path(), &[("MANIFEST.MF", b"m"), ("src/a/A.java", b"a")]);
        fs::write(d.path().join("src/a/Extra.java"), b"x").unwrap();
        assert!(err(d.path()).contains("exactly the Gate B sources"));

        let d = tempfile::tempdir().unwrap();
        pin(d.path(), &[("src/a/A.java", b"a")]);
        assert!(err(d.path()).contains("must pin MANIFEST.MF"));

        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("src")).unwrap();
        fs::write(d.path().join("GATE-B.sha256"), "").unwrap();
        assert!(err(d.path()).contains("pins nothing"));
        fs::write(d.path().join("GATE-B.sha256"), "no-separator\n").unwrap();
        assert!(verify_gate_b_sources(d.path()).is_err());
    }

    #[test]
    fn jdk_pin_parses_and_covers_ci_and_dev_hosts() {
        let pin: JdkPin =
            toml::from_str(&fs::read_to_string(root().join(AGENT_DIR).join("jdk.toml")).unwrap()).unwrap();
        for k in ["linux-x86_64", "linux-aarch64", "macos-aarch64", "macos-x86_64"] {
            let a = &pin.platform[k];
            assert!(
                a.url.starts_with("https://github.com/adoptium/") && a.sha256.len() == 64,
                "{k}"
            );
            assert!(
                a.url.contains(&pin.version.replace('+', "%2B")),
                "{k}: url matches the pinned version"
            );
        }
        assert!(pin.platform.contains_key(&platform_key().unwrap()));
    }

    fn fake_jdk(dir: &Path, release: &str, mac: bool) -> PathBuf {
        let home = if mac {
            dir.join("jdk-x/Contents/Home")
        } else {
            dir.join("jdk-x")
        };
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::write(home.join("bin/javac"), b"").unwrap();
        fs::write(home.join("release"), release).unwrap();
        home
    }

    #[test]
    fn finds_and_verifies_java_homes() {
        let pin = JdkPin {
            version: "25.0.5.1+2".into(),
            runtime_version: "25.0.5.1+2-LTS".into(),
            implementor: "Eclipse Adoptium".into(),
            platform: BTreeMap::new(),
        };
        let good = "IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_RUNTIME_VERSION=\"25.0.5.1+2-LTS\"\n";
        for mac in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let home = fake_jdk(d.path(), good, mac);
            assert_eq!(find_java_home(d.path()), Some(home.clone()));
            verify_jdk(&home, &pin).unwrap();
        }
        let d = tempfile::tempdir().unwrap();
        let home = fake_jdk(
            d.path(),
            "IMPLEMENTOR=\"Oracle Corporation\"\nJAVA_RUNTIME_VERSION=\"25+36\"\n",
            false,
        );
        let e = verify_jdk(&home, &pin).unwrap_err().to_string();
        assert!(
            e.contains("must be built with Eclipse Adoptium 25.0.5.1+2-LTS"),
            "{e}"
        );
        assert!(verify_jdk(d.path(), &pin).is_err(), "no release file");
        assert_eq!(find_java_home(&d.path().join("missing")), None);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(find_java_home(empty.path()), None);
    }

    #[test]
    fn hashes_files_and_reports_the_host() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, b"").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(sha256_file(&d.path().join("missing")).is_err());
        assert!(host_triple().unwrap().contains('-'));
        run(&mut Command::new("true")).unwrap();
        assert!(run(&mut Command::new("false")).is_err());
        assert!(run(&mut Command::new("/nonexistent/binary")).is_err());
    }
}
