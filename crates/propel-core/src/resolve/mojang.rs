//! Mojang's piston-meta: the vanilla server jar of a release.
//!
//! - `GET https://piston-meta.mojang.com/mc/game/version_manifest_v2.json` → every version's
//!   `url` and the `sha1` of its version document;
//! - the version document's `downloads.server` → the jar's `url`, `sha1` and `size`.
//!
//! Mojang publishes sha1 only: Propel checks it (and the size) on download, computes the sha256
//! and pins that. The golden tests parse documents captured from the live API.

use serde::Deserialize;

pub const MANIFEST: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Manifest {
    pub versions: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Entry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub sha1: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct VersionDoc {
    pub id: String,
    pub downloads: Downloads,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Downloads {
    pub server: Option<Download>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Download {
    pub sha1: String,
    pub size: u64,
    pub url: String,
}

pub fn parse_manifest(body: &[u8]) -> Result<Manifest, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Mojang version manifest: {e}"))
}

pub fn parse_version(body: &[u8]) -> Result<VersionDoc, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Mojang version document: {e}"))
}

impl Manifest {
    pub fn find(&self, id: &str) -> Option<&Entry> {
        self.versions.iter().find(|v| v.id == id)
    }
}

/// Whether `body`'s sha1 is `want` (hex).
pub fn sha1_is(body: &[u8], want: &str) -> bool {
    use sha1::Digest as _;
    hex::encode(sha1::Sha1::digest(body)) == want.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/golden/mojang/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn parses_real_mojang_manifest_and_version_document() {
        let m = parse_manifest(&golden("version_manifest_v2.json")).unwrap();
        let e = m.find("26.3").unwrap();
        assert_eq!(e.kind, "release");
        assert_eq!(e.sha1, "a49f7d618fe9028d0a983d6dc24c8194b0e5dfb7");
        assert!(m.find("9.9").is_none());
        let doc = golden("26.3.json");
        // The document is the one the manifest names.
        assert!(sha1_is(&doc, &e.sha1));
        assert!(!sha1_is(b"other", &e.sha1));
        let v = parse_version(&doc).unwrap();
        assert_eq!(v.id, "26.3");
        let s = v.downloads.server.unwrap();
        assert_eq!(s.sha1, "33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c");
        assert_eq!(s.size, 62_294_556);
        assert_eq!(
            s.url,
            "https://piston-data.mojang.com/v1/objects/33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c/server.jar"
        );
    }

    #[test]
    fn edge_cases() {
        assert!(parse_manifest(b"{}").unwrap_err().contains("manifest"));
        assert!(parse_version(b"{}").unwrap_err().contains("version document"));
        let v = parse_version(br#"{"id":"x","downloads":{}}"#).unwrap();
        assert!(v.downloads.server.is_none());
    }
}
