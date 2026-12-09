//! PaperMC Fill v3 (`https://fill.papermc.io/v3`): Paper builds and their server jar.
//!
//! - `GET /projects/paper/versions/{version}/builds/{n}` → one build;
//! - `GET /projects/paper/versions/{version}/builds?channel=STABLE` → the stable builds, newest
//!   first (`[]` when a version has none yet, e.g. a fresh release line in ALPHA).
//!
//! A build's `downloads["server:default"]` carries the jar's `url`, `size` and
//! `checksums.sha256`. Errors are `{"ok":false,"error":"version_not_found"|"build_not_found",…}`
//! with HTTP 404. The golden tests parse responses captured from the live API.

use serde::Deserialize;
use std::collections::BTreeMap;

pub const BASE: &str = "https://fill.papermc.io/v3";
pub const SERVER_DOWNLOAD: &str = "server:default";
pub const STABLE: &str = "STABLE";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Build {
    pub id: u32,
    pub channel: String,
    pub downloads: BTreeMap<String, Download>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Download {
    pub name: String,
    pub checksums: Checksums,
    pub size: u64,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Checksums {
    pub sha256: crate::digest::Sha256Hex,
}

/// Fill's error body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ApiError {
    pub error: String,
    #[serde(default)]
    pub message: String,
}

/// Path segments are interpolated into URLs: Paper versions are `[A-Za-z0-9._-]`.
pub fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

pub fn build_url(base: &str, version: &str, build: u32) -> String {
    format!("{base}/projects/paper/versions/{version}/builds/{build}")
}

pub fn stable_builds_url(base: &str, version: &str) -> String {
    format!("{base}/projects/paper/versions/{version}/builds?channel={STABLE}")
}

pub fn parse_build(body: &[u8]) -> Result<Build, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Fill build response: {e}"))
}

pub fn parse_builds(body: &[u8]) -> Result<Vec<Build>, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Fill builds response: {e}"))
}

pub fn parse_error(body: &[u8]) -> Option<ApiError> {
    serde_json::from_slice(body).ok()
}

/// The newest stable build.
pub fn latest_stable(builds: &[Build]) -> Option<&Build> {
    builds.iter().filter(|b| b.channel == STABLE).max_by_key(|b| b.id)
}

impl Build {
    /// The server jar.
    pub fn server(&self) -> Result<&Download, String> {
        self.downloads.get(SERVER_DOWNLOAD).ok_or_else(|| {
            format!(
                "Paper build {} has no {SERVER_DOWNLOAD:?} download (has: {})",
                self.id,
                self.downloads.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/golden/fill/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    const PAPER_273: &str = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364";

    #[test]
    fn parses_real_fill_v3_build_response() {
        let b = parse_build(&golden("paper-26.3-build-273.json")).unwrap();
        assert_eq!((b.id, b.channel.as_str()), (273, STABLE));
        let d = b.server().unwrap();
        assert_eq!(d.name, "paper-26.3-273.jar");
        assert_eq!(d.size, 55_322_066);
        assert_eq!(d.checksums.sha256.to_string(), PAPER_273);
        assert_eq!(
            d.url,
            format!("https://fill-data.papermc.io/v1/objects/{PAPER_273}/paper-26.3-273.jar")
        );
    }

    #[test]
    fn parses_real_fill_v3_stable_builds_response() {
        let builds = parse_builds(&golden("paper-26.3-builds-stable.json")).unwrap();
        assert!(builds.len() > 50, "{}", builds.len());
        assert!(builds.iter().all(|b| b.channel == STABLE && b.server().is_ok()));
        assert_eq!(latest_stable(&builds).unwrap().id, 273);
        // A version with no stable build yet answers an empty list.
        let none = parse_builds(&golden("paper-26.4-builds-stable.json")).unwrap();
        assert!(none.is_empty() && latest_stable(&none).is_none());
    }

    #[test]
    fn parses_real_fill_v3_errors() {
        let e = parse_error(&golden("paper-26.3-build-99999-404.json")).unwrap();
        assert_eq!(e.error, "build_not_found");
        let e = parse_error(&golden("paper-9.9-builds-404.json")).unwrap();
        assert_eq!(e.error, "version_not_found");
        assert!(e.message.contains("No version"));
        assert!(parse_error(b"<html>").is_none());
    }

    #[test]
    fn edge_cases() {
        assert!(parse_build(b"{}").unwrap_err().contains("unexpected Fill build"));
        assert!(
            parse_builds(b"{}")
                .unwrap_err()
                .contains("unexpected Fill builds")
        );
        let mut b = parse_build(&golden("paper-26.3-build-273.json")).unwrap();
        b.downloads.clear();
        assert!(b.server().unwrap_err().contains("no \"server:default\""));
        // Non-stable builds never count as latest-stable.
        let mut alpha = parse_build(&golden("paper-26.3-build-273.json")).unwrap();
        alpha.channel = "ALPHA".into();
        assert!(latest_stable(&[alpha]).is_none());
        assert_eq!(
            build_url(BASE, "26.3", 273),
            "https://fill.papermc.io/v3/projects/paper/versions/26.3/builds/273"
        );
        assert_eq!(
            stable_builds_url(BASE, "26.3"),
            "https://fill.papermc.io/v3/projects/paper/versions/26.3/builds?channel=STABLE"
        );
        assert!(valid_version("26.3") && valid_version("1.21.11-rc3"));
        assert!(!valid_version("") && !valid_version("26/3") && !valid_version("26.3?x"));
    }
}
