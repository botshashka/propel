//! Artefacts embedded at build time by `build.rs`.
//!
//! - [`AGENT_JAR`]: `guest/propel-guard-agent.jar`; the build fails unless its sha256 equals the
//!   first token of `guest/agent/SHA256`.
//! - [`GUEST_INIT`]: the static-musl `propel-guest-init` named by `PROPEL_GUEST_INIT` at build
//!   time (`cargo xtask dist`), or zero bytes in a plain `cargo build`.

use sha2::{Digest, Sha256};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// True when this build embeds a real guest init (not the dev stub).
pub fn has_guest_init() -> bool {
    !GUEST_INIT.is_empty()
}

/// The embedded guest init, or `env_unsupported` for a dev build (spec §1: `propel setup`
/// refuses to build a rootfs from a stub).
pub fn guest_init() -> crate::Result<&'static [u8]> {
    if has_guest_init() {
        Ok(GUEST_INIT)
    } else {
        Err(crate::PropelError::EnvUnsupported {
            message: "dev build without guest init".into(),
            remedy: Some("use `cargo xtask dist`".into()),
        })
    }
}

/// Re-hashes the embedded jar (defence against a stale `OUT_DIR`).
pub fn verify_agent() -> bool {
    hex::encode(Sha256::digest(AGENT_JAR)) == AGENT_SHA256
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pinned_sha() -> String {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/agent/SHA256");
        std::fs::read_to_string(p)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn embedded_agent_matches_the_committed_pin() {
        assert!(verify_agent());
        assert_eq!(AGENT_SHA256, pinned_sha());
        // A jar is a zip: local file header magic.
        assert_eq!(&AGENT_JAR[..4], b"PK\x03\x04");
    }

    #[test]
    fn guest_init_stub_is_refused_and_real_init_is_hashed() {
        match GUEST_INIT_SHA256 {
            None => {
                assert!(!has_guest_init());
                let e = guest_init().unwrap_err();
                assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
                assert!(e.to_string().contains("dev build without guest init"));
            }
            Some(sha) => {
                assert!(has_guest_init());
                assert_eq!(hex::encode(Sha256::digest(guest_init().unwrap())), sha);
            }
        }
    }
}
