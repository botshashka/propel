//! Embeds the guard agent jar (verified against `guest/agent/SHA256`), the guest init binary
//! (`PROPEL_GUEST_INIT`, or a zero-byte stub), and the build id.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{env, fs, process::Command};

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest_dir.join("../..").canonicalize().expect("workspace root");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());

    // ---- guard agent: committed jar must match the pinned digest ----
    let jar = root.join("guest/propel-guard-agent.jar");
    let sha_file = root.join("guest/agent/SHA256");
    println!("cargo:rerun-if-changed={}", jar.display());
    println!("cargo:rerun-if-changed={}", sha_file.display());
    let jar_bytes =
        fs::read(&jar).unwrap_or_else(|e| panic!("read {}: {e} (run `cargo xtask agent`)", jar.display()));
    let pinned = fs::read_to_string(&sha_file).unwrap_or_else(|e| panic!("read {}: {e}", sha_file.display()));
    let pinned = pinned
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let actual = sha256_hex(&jar_bytes);
    if pinned != actual {
        panic!(
            "guest/propel-guard-agent.jar sha256 {actual} does not match guest/agent/SHA256 {pinned}; \
             rebuild with `cargo xtask agent`"
        );
    }

    // ---- guest init: real binary from `cargo xtask dist`, else a zero-byte stub ----
    println!("cargo:rerun-if-env-changed=PROPEL_GUEST_INIT");
    let (init_path, init_sha) = match env::var_os("PROPEL_GUEST_INIT").filter(|v| !v.is_empty()) {
        Some(p) => {
            let p = PathBuf::from(p);
            println!("cargo:rerun-if-changed={}", p.display());
            let bytes = fs::read(&p).unwrap_or_else(|e| panic!("PROPEL_GUEST_INIT={}: {e}", p.display()));
            assert!(!bytes.is_empty(), "PROPEL_GUEST_INIT={} is empty", p.display());
            (p.canonicalize().unwrap(), Some(sha256_hex(&bytes)))
        }
        None => {
            let stub = out.join("guest-init.stub");
            fs::write(&stub, b"").unwrap();
            (stub, None)
        }
    };

    // ---- build id ----
    println!("cargo:rerun-if-env-changed=PROPEL_BUILD_ID");
    let build_id = env::var("PROPEL_BUILD_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| git_build_id(&root));

    let lit = |p: &Path| format!("{:?}", p.to_str().expect("utf-8 path"));
    let init_sha_lit = match &init_sha {
        Some(s) => format!("Some({s:?})"),
        None => "None".to_owned(),
    };
    let generated = format!(
        "pub const AGENT_JAR: &[u8] = include_bytes!({jar});\n\
         pub const AGENT_SHA256: &str = {actual:?};\n\
         pub const GUEST_INIT: &[u8] = include_bytes!({init});\n\
         pub const GUEST_INIT_SHA256: Option<&str> = {init_sha_lit};\n\
         pub const BUILD_ID: &str = {build_id:?};\n",
        jar = lit(&jar),
        init = lit(&init_path),
    );
    fs::write(out.join("embedded.rs"), generated).unwrap();
}

/// Short git commit of the workspace, or `dev` outside a checkout.
fn git_build_id(root: &Path) -> String {
    let git = root.join(".git");
    for f in ["HEAD", "packed-refs"] {
        if git.join(f).exists() {
            println!("cargo:rerun-if-changed={}", git.join(f).display());
        }
    }
    // Watch the branch ref even before it exists (first commit), so the id never sticks at `dev`.
    if let Ok(head) = fs::read_to_string(git.join("HEAD"))
        && let Some(r) = head.trim().strip_prefix("ref: ")
    {
        println!("cargo:rerun-if-changed={}", git.join(r).display());
    }
    Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dev".to_owned())
}
