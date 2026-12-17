//! `cargo xtask coverage-gate --lcov FILE --base REF [--min PCT] [--summary FILE]`: AGENTS.md's
//! "100% coverage on every new module" as a pull-request gate (ci.yml's `test` job, over its
//! `cargo llvm-cov` report). Every module the PR adds ([`gated`]) must have at least `--min`
//! percent of its lines covered ([`DEFAULT_MIN`]), or be listed in [`EXEMPT_FILE`] with the reason
//! it can't be: a module only the KVM integration run or a root test exercises, or one compiled
//! out of the Linux report (Windows-only).
//!
//! A module's lines are its own: the report instruments `#[cfg(test)]` code too (an inline
//! `mod tests`, test helpers), which runs almost entirely and would lift the figure, so those
//! items' lines are left out ([`test_lines`]). A module with nothing to instrument has no record
//! and passes.
//!
//! The bar is below 100% because a line-level report counts what no unit test can reach in
//! context (an fsync error, a poisoned lock); the module's own audit is still the standard.

use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

/// The least line coverage of a new module, in percent.
pub const DEFAULT_MIN: f64 = 90.0;
/// The modules the gate leaves alone, each with its reason (repo-relative).
pub const EXEMPT_FILE: &str = "xtask/coverage-exempt.txt";

/// Execution counts by line number, per file.
pub type Report = BTreeMap<String, BTreeMap<u32, u64>>;

/// A module's instrumented lines, and how many of them ran.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Lines {
    pub found: u64,
    pub hit: u64,
}

impl Lines {
    /// Covered lines in percent; nothing instrumented is fully covered.
    pub fn percent(self) -> f64 {
        if self.found == 0 {
            100.0
        } else {
            100.0 * self.hit as f64 / self.found as f64
        }
    }
}

/// Whether the gate judges `rel`: a source ([`crate::policy::is_source`]) but not a build script,
/// which `cargo llvm-cov` doesn't instrument.
pub fn gated(rel: &str) -> bool {
    crate::policy::is_source(rel) && !rel.ends_with("/build.rs")
}

/// The `DA:` (line, count) records of an lcov report, keyed by path relative to `root` with `/`;
/// files outside `root` (dependencies) are left out, and a file's records are summed.
pub fn parse_lcov(text: &str, root: &str) -> Result<Report> {
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/');
    let mut out = Report::new();
    let mut current: Option<String> = None;
    for (i, line) in text.lines().enumerate() {
        if let Some(path) = line.strip_prefix("SF:") {
            let path = path.replace('\\', "/");
            current = path
                .strip_prefix(root)
                .and_then(|r| r.strip_prefix('/'))
                .map(str::to_owned);
        } else if line == "end_of_record" {
            current = None;
        } else if let (Some(rel), Some(da)) = (&current, line.strip_prefix("DA:")) {
            let mut fields = da.split(',');
            let (Some(Ok(n)), Some(Ok(count))) = (
                fields.next().map(str::parse::<u32>),
                fields.next().map(str::parse::<u64>),
            ) else {
                bail!("lcov line {}: malformed `{line}`", i + 1);
            };
            *out.entry(rel.clone()).or_default().entry(n).or_default() += count;
        }
    }
    Ok(out)
}

/// `src` line by line with comments, string and char literals blanked, so the braces and `;`
/// left are code's.
fn code_only(src: &str) -> Vec<String> {
    #[derive(Clone, Copy, PartialEq)]
    enum In {
        Code,
        LineComment,
        BlockComment(u32),
        Str,
        RawStr(usize),
        Char,
    }
    let chars: Vec<char> = src.chars().collect();
    let mut state = In::Code;
    let (mut out, mut line) = (Vec::new(), String::new());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            out.push(std::mem::take(&mut line));
            if state == In::LineComment {
                state = In::Code;
            }
            i += 1;
            continue;
        }
        let mut keep = false;
        match state {
            In::Code => match c {
                '/' if next == Some('/') => state = In::LineComment,
                '/' if next == Some('*') => {
                    state = In::BlockComment(1);
                    i += 1;
                }
                '"' => state = In::Str,
                'r' if !chars[..i]
                    .last()
                    .is_some_and(|p| p.is_alphanumeric() || *p == '_') =>
                {
                    let hashes = chars[i + 1..].iter().take_while(|&&h| h == '#').count();
                    if chars.get(i + 1 + hashes) == Some(&'"') {
                        state = In::RawStr(hashes);
                        i += hashes + 1;
                    } else {
                        keep = true;
                    }
                }
                // A char literal ('x', '\n', '{'), not a lifetime ('a).
                '\'' if next == Some('\\') || chars.get(i + 2) == Some(&'\'') => state = In::Char,
                _ => keep = true,
            },
            In::LineComment => {}
            In::BlockComment(depth) => {
                if c == '*' && next == Some('/') {
                    state = if depth == 1 {
                        In::Code
                    } else {
                        In::BlockComment(depth - 1)
                    };
                    i += 1;
                } else if c == '/' && next == Some('*') {
                    state = In::BlockComment(depth + 1);
                    i += 1;
                }
            }
            In::Str => match c {
                '\\' => i += 1,
                '"' => state = In::Code,
                _ => {}
            },
            In::RawStr(hashes) => {
                if c == '"' && chars[i + 1..].iter().take(hashes).filter(|&&h| h == '#').count() == hashes {
                    state = In::Code;
                    i += hashes;
                }
            }
            In::Char => match c {
                '\\' => i += 1,
                '\'' => state = In::Code,
                _ => {}
            },
        }
        line.push(if keep { c } else { ' ' });
        i += 1;
    }
    out.push(line);
    out
}

/// The lines (1-based) of `src`'s `#[cfg(test)]` items: from the attribute through the item's
/// closing brace or `;`. Everything, under an inner `#![cfg(test)]`.
pub fn test_lines(src: &str) -> BTreeSet<u32> {
    let code = code_only(src);
    let all = || (1..=code.len() as u32).collect();
    if code.iter().any(|l| l.trim_start().starts_with("#![cfg(test)]")) {
        return all();
    }
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i < code.len() {
        if !code[i].trim_start().starts_with("#[cfg(test)]") {
            i += 1;
            continue;
        }
        let (mut depth, mut opened, mut end) = (0i64, false, i);
        for (j, l) in code.iter().enumerate().skip(i) {
            end = j;
            for c in l.chars() {
                match c {
                    '{' => (depth, opened) = (depth + 1, true),
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            let item_ends = if opened {
                depth <= 0
            } else {
                j > i && l.trim_end().ends_with(';')
            };
            if item_ends {
                break;
            }
        }
        out.extend(i as u32 + 1..=end as u32 + 1);
        i = end + 1;
    }
    out
}

/// Whether `src` has code a report would instrument outside its tests: a function.
fn has_code(src: &str, tests: &BTreeSet<u32>) -> bool {
    code_only(src)
        .iter()
        .enumerate()
        .any(|(i, l)| !tests.contains(&(i as u32 + 1)) && l.split_whitespace().any(|w| w == "fn"))
}

/// A module's own lines in `counts`: those outside `tests`.
pub fn module_lines(counts: &BTreeMap<u32, u64>, tests: &BTreeSet<u32>) -> Lines {
    let mut l = Lines::default();
    for (n, hits) in counts {
        if !tests.contains(n) {
            l.found += 1;
            l.hit += u64::from(*hits > 0);
        }
    }
    l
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
    /// Covered enough.
    Pass(Lines),
    /// Nothing to instrument: no record, and no function outside its tests.
    NoCode,
    /// Listed in [`EXEMPT_FILE`], with this reason.
    Exempt(String),
    /// Under the bar.
    Short(Lines),
    /// Has functions but no record in the report: compiled out of it.
    Missing,
}

impl Verdict {
    fn failed(&self) -> bool {
        matches!(self, Verdict::Short(_) | Verdict::Missing)
    }
}

/// The verdict on one new module, its source `src`, against the report.
pub fn judge(rel: &str, src: &str, report: &Report, exempt: &BTreeMap<String, String>, min: f64) -> Verdict {
    let tests = test_lines(src);
    match (exempt.get(rel), report.get(rel)) {
        (Some(reason), _) => Verdict::Exempt(reason.clone()),
        (None, Some(counts)) => match module_lines(counts, &tests) {
            l if l.percent() >= min => Verdict::Pass(l),
            l => Verdict::Short(l),
        },
        (None, None) if has_code(src, &tests) => Verdict::Missing,
        (None, None) => Verdict::NoCode,
    }
}

/// The verdicts as a Markdown table, for the log and the job summary.
pub fn report(verdicts: &[(String, Verdict)], min: f64) -> String {
    let mut s = format!("### Coverage of new modules (at least {min}% of their lines)\n\n");
    if verdicts.is_empty() {
        s.push_str("No new modules.\n");
        return s;
    }
    s.push_str("| Module | Lines covered | |\n|---|---|---|\n");
    for (rel, v) in verdicts {
        let lines = |l: &Lines| format!("{:.1}% of {}", l.percent(), l.found);
        let (cov, note) = match v {
            Verdict::Pass(l) => (lines(l), "ok".to_owned()),
            Verdict::NoCode => ("—".to_owned(), "ok: nothing to instrument".to_owned()),
            Verdict::Exempt(r) => ("—".to_owned(), format!("exempt: {r}")),
            Verdict::Short(l) => (
                lines(l),
                format!("**FAIL**: under {min}%: test it, or list it in {EXEMPT_FILE} with the reason"),
            ),
            Verdict::Missing => (
                "—".to_owned(),
                format!(
                    "**FAIL**: not in the report (compiled out on Linux?): list it in {EXEMPT_FILE} \
                     with where it is tested"
                ),
            ),
        };
        let _ = writeln!(s, "| `{rel}` | {cov} | {note} |");
    }
    s
}

/// The [`gated`] modules `HEAD` adds over the merge base with `base`. A moved module is a rename,
/// not an addition.
pub fn added_sources(root: &Path, base: &str) -> Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "--name-only", "--diff-filter=A"])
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
        .filter(|rel| gated(rel))
        .map(str::to_owned)
        .collect())
}

/// The gate: judges the modules added since `base` against the report at `lcov`, prints the table
/// (and appends it to `summary`, the job summary in CI), and fails on any shortfall.
pub fn run(root: &Path, lcov: &Path, base: &str, min: f64, summary: Option<&Path>) -> Result<()> {
    let text = std::fs::read_to_string(lcov).with_context(|| format!("read {}", lcov.display()))?;
    let report_ = parse_lcov(&text, &root.to_string_lossy())?;
    let exempt = parse_exemptions(&std::fs::read_to_string(root.join(EXEMPT_FILE)).unwrap_or_default())?;
    let mut verdicts = Vec::new();
    for rel in added_sources(root, base)? {
        let src = std::fs::read_to_string(root.join(&rel)).with_context(|| format!("read {rel}"))?;
        verdicts.push((rel.clone(), judge(&rel, &src, &report_, &exempt, min)));
    }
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
    let failed = verdicts.iter().filter(|(_, v)| v.failed()).count();
    if failed > 0 {
        bail!("{failed} new module(s) under {min}% line coverage");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `cargo llvm-cov --lcov` writes (trimmed from a CI report): absolute paths, one
    /// record per file; `FN`/`LF`/`LH` lines are not what the gate counts.
    const LCOV: &str = "\
SF:/home/runner/work/propel/propel/crates/propel-core/src/new.rs
FN:3,_RNvCs_new
FNDA:1,_RNvCs_new
DA:3,1
DA:4,0
DA:5,7,a1b2c3
LF:3
LH:2
end_of_record
SF:/home/runner/.cargo/registry/src/serde-1.0/src/lib.rs
DA:1,0
end_of_record
";

    fn counts(pairs: &[(u32, u64)]) -> BTreeMap<u32, u64> {
        pairs.iter().copied().collect()
    }

    #[test]
    fn lcov_line_records_are_keyed_by_repo_path_and_dependencies_dropped() {
        let r = parse_lcov(LCOV, "/home/runner/work/propel/propel/").unwrap();
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(
            r["crates/propel-core/src/new.rs"],
            counts(&[(3, 1), (4, 0), (5, 7)])
        );
        // Windows separators and a record split in two both land on one key, counts summed.
        let win = "SF:C:\\w\\p\\crates\\a\\src\\x.rs\nDA:1,0\nend_of_record\n\
                   SF:C:/w/p/crates/a/src/x.rs\nDA:1,2\nDA:2,0\nend_of_record\nDA:9,9\n";
        assert_eq!(
            parse_lcov(win, "C:\\w\\p").unwrap()["crates/a/src/x.rs"],
            counts(&[(1, 2), (2, 0)])
        );
    }

    #[test]
    fn a_malformed_line_record_is_an_error_not_a_pass() {
        let bad = "SF:/r/crates/a/src/x.rs\nDA:1\nend_of_record\n";
        let e = parse_lcov(bad, "/r").unwrap_err().to_string();
        assert!(e.contains("lcov line 2") && e.contains("DA:1"), "{e}");
        assert!(parse_lcov("SF:/r/crates/a/src/x.rs\nDA:x,1\n", "/r").is_err());
        // Outside the root, a record isn't read at all.
        assert!(
            parse_lcov("SF:/elsewhere/x.rs\nDA:x,1\n", "/r")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_items_are_found_through_strings_comments_and_chars_with_braces() {
        let src = r##"//! doc {
pub fn real() -> &'static str {
    let s = "}"; // a brace in a string }
    let r = r#"{"#;
    let c = '{';
    /* { nested /* } */ { */
    s
}

#[cfg(test)]
fn helper<'a>(x: &'a str) -> &'a str {
    if x == "}" { "{" } else { x }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[derive(Debug)]
const LIST: [u8; 2] = [
    1,
    2,
];

pub fn after() {}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        assert_eq!(super::real(), "}");
    }
}
"##;
        let t = test_lines(src);
        let want: BTreeSet<u32> = (10..=13).chain(15..=16).chain(18..=23).chain(27..=33).collect();
        assert_eq!(t, want);
        assert!(!t.contains(&2) && !t.contains(&25), "real code stays");
        // An inner #![cfg(test)] makes the whole file test code.
        assert_eq!(test_lines("#![cfg(test)]\nfn a() {}\n").len(), 3);
        // An unclosed item runs to the end of the file.
        assert_eq!(
            test_lines("fn a() {}\n#[cfg(test)]\nmod t {\n"),
            (2..=4).collect()
        );
    }

    #[test]
    fn only_a_modules_own_lines_count() {
        // The reviewer's case: 10 lines of its own at 80%, and an inline test module that ran.
        let mut src = String::new();
        for i in 0..10 {
            src.push_str(&format!("fn f{i}() {{}}\n"));
        }
        src.push_str("#[cfg(test)]\nmod tests {\n");
        for _ in 0..10 {
            src.push_str("    fn t() {}\n");
        }
        src.push_str("}\n");
        let mut c: BTreeMap<u32, u64> = (1..=8).map(|n| (n, 1)).collect();
        c.extend([(9, 0), (10, 0)]);
        c.extend((13..=22).map(|n| (n, 3)));
        let mut report_ = Report::new();
        report_.insert("crates/a/src/m.rs".into(), c);
        let v = judge("crates/a/src/m.rs", &src, &report_, &BTreeMap::new(), 90.0);
        assert_eq!(v, Verdict::Short(Lines { found: 10, hit: 8 }));
        assert_eq!(
            module_lines(&counts(&[(1, 0), (2, 5)]), &BTreeSet::from([1])),
            Lines { found: 1, hit: 1 }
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
    fn every_verdict_and_its_row() {
        let r = parse_lcov(LCOV, "/home/runner/work/propel/propel").unwrap();
        let exempt = parse_exemptions("crates/a/src/kvm.rs root and KVM only\n").unwrap();
        let code = "pub fn x() {}\n";
        let new = "crates/propel-core/src/new.rs";
        assert_eq!(
            judge(new, code, &r, &exempt, 60.0),
            Verdict::Pass(Lines { found: 3, hit: 2 })
        );
        assert_eq!(
            judge(new, code, &r, &exempt, 90.0),
            Verdict::Short(Lines { found: 3, hit: 2 })
        );
        assert_eq!(
            judge("crates/a/src/kvm.rs", code, &r, &exempt, 90.0),
            Verdict::Exempt("root and KVM only".into())
        );
        assert_eq!(
            judge("crates/a/src/win.rs", code, &r, &exempt, 90.0),
            Verdict::Missing
        );
        let decls =
            "//! Re-exports.\npub use x::Y;\npub const N: u8 = 1;\n#[cfg(test)]\nmod tests { fn t() {} }\n";
        assert_eq!(
            judge("crates/a/src/decl.rs", decls, &r, &exempt, 90.0),
            Verdict::NoCode
        );
        let v: Vec<(String, Verdict)> = [
            Verdict::Pass(Lines { found: 3, hit: 3 }),
            Verdict::NoCode,
            Verdict::Exempt("root".into()),
            Verdict::Short(Lines { found: 10, hit: 5 }),
            Verdict::Missing,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, v)| (format!("m{i}.rs"), v))
        .collect();
        let table = report(&v, 90.0);
        assert!(table.contains("| `m0.rs` | 100.0% of 3 | ok |"), "{table}");
        assert!(table.contains("nothing to instrument") && table.contains("exempt: root"));
        assert!(
            table.contains("| `m3.rs` | 50.0% of 10 | **FAIL**: under 90%"),
            "{table}"
        );
        assert!(table.contains("not in the report"));
        assert_eq!(v.iter().filter(|(_, v)| v.failed()).count(), 2);
        assert!(report(&[], 90.0).contains("No new modules."));
        assert!(
            gated("crates/a/src/x.rs") && !gated("crates/a/build.rs") && !gated("crates/a/src/x/tests.rs")
        );
    }

    /// A scratch repository: `main` with two modules, then a branch adding a module, a test
    /// module, a build script and a doc, moving one module and modifying the other.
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
        write("crates/a/src/lib.rs", "//! a\npub fn a() {}\n");
        write(
            "crates/a/src/old.rs",
            "//! moved later\npub fn long_standing_module() -> u32 { 1 }\n",
        );
        git(&["add", "."]);
        git(&["commit", "-qm", "chore: start"]);
        git(&["checkout", "-qb", "pr"]);
        git(&["mv", "crates/a/src/old.rs", "crates/a/src/moved.rs"]);
        write("crates/a/src/lib.rs", "//! a, changed\npub fn a() {}\n");
        write("crates/a/src/new.rs", "//! new\npub fn n() {}\n");
        write("crates/a/src/new/tests.rs", "");
        write("crates/a/build.rs", "fn main() {}\n");
        write("docs/x.md", "");
        git(&["add", "."]);
        git(&["commit", "-qm", "feat: new"]);
        d
    }

    #[test]
    fn only_the_modules_a_branch_adds_are_judged_not_moved_ones() {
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
            format!("SF:{root}/crates/a/src/new.rs\nDA:2,0\nend_of_record\n"),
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
        assert!(run(d.path(), &lcov, "main", 0.0, None).is_ok());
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
        std::fs::write(&lcov, "SF:x\nDA:oops\n").unwrap();
        std::fs::write(&lcov, format!("SF:{root}/crates/a/src/new.rs\nDA:oops\n")).unwrap();
        assert!(
            run(d.path(), &lcov, "main", 90.0, None)
                .unwrap_err()
                .to_string()
                .contains("malformed")
        );
    }

    #[test]
    fn every_exemption_names_a_gated_module_that_exists() {
        let root = crate::root();
        let text = std::fs::read_to_string(root.join(EXEMPT_FILE)).unwrap();
        for (rel, _) in parse_exemptions(&text).unwrap() {
            assert!(gated(&rel), "{rel} is not a module the gate judges");
            assert!(
                root.join(&rel).is_file(),
                "{rel} no longer exists: drop its exemption"
            );
        }
    }
}
