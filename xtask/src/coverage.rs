//! `cargo xtask coverage-gate --lcov FILE --base REF [--min PCT]`: AGENTS.md's "100% coverage on
//! every new module" as a pull-request gate (ci.yml's `test` job, over its `cargo llvm-cov`
//! report). Every Rust source the PR adds ([`crate::policy::is_source`]: test code aside) must
//! have at least `--min` percent of its lines covered ([`DEFAULT_MIN`]), or be listed in
//! [`EXEMPT_FILE`] with the reason it can't be: a module only the KVM integration run or a root
//! test exercises, or one compiled out of the Linux report (Windows-only).
//!
//! The bar is below 100% because a line-level report counts what no unit test can reach in
//! context (an `fsync` error, a poisoned lock); the module's own audit is still the standard.
//! Every module added in the six PRs before this gate covered 94.9–100% of its lines.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

/// The least line coverage of a new module, in percent.
pub const DEFAULT_MIN: f64 = 90.0;
/// The modules the gate leaves alone, each with its reason (repo-relative).
pub const EXEMPT_FILE: &str = "xtask/coverage-exempt.txt";

/// One file's lines in the report: instrumented, and run at least once.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Lines {
    pub found: u64,
    pub hit: u64,
}

impl Lines {
    /// Covered lines in percent; a file with nothing instrumented is fully covered.
    pub fn percent(self) -> f64 {
        if self.found == 0 {
            100.0
        } else {
            100.0 * self.hit as f64 / self.found as f64
        }
    }
}

/// Per-file line totals of an lcov report, keyed by path relative to `root` with `/`; files
/// outside `root` (dependencies) are left out.
pub fn parse_lcov(text: &str, root: &str) -> BTreeMap<String, Lines> {
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/');
    let mut out: BTreeMap<String, Lines> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("SF:") {
            let path = path.replace('\\', "/");
            current = path
                .strip_prefix(root)
                .and_then(|r| r.strip_prefix('/'))
                .map(str::to_owned);
        } else if line == "end_of_record" {
            current = None;
        } else if let Some(rel) = &current {
            let e = out.entry(rel.clone()).or_default();
            if let Some(n) = line.strip_prefix("LF:") {
                e.found += n.trim().parse::<u64>().unwrap_or(0);
            } else if let Some(n) = line.strip_prefix("LH:") {
                e.hit += n.trim().parse::<u64>().unwrap_or(0);
            }
        }
    }
    out
}

/// [`EXEMPT_FILE`]'s entries: `PATH REASON…` per line, `#` comments and blank lines skipped. A
/// missing reason or a path listed twice is an error.
pub fn parse_exemptions(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (path, reason) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let reason = reason.trim();
        if reason.is_empty() {
            bail!("{EXEMPT_FILE}:{}: `{path}` needs the reason it is exempt", i + 1);
        }
        if out.insert(path.to_owned(), reason.to_owned()).is_some() {
            bail!("{EXEMPT_FILE}:{}: `{path}` is listed twice", i + 1);
        }
    }
    Ok(out)
}

/// What the gate says about one new module.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Covered enough: its percentage.
    Pass(f64),
    /// Exempt: the listed reason.
    Exempt(String),
    /// Short: why.
    Fail(String),
}

/// The verdict on each of `added` against the report `cov`.
pub fn judge(
    added: &[String],
    cov: &BTreeMap<String, Lines>,
    exempt: &BTreeMap<String, String>,
    min: f64,
) -> Vec<(String, Verdict)> {
    added
        .iter()
        .map(|rel| {
            let v = if let Some(reason) = exempt.get(rel) {
                Verdict::Exempt(reason.clone())
            } else {
                match cov.get(rel) {
                    Some(l) if l.percent() >= min => Verdict::Pass(l.percent()),
                    Some(l) => Verdict::Fail(format!(
                        "{:.1}% of {} lines covered, under {min}%: test it, or list it in \
                         {EXEMPT_FILE} with the reason",
                        l.percent(),
                        l.found
                    )),
                    None => Verdict::Fail(format!(
                        "not in the coverage report (compiled out on Linux?): list it in \
                         {EXEMPT_FILE} with where it is tested"
                    )),
                }
            };
            (rel.clone(), v)
        })
        .collect()
}

/// The verdicts as a Markdown table, for the log and the job summary.
pub fn report(verdicts: &[(String, Verdict)], min: f64) -> String {
    let mut s = format!("### Coverage of new modules (at least {min}% of lines)\n\n");
    if verdicts.is_empty() {
        s.push_str("No new modules.\n");
        return s;
    }
    s.push_str("| Module | Coverage | |\n|---|---|---|\n");
    for (rel, v) in verdicts {
        let (pct, note) = match v {
            Verdict::Pass(p) => (format!("{p:.1}%"), "ok".to_owned()),
            Verdict::Exempt(r) => ("—".to_owned(), format!("exempt: {r}")),
            Verdict::Fail(why) => ("—".to_owned(), format!("**FAIL**: {why}")),
        };
        let _ = writeln!(s, "| `{rel}` | {pct} | {note} |");
    }
    s
}

/// The sources ([`crate::policy::is_source`]) `HEAD` adds over the merge base with `base`.
pub fn added_sources(root: &Path, base: &str) -> Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "--name-only", "--diff-filter=A", "--no-renames"])
        .arg(format!("{base}...HEAD"))
        .output()
        .context("run git diff")?;
    if !out.status.success() {
        bail!(
            "git diff {base}...HEAD: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|rel| crate::policy::is_source(rel))
        .map(str::to_owned)
        .collect())
}

/// The gate: judges the sources added since `base` against the report at `lcov`, prints the
/// table (and appends it to `summary`, the job summary in CI), and fails on any shortfall.
pub fn run(root: &Path, lcov: &Path, base: &str, min: f64, summary: Option<&Path>) -> Result<()> {
    let text = std::fs::read_to_string(lcov).with_context(|| format!("read {}", lcov.display()))?;
    let cov = parse_lcov(&text, &root.to_string_lossy());
    let exempt = parse_exemptions(&std::fs::read_to_string(root.join(EXEMPT_FILE)).unwrap_or_default())?;
    let verdicts = judge(&added_sources(root, base)?, &cov, &exempt, min);
    let table = report(&verdicts, min);
    print!("{table}");
    if let Some(summary) = summary {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(summary)
            .and_then(|mut f| f.write_all(table.as_bytes()))
            .with_context(|| format!("append to {}", summary.display()))?;
    }
    let failed = verdicts
        .iter()
        .filter(|(_, v)| matches!(v, Verdict::Fail(_)))
        .count();
    if failed > 0 {
        bail!("{failed} new module(s) under {min}% line coverage");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `cargo llvm-cov --lcov` writes (trimmed from a CI report): absolute paths, one
    /// record per file, `FN`/`DA` lines the gate ignores.
    const LCOV: &str = "\
SF:/home/runner/work/propel/propel/crates/propel-core/src/new.rs
FN:3,_RNvCs_new
FNDA:1,_RNvCs_new
DA:3,1
DA:4,0
LF:10
LH:9
end_of_record
SF:/home/runner/work/propel/propel/crates/propel-core/src/low.rs
LF:10
LH:5
end_of_record
SF:/home/runner/work/propel/propel/crates/propel-core/src/empty.rs
LF:0
LH:0
end_of_record
SF:/home/runner/.cargo/registry/src/serde-1.0/src/lib.rs
LF:100
LH:1
end_of_record
";

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn lcov_records_are_keyed_by_repo_path_and_dependencies_dropped() {
        let cov = parse_lcov(LCOV, "/home/runner/work/propel/propel/");
        assert_eq!(cov.len(), 3, "{cov:?}");
        assert_eq!(cov["crates/propel-core/src/new.rs"], Lines { found: 10, hit: 9 });
        assert_eq!(cov["crates/propel-core/src/empty.rs"].percent(), 100.0);
        assert_eq!(cov["crates/propel-core/src/low.rs"].percent(), 50.0);
        // Windows separators and a record split in two both land on one key.
        let win = "SF:C:\\w\\p\\crates\\a\\src\\x.rs\nLF:2\nLH:1\nend_of_record\n\
                   SF:C:/w/p/crates/a/src/x.rs\nLF:2\nLH:2\nend_of_record\nLF:9\n";
        assert_eq!(
            parse_lcov(win, "C:\\w\\p")["crates/a/src/x.rs"],
            Lines { found: 4, hit: 3 }
        );
    }

    #[test]
    fn exemptions_need_a_reason_and_are_listed_once() {
        let ok = "# comment\n\ncrates/a/src/x.rs   KVM only: IT-14 drives it\n";
        assert_eq!(
            parse_exemptions(ok).unwrap()["crates/a/src/x.rs"],
            "KVM only: IT-14 drives it"
        );
        let e = parse_exemptions("crates/a/src/x.rs\n").unwrap_err().to_string();
        assert!(e.contains(":1:") && e.contains("reason"), "{e}");
        let e = parse_exemptions("a.rs r\na.rs r\n").unwrap_err().to_string();
        assert!(e.contains(":2:") && e.contains("twice"), "{e}");
    }

    #[test]
    fn a_new_module_passes_at_the_bar_is_exempt_with_a_reason_or_fails_with_the_fix() {
        let cov = parse_lcov(LCOV, "/home/runner/work/propel/propel");
        let exempt = parse_exemptions("crates/propel-core/src/kvm.rs root and KVM only\n").unwrap();
        let added = s(&[
            "crates/propel-core/src/new.rs",
            "crates/propel-core/src/low.rs",
            "crates/propel-core/src/kvm.rs",
            "crates/propel-core/src/windows_only.rs",
        ]);
        let v = judge(&added, &cov, &exempt, 90.0);
        assert_eq!(v[0].1, Verdict::Pass(90.0));
        assert!(matches!(&v[1].1, Verdict::Fail(w) if w.contains("50.0% of 10") && w.contains(EXEMPT_FILE)));
        assert_eq!(v[2].1, Verdict::Exempt("root and KVM only".into()));
        assert!(matches!(&v[3].1, Verdict::Fail(w) if w.contains("not in the coverage report")));
        let table = report(&v, 90.0);
        assert!(
            table.contains("| `crates/propel-core/src/new.rs` | 90.0% | ok |"),
            "{table}"
        );
        assert!(table.contains("exempt: root and KVM only") && table.matches("**FAIL**").count() == 2);
        assert!(report(&[], 90.0).contains("No new modules."));
    }

    /// A scratch repository: `main` with one file, then a branch adding a source, a test module
    /// and a doc, and modifying the first file.
    fn scratch_repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(d.path())
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                st.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&st.stderr)
            );
        };
        let write = |rel: &str, text: &str| {
            let p = d.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        git(&["init", "-q", "-b", "main"]);
        write("crates/a/src/lib.rs", "//! a\n");
        git(&["add", "."]);
        git(&["commit", "-qm", "chore: start"]);
        git(&["checkout", "-qb", "pr"]);
        write("crates/a/src/lib.rs", "//! a, changed\n");
        write("crates/a/src/new.rs", "//! new\n");
        write("crates/a/src/new/tests.rs", "");
        write("docs/x.md", "");
        git(&["add", "."]);
        git(&["commit", "-qm", "feat: new"]);
        d
    }

    #[test]
    fn only_the_sources_a_branch_adds_are_judged() {
        let d = scratch_repo();
        assert_eq!(added_sources(d.path(), "main").unwrap(), ["crates/a/src/new.rs"]);
        let e = added_sources(d.path(), "no-such-ref").unwrap_err().to_string();
        assert!(e.contains("no-such-ref"), "{e}");
    }

    #[test]
    fn the_gate_fails_on_a_short_module_and_passes_once_it_is_covered_or_exempt() {
        let d = scratch_repo();
        let lcov = d.path().join("lcov.info");
        let root = d.path().to_string_lossy().into_owned();
        std::fs::write(
            &lcov,
            format!("SF:{root}/crates/a/src/new.rs\nLF:10\nLH:5\nend_of_record\n"),
        )
        .unwrap();
        let summary = d.path().join("summary.md");
        let e = run(d.path(), &lcov, "main", 90.0, Some(&summary))
            .unwrap_err()
            .to_string();
        assert!(e.contains("1 new module(s) under 90%"), "{e}");
        let written = std::fs::read_to_string(&summary).unwrap();
        assert!(
            written.contains("`crates/a/src/new.rs`") && written.contains("**FAIL**"),
            "{written}"
        );
        assert!(run(d.path(), &lcov, "main", 50.0, None).is_ok());
        std::fs::create_dir_all(d.path().join("xtask")).unwrap();
        std::fs::write(d.path().join(EXEMPT_FILE), "crates/a/src/new.rs tested by IT-2\n").unwrap();
        assert!(run(d.path(), &lcov, "main", 90.0, None).is_ok());
        assert!(run(d.path(), &d.path().join("missing.info"), "main", 90.0, None).is_err());
        let e = run(
            d.path(),
            &lcov,
            "main",
            90.0,
            Some(&d.path().join("no/dir/summary.md")),
        );
        assert!(e.unwrap_err().to_string().contains("append to"));
    }

    #[test]
    fn every_exemption_names_a_source_that_exists() {
        let root = crate::root();
        let text = std::fs::read_to_string(root.join(EXEMPT_FILE)).unwrap();
        for (rel, _) in parse_exemptions(&text).unwrap() {
            assert!(
                crate::policy::is_source(&rel),
                "{rel} is not a source the gate judges"
            );
            assert!(
                root.join(&rel).is_file(),
                "{rel} no longer exists: drop its exemption"
            );
        }
    }
}
