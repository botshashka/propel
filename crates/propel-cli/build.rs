//! Resolves the build id (`PROPEL_BUILD_ID`, else the short git commit, else `dev`) into
//! `env!("PROPEL_BUILD_ID_RESOLVED")`. It lives in the leaf crate so a new commit recompiles only
//! the CLI.

use std::path::{Path, PathBuf};
use std::{env, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=PROPEL_BUILD_ID");
    let build_id = env::var("PROPEL_BUILD_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
            git_build_id(&root)
        });
    println!("cargo:rustc-env=PROPEL_BUILD_ID_RESOLVED={build_id}");
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Short git commit of the workspace, or `dev` outside a checkout.
///
/// Watches what moves HEAD, resolved through git so worktrees (where `.git` is a file) work too:
/// the worktree's `HEAD`, the whole `refs/heads` directory (a loose ref that `git pack-refs`
/// deletes must not become a missing watched path, which would rerun this on every build), and
/// `packed-refs` once it exists.
fn git_build_id(root: &Path) -> String {
    let path = |p: &str| git(root, &["rev-parse", "--path-format=absolute", "--git-path", p]);
    for p in ["HEAD", "refs/heads", "packed-refs"] {
        if let Some(p) = path(p).filter(|p| Path::new(p).exists()) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    git(root, &["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "dev".to_owned())
}
