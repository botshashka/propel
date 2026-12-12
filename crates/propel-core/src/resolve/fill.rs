//! PaperMC Fill v3 (`https://fill.papermc.io/v3`): Paper, Folia and Velocity builds and their
//! jar. The three projects answer in the same shape.
//!
//! - `GET /projects/{project}/versions/{version}/builds/{n}` → one build;
//! - `GET /projects/{project}/versions/{version}/builds?channel=STABLE` → the stable builds,
//!   newest first (`[]` when a version has none yet, e.g. a fresh release line in ALPHA);
//! - `GET /projects/velocity/versions/{version}/builds` → every build: a Velocity release can
//!   be `RECOMMENDED` with no `STABLE` build at all (3.5.1), and a `-SNAPSHOT` version is all
//!   `BETA`.
//!
//! A build's `downloads["server:default"]` carries the jar's `url`, `size` and
//! `checksums.sha256`. Errors are `{"ok":false,"error":"version_not_found"|"build_not_found",…}`
//! with HTTP 404. The golden tests parse responses captured from the live API.

use serde::Deserialize;
use std::collections::BTreeMap;

pub const BASE: &str = "https://fill.papermc.io/v3";
pub const SERVER_DOWNLOAD: &str = "server:default";
pub const STABLE: &str = "STABLE";
pub const RECOMMENDED: &str = "RECOMMENDED";

/// The Fill projects Propel resolves.
pub const PAPER: &str = "paper";
pub const FOLIA: &str = "folia";
pub const VELOCITY: &str = "velocity";

/// The channels a project's "latest" build, or a pinned Velocity build, may come from.
pub fn release_channels(project: &str) -> &'static [&'static str] {
    if project == VELOCITY {
        &[STABLE, RECOMMENDED]
    } else {
        &[STABLE]
    }
}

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
pub use crate::recipe::valid_paper_version as valid_version;

pub fn build_url(base: &str, project: &str, version: &str, build: u32) -> String {
    format!("{base}/projects/{project}/versions/{version}/builds/{build}")
}

/// The builds a "latest" pick chooses from: the `STABLE` ones, or for Velocity all of them
/// (its releases may be `RECOMMENDED` only).
pub fn release_builds_url(base: &str, project: &str, version: &str) -> String {
    if project == VELOCITY {
        format!("{base}/projects/{project}/versions/{version}/builds")
    } else {
        format!("{base}/projects/{project}/versions/{version}/builds?channel={STABLE}")
    }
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
    latest(builds, &[STABLE])
}

/// The newest build in one of `channels`.
pub fn latest<'a>(builds: &'a [Build], channels: &[&str]) -> Option<&'a Build> {
    builds
        .iter()
        .filter(|b| channels.contains(&b.channel.as_str()))
        .max_by_key(|b| b.id)
}

impl Build {
    /// The server jar.
    pub fn server(&self) -> Result<&Download, String> {
        self.downloads.get(SERVER_DOWNLOAD).ok_or_else(|| {
            format!(
                "build {} has no {SERVER_DOWNLOAD:?} download (has: {})",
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
            build_url(BASE, PAPER, "26.3", 273),
            "https://fill.papermc.io/v3/projects/paper/versions/26.3/builds/273"
        );
        assert_eq!(
            release_builds_url(BASE, FOLIA, "26.3"),
            "https://fill.papermc.io/v3/projects/folia/versions/26.3/builds?channel=STABLE"
        );
        assert_eq!(
            release_builds_url(BASE, VELOCITY, "3.5.1"),
            "https://fill.papermc.io/v3/projects/velocity/versions/3.5.1/builds"
        );
        assert!(valid_version("26.3") && valid_version("1.21.11-rc3"));
        assert!(!valid_version("") && !valid_version("26/3") && !valid_version("26.3?x"));
    }

    #[test]
    fn parses_real_folia_responses_in_papers_shape() {
        let b = parse_build(&golden("folia-26.3-build-30.json")).unwrap();
        assert_eq!((b.id, b.channel.as_str()), (30, STABLE));
        let d = b.server().unwrap();
        assert_eq!(d.name, "folia-26.3-30.jar");
        assert_eq!(
            d.checksums.sha256.to_string(),
            "a49e498c4973edbd1aaac2ca72da72e06ad8d423842f6a9595fab60e33f07cab"
        );
        let stable = parse_builds(&golden("folia-26.3-builds-stable.json")).unwrap();
        assert_eq!(latest_stable(&stable).unwrap().id, 30);
        assert_eq!(
            parse_build(&golden("folia-26.3-builds-latest.json")).unwrap().id,
            30
        );
        let all = parse_builds(&golden("folia-26.3-builds.json")).unwrap();
        assert!(all.len() >= stable.len());
        assert_eq!(latest_stable(&all).unwrap().id, 30);
        assert_eq!(
            parse_error(&golden("folia-26.3-build-99999-404.json"))
                .unwrap()
                .error,
            "build_not_found"
        );
        assert_eq!(
            parse_error(&golden("folia-9.9-builds-404.json")).unwrap().error,
            "version_not_found"
        );
        // Purpur is not on Fill.
        assert_eq!(
            parse_error(&golden("purpur-404.json")).unwrap().error,
            "project_not_found"
        );
    }

    #[test]
    fn parses_real_velocity_responses_and_takes_recommended_never_beta() {
        let b = parse_build(&golden("velocity-4.3.1-build-45.json")).unwrap();
        assert_eq!((b.id, b.channel.as_str()), (45, STABLE));
        assert_eq!(
            b.server().unwrap().checksums.sha256.to_string(),
            "0844bcabdcdb4f5b875906fd4c3365bc1bb76918e42bc595ed88ad195258dd75"
        );
        let all = parse_builds(&golden("velocity-4.3.1-builds.json")).unwrap();
        let stable = parse_builds(&golden("velocity-4.3.1-builds-stable.json")).unwrap();
        assert_eq!(latest_stable(&stable).unwrap().id, 45);
        assert_eq!(latest(&all, release_channels(VELOCITY)).unwrap().id, 45);
        // 3.5.1's only build is RECOMMENDED: no stable build, but a release one.
        let rec = parse_builds(&golden("velocity-3.5.1-builds.json")).unwrap();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].channel, RECOMMENDED);
        assert!(latest_stable(&rec).is_none());
        assert_eq!(latest(&rec, release_channels(VELOCITY)).unwrap().id, 615);
        assert!(
            parse_builds(&golden("velocity-3.5.1-builds-stable.json"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            parse_builds(&golden("velocity-3.5.1-builds-recommended.json")).unwrap(),
            rec
        );
        // A snapshot version is BETA only: nothing to pick.
        let beta = parse_builds(&golden("velocity-4.3.2-SNAPSHOT-builds.json")).unwrap();
        assert!(!beta.is_empty() && beta.iter().all(|b| b.channel == "BETA"));
        assert!(latest(&beta, release_channels(VELOCITY)).is_none());
        assert_eq!(
            parse_build(&golden("velocity-4.3.2-SNAPSHOT-builds-latest.json"))
                .unwrap()
                .channel,
            "BETA"
        );
        assert_eq!(release_channels(PAPER), [STABLE]);
    }
}
