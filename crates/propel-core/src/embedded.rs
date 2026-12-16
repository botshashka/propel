//! Artefacts embedded at build time by `build.rs`.
//!
//! - [`AGENT_JAR`]: `guest/propel-guard-agent.jar`; the build fails unless its sha256 equals the
//!   first token of `guest/agent/SHA256`.
//! - [`FLUSH_JAR`]: `guest/propel-flush.jar`, checked the same way against `guest/flush/SHA256`.
//! - [`RENEW_JAR`]: `guest/propel-renew-agent.jar`, against `guest/renew/SHA256`.
//! - [`GUEST_INIT`]: the static-musl `propel-guest-init` named by `PROPEL_GUEST_INIT` at build
//!   time (`cargo xtask dist`), or zero bytes in a plain `cargo build`.

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// The embedded guest init, or `env_unsupported` for a dev build (spec §1: `propel setup`
/// refuses to build a rootfs from a stub).
pub fn guest_init() -> crate::Result<&'static [u8]> {
    if GUEST_INIT.is_empty() {
        Err(crate::PropelError::dev_build())
    } else {
        Ok(GUEST_INIT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::Sha256Hex;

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
        // Re-hashed here too, against a stale `OUT_DIR`.
        assert_eq!(Sha256Hex::of(AGENT_JAR).to_string(), AGENT_SHA256);
        assert_eq!(AGENT_SHA256, pinned_sha());
        // A jar is a zip: local file header magic.
        assert_eq!(&AGENT_JAR[..4], b"PK\x03\x04");
    }

    #[test]
    fn embedded_flush_plugin_matches_the_committed_pin() {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/flush/SHA256");
        let pinned = std::fs::read_to_string(p).unwrap();
        assert_eq!(Sha256Hex::of(FLUSH_JAR).to_string(), FLUSH_SHA256);
        assert_eq!(Some(FLUSH_SHA256), pinned.split_whitespace().next());
        assert_eq!(&FLUSH_JAR[..4], b"PK\x03\x04");
    }

    #[test]
    fn embedded_renew_agent_matches_the_committed_pin() {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/renew/SHA256");
        let pinned = std::fs::read_to_string(p).unwrap();
        assert_eq!(Sha256Hex::of(RENEW_JAR).to_string(), RENEW_SHA256);
        assert_eq!(Some(RENEW_SHA256), pinned.split_whitespace().next());
        assert_eq!(&RENEW_JAR[..4], b"PK\x03\x04");
    }

    #[test]
    fn guest_init_stub_is_refused_and_real_init_is_hashed() {
        match GUEST_INIT_SHA256 {
            None => {
                assert!(GUEST_INIT.is_empty());
                let e = guest_init().unwrap_err();
                assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
                assert!(e.to_string().contains("dev build without guest init"));
            }
            Some(sha) => {
                assert_eq!(Sha256Hex::of(guest_init().unwrap()).to_string(), sha);
            }
        }
    }
}
