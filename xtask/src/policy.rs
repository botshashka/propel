//! Repository rules checked by `cargo test` rather than left to a reviewer's memory: every CI run
//! and `scripts/pre-push.sh` run them. Each check (in `checks`) is a pure function over source
//! text, tested against good and bad samples, plus one test applying it to this repository:
//!
//! - every Rust source starts with a `//!` module doc: module docs are where a module's design
//!   lives (AGENTS.md points there instead of repeating it);
//! - `propel-proto` depends on serde, serde_json and hex only: it compiles into the static guest
//!   init and must never pull in core or anything heavy;
//! - the guest init and `propel-proto` have versions of their own: the release's would make every
//!   snapshot stale at every release;
//! - every recipe type rejects unknown keys: recipes are strict, so a typo is an error, never a
//!   silently ignored setting;
//! - `scripts/check-commit-msg.sh` accepts Conventional Commits and nothing else (the commit-msg
//!   hook and the PR-title workflow both run it).
//!
//! [`is_source`] ships: it is also the coverage gate's ([`crate::coverage`]) idea of a source.

/// Whether `rel` (repo-relative, `/`-separated) is test code: a `tests.rs` module or anything
/// under a `tests/` directory (integration tests, golden files, compile-fail cases).
fn is_test_file(rel: &str) -> bool {
    rel.ends_with("/tests.rs") || rel.split('/').any(|c| c == "tests")
}

/// Whether `rel` is a Rust source the module-doc rule covers: under a crate's `src/` or
/// `xtask/src/`, or a crate's `build.rs`, and not test code.
pub fn is_source(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let in_src = matches!(
        parts.as_slice(),
        ["crates", _, "build.rs"] | ["crates", _, "src", ..] | ["xtask", "src", ..]
    );
    in_src && rel.ends_with(".rs") && !is_test_file(rel)
}

#[cfg(test)]
mod checks {
    use super::is_source;
    use std::path::Path;

    /// propel-proto's only normal dependencies.
    pub const PROTO_DEPS: [&str; 3] = ["hex", "serde", "serde_json"];

    /// Every [`is_source`] file under `root`'s `crates/` and `xtask/`, repo-relative with `/`,
    /// sorted.
    pub fn sources(root: &Path) -> Vec<String> {
        ["crates", "xtask"]
            .iter()
            .flat_map(|d| {
                crate::sorted_files(&root.join(d), Some("rs"))
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |rel| format!("{d}/{rel}"))
            })
            .filter(|rel| is_source(rel))
            .collect()
    }

    /// Whether `src`'s first non-blank line is a `//!` inner doc comment.
    pub fn has_module_doc(src: &str) -> bool {
        src.lines()
            .find(|l| !l.trim().is_empty())
            .is_some_and(|l| l.starts_with("//!"))
    }

    /// What breaks propel-proto's dependency rule in its `Cargo.toml`: a normal dependency outside
    /// [`PROTO_DEPS`], or any build or target-specific dependency (dev-dependencies are free:
    /// they never reach the guest init).
    pub fn proto_dep_problems(manifest: &str) -> Vec<String> {
        let doc: toml::Table = match manifest.parse() {
            Ok(d) => d,
            Err(e) => return vec![format!("unparsable Cargo.toml: {e}")],
        };
        let mut out = Vec::new();
        if let Some(deps) = doc.get("dependencies").and_then(|d| d.as_table()) {
            for name in deps.keys() {
                if !PROTO_DEPS.contains(&name.as_str()) {
                    out.push(format!(
                        "dependency `{name}` (allowed: {})",
                        PROTO_DEPS.join(", ")
                    ));
                }
            }
        }
        for table in ["build-dependencies", "target"] {
            if doc.contains_key(table) {
                out.push(format!("a `[{table}]` table"));
            }
        }
        out
    }

    /// The items in `src` that derive `Deserialize` but accept unknown keys: `line: name` for each
    /// one without `deny_unknown_fields` among its attributes, unless its deserialization is
    /// another type's (`try_from` / `from`, which that type answers for).
    pub fn lenient_items(src: &str) -> Vec<String> {
        let mut out = Vec::new();
        // The outer attributes since the last item, and how deep inside a `#[…]` the scan is.
        let mut attrs = String::new();
        let mut depth = 0usize;
        for (i, line) in src.lines().enumerate() {
            let t = line.trim();
            if depth > 0 || t.starts_with("#[") {
                attrs.push_str(t);
                attrs.push(' ');
                depth = (depth + t.matches('[').count()).saturating_sub(t.matches(']').count());
                continue;
            }
            if t.is_empty() || t.starts_with("//") {
                continue; // docs and comments may sit between attributes
            }
            if let Some(name) = item_name(t)
                && attrs.contains("Deserialize")
                && !["deny_unknown_fields", "try_from", "from ="]
                    .iter()
                    .any(|k| attrs.contains(k))
            {
                out.push(format!("{}: {name}", i + 1));
            }
            attrs.clear();
        }
        out
    }

    /// The name of the struct or enum `t` declares, whatever its visibility.
    fn item_name(t: &str) -> Option<&str> {
        let t = match t.strip_prefix("pub") {
            Some(rest) if rest.starts_with('(') => rest.split_once(')')?.1.trim_start(),
            Some(rest) => rest.trim_start(),
            None => t,
        };
        let rest = t.strip_prefix("struct ").or_else(|| t.strip_prefix("enum "))?;
        rest.split(|c: char| !(c.is_alphanumeric() || c == '_')).next()
    }
}

#[cfg(test)]
mod tests {
    use super::checks::*;
    use super::*;
    use crate::root;

    #[test]
    fn every_source_starts_with_a_module_doc() {
        let all = sources(&root());
        assert!(
            all.len() > 100,
            "found only {} sources: is the walk broken?",
            all.len()
        );
        let missing: Vec<&String> = all
            .iter()
            .filter(|rel| !has_module_doc(&std::fs::read_to_string(root().join(rel)).unwrap()))
            .collect();
        assert!(
            missing.is_empty(),
            "start each with a `//!` doc saying what the module is for: {missing:?}"
        );
    }

    #[test]
    fn propel_proto_depends_on_serde_serde_json_and_hex_only() {
        let manifest = std::fs::read_to_string(root().join("crates/propel-proto/Cargo.toml")).unwrap();
        assert_eq!(proto_dep_problems(&manifest), Vec::<String>::new());
    }

    /// The guest init's bytes are part of every snapshot's identity, and a crate's version ends
    /// up in them: with the release's, every release would make every snapshot stale.
    #[test]
    fn the_guest_crates_do_not_take_the_release_version() {
        for c in ["propel-guest-init", "propel-proto"] {
            let manifest = std::fs::read_to_string(root().join(format!("crates/{c}/Cargo.toml"))).unwrap();
            let doc: toml::Table = manifest.parse().unwrap();
            assert!(doc["package"]["version"].is_str(), "{c} has a version of its own");
        }
    }

    #[test]
    fn every_recipe_type_rejects_unknown_keys() {
        let src = std::fs::read_to_string(root().join("crates/propel-core/src/recipe.rs")).unwrap();
        assert!(
            src.matches("Deserialize)]").count() >= 10,
            "the scan found too few types"
        );
        assert_eq!(lenient_items(&src), Vec::<String>::new());
    }

    #[test]
    fn test_files_and_sources_are_told_apart() {
        for rel in [
            "crates/propel-core/src/recipe.rs",
            "crates/propel-core/src/daemon/supervisor/durable.rs",
            "crates/propel-core/build.rs",
            "xtask/src/main.rs",
        ] {
            assert!(is_source(rel), "{rel}");
        }
        for rel in [
            "crates/propel-core/src/recipe/tests.rs",
            "crates/propel-core/tests/typestate.rs",
            "crates/propel-core/tests/ui/resume.rs",
            "crates/propel-core/src/daemon/tests/fixtures.rs",
            "crates/propel-core/Cargo.toml",
            "crates/propel-core/src/velocity/default.toml",
            "tests/it/run.sh",
            "scripts/x.rs",
            "crates/propel-core/benches/b.rs",
        ] {
            assert!(!is_source(rel), "{rel}");
        }
        assert!(is_test_file("crates/a/src/x/tests.rs") && !is_test_file("crates/a/src/attests.rs"));
    }

    #[test]
    fn sources_are_the_rust_sources_under_crates_and_xtask() {
        let d = tempfile::tempdir().unwrap();
        for rel in [
            "crates/a/src/lib.rs",
            "crates/a/src/m/tests.rs",
            "crates/a/build.rs",
            "crates/a/target/x/src/gen.rs",
            "crates/a/.hidden/src/x.rs",
            "xtask/src/main.rs",
            "other/src/lib.rs",
        ] {
            let p = d.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        assert_eq!(
            sources(d.path()),
            ["crates/a/build.rs", "crates/a/src/lib.rs", "xtask/src/main.rs"]
        );
        // A root without crates/ or xtask/ has no sources.
        assert!(sources(&d.path().join("other")).is_empty());
    }

    #[test]
    fn a_module_doc_is_the_first_non_blank_line() {
        assert!(has_module_doc("//! What this is.\nuse x;"));
        assert!(has_module_doc("\n\n//! After blank lines.\n"));
        assert!(!has_module_doc("// a plain comment\n//! too late\n"));
        assert!(!has_module_doc("/// an item doc\nfn f() {}"));
        assert!(!has_module_doc("use x;\n"));
        assert!(!has_module_doc(""));
    }

    #[test]
    fn proto_may_not_gain_a_dependency_a_build_script_dep_or_a_target_table() {
        let ok = "[package]\nname = \"p\"\n[dependencies]\nhex = \"1\"\nserde = \"1\"\n\
                  [dev-dependencies]\ntempfile = \"3\"\n";
        assert!(proto_dep_problems(ok).is_empty());
        let bad = "[dependencies]\nserde = \"1\"\npropel-core = { path = \"../propel-core\" }\n\
                   [build-dependencies]\ncc = \"1\"\n\
                   [target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n";
        let p = proto_dep_problems(bad);
        assert_eq!(p.len(), 3, "{p:?}");
        assert!(
            p[0].contains("propel-core") && p[1].contains("build-dependencies") && p[2].contains("target")
        );
        assert!(
            proto_dep_problems("not = [toml")
                .first()
                .unwrap()
                .contains("unparsable")
        );
    }

    #[test]
    fn a_deserialized_type_without_deny_unknown_fields_is_named_with_its_line() {
        let src = r#"
/// Strict.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Good { a: u8 }

#[derive(
    Debug,
    Clone,
    Deserialize,
)]
#[serde(
    default,
    deny_unknown_fields
)]
pub struct WrappedGood { a: u8 }

#[derive(Deserialize)]
#[serde(try_from = "Raw")]
pub struct Delegated(u8);

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Either { A(u8), B { x: u8 } }

#[derive(Debug, Deserialize)]
/// A doc between attributes.
#[serde(default)]
pub struct Lenient { a: u8 }

#[derive(Deserialize)]
pub(crate) enum Tagged { A { x: u8 } }

#[derive(Debug, Serialize)]
pub struct OutputOnly { a: u8 }

struct NoDerive;

#[cfg(test)]
mod tests;
#[derive(Deserialize)]
struct AfterAMod { a: u8 }

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum LooseUntagged { A(u8), B { x: u8 } }

#[derive(Deserialize)]
pub(in crate::recipe) struct Scoped(u8);
"#;
        assert_eq!(
            lenient_items(src),
            [
                "29: Lenient",
                "32: Tagged",
                "42: AfterAMod",
                "46: LooseUntagged",
                "49: Scoped"
            ]
        );
    }

    #[cfg(unix)]
    fn commit_msg(args: &[&str]) -> bool {
        std::process::Command::new("bash")
            .arg(root().join("scripts/check-commit-msg.sh"))
            .args(args)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    #[cfg(unix)]
    #[test]
    fn commit_messages_and_pr_titles_must_be_conventional() {
        for ok in [
            "feat: add a thing",
            "fix(cli): mend a thing",
            "perf!: faster, incompatibly",
            "chore(deps,ci): bump",
            "docs: trim AGENTS.md (#25)",
        ] {
            assert!(commit_msg(&["--title", ok]), "{ok}");
        }
        for bad in [
            "Round 3: faster builds",
            "feat:missing space",
            "feature: not a type",
            "Feat: capitalised",
            "fix(): empty scope",
            "fix: ",
            "Merge pull request #17 from x/y",
            "",
        ] {
            assert!(!commit_msg(&["--title", bad]), "{bad:?}");
        }
        // A commit's message file: git's own subjects pass, comments and the body are ignored.
        let d = tempfile::tempdir().unwrap();
        let file = |text: &str| {
            let p = d.path().join("MSG");
            std::fs::write(&p, text).unwrap();
            p.to_string_lossy().into_owned()
        };
        for ok in [
            "feat: x\n\nBody text.\n# Please enter the commit message\n",
            "# comment first\n\nfix: y\n",
            "Merge branch 'main' into feature\n",
            "Revert \"feat: x\"\n",
            "Reapply \"feat: x\"\n",
            "fixup! feat: x\n",
            "squash! feat: x\n",
            "amend! feat: x\n",
        ] {
            assert!(commit_msg(&[&file(ok)]), "{ok:?}");
        }
        for bad in ["Round 3: x\n", "# only a comment\n", "update stuff\n"] {
            assert!(!commit_msg(&[&file(bad)]), "{bad:?}");
        }
        assert!(!commit_msg(&[]), "no argument is a usage error");
        assert!(!commit_msg(&["/nonexistent/MSG"]));
    }
}
