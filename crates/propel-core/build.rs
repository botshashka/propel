//! Embeds the guard agent jar (verified against `guest/agent/SHA256`), the durable flush plugin
//! (against `guest/flush/SHA256`) and the guest init binary
//! (`PROPEL_GUEST_INIT`, or a zero-byte stub).

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{env, fs};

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
    let pinned = pinned.split_whitespace().next().unwrap_or_default();
    let actual = sha256_hex(&jar_bytes);
    if pinned != actual {
        panic!(
            "guest/propel-guard-agent.jar sha256 {actual} does not match guest/agent/SHA256 {pinned}; \
             rebuild with `cargo xtask agent`"
        );
    }

    // ---- flush plugin: committed jar must match the pinned digest ----
    let flush = root.join("guest/propel-flush.jar");
    let flush_sha_file = root.join("guest/flush/SHA256");
    println!("cargo:rerun-if-changed={}", flush.display());
    println!("cargo:rerun-if-changed={}", flush_sha_file.display());
    let flush_bytes = fs::read(&flush)
        .unwrap_or_else(|e| panic!("read {}: {e} (run `cargo xtask flush-plugin`)", flush.display()));
    let flush_pinned = fs::read_to_string(&flush_sha_file)
        .unwrap_or_else(|e| panic!("read {}: {e}", flush_sha_file.display()));
    let flush_pinned = flush_pinned.split_whitespace().next().unwrap_or_default();
    let flush_actual = sha256_hex(&flush_bytes);
    if flush_pinned != flush_actual {
        panic!(
            "guest/propel-flush.jar sha256 {flush_actual} does not match guest/flush/SHA256 {flush_pinned}; \
             rebuild with `cargo xtask flush-plugin`"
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

    let lit = |p: &Path| format!("{:?}", p.to_str().expect("utf-8 path"));
    let init_sha_lit = match &init_sha {
        Some(s) => format!("Some({s:?})"),
        None => "None".to_owned(),
    };
    let generated = format!(
        "pub const AGENT_JAR: &[u8] = include_bytes!({jar});\n\
         pub const AGENT_SHA256: &str = {actual:?};\n\
         pub const FLUSH_JAR: &[u8] = include_bytes!({flush});\n\
         pub const FLUSH_SHA256: &str = {flush_actual:?};\n\
         pub const GUEST_INIT: &[u8] = include_bytes!({init});\n\
         pub const GUEST_INIT_SHA256: Option<&str> = {init_sha_lit};\n",
        jar = lit(&jar),
        flush = lit(&flush),
        init = lit(&init_path),
    );
    fs::write(out.join("embedded.rs"), generated).unwrap();
}
