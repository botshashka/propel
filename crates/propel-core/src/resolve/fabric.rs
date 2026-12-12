//! Fabric Meta v2 (`https://meta.fabricmc.net/v2`) and Fabric's Maven: a game version, loader
//! and installer, the server launcher, and the libraries it downloads.
//!
//! - `GET /versions/game`, `/versions/loader`, `/versions/installer` → `[{version, stable, …}]`;
//!   Propel takes only `stable: true` entries;
//! - `GET /versions/loader/{game}/{loader}` → the pair, or HTTP 400 with `[]` (an unknown game)
//!   or a plain-text message (`no loader version found for 0.0.0`);
//! - `GET /versions/loader/{game}/{loader}/server/json` → the launcher's libraries: sha256 for
//!   each but `fabric-loader` itself, whose digest is the Maven `.sha256` sidecar;
//! - `GET /versions/loader/{game}/{loader}/{installer}/server/jar` → the launcher, with no
//!   published digest (Propel pins the sha256 it downloads; query strings are refused).
//!
//! The golden tests parse responses captured from the live API.

use crate::digest::Sha256Hex;
use serde::Deserialize;

pub const META: &str = "https://meta.fabricmc.net/v2";
pub const MAVEN: &str = "https://maven.fabricmc.net";
pub const LOADER: &str = "net.fabricmc:fabric-loader";

/// One `/versions/{game|loader|installer}` entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Version {
    pub version: String,
    pub stable: bool,
}

/// `/versions/loader/{game}/{loader}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Pair {
    pub loader: Version,
}

/// `…/server/json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServerJson {
    pub libraries: Vec<Library>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Library {
    pub name: String,
    #[serde(default)]
    pub sha256: Option<Sha256Hex>,
}

pub fn versions_url(base: &str, what: &str) -> String {
    format!("{base}/versions/{what}")
}

pub fn pair_url(base: &str, game: &str, loader: &str) -> String {
    format!("{base}/versions/loader/{game}/{loader}")
}

pub fn server_json_url(base: &str, game: &str, loader: &str) -> String {
    format!("{base}/versions/loader/{game}/{loader}/server/json")
}

pub fn launcher_url(base: &str, game: &str, loader: &str, installer: &str) -> String {
    format!("{base}/versions/loader/{game}/{loader}/{installer}/server/jar")
}

/// The Maven `.sha256` sidecar of library `coords`.
pub fn sidecar_url(maven: &str, coords: &str) -> Option<String> {
    crate::resolved::maven_path(coords).map(|p| format!("{maven}/{p}.sha256"))
}

pub fn parse_versions(body: &[u8]) -> Result<Vec<Version>, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Fabric Meta versions response: {e}"))
}

pub fn parse_pair(body: &[u8]) -> Result<Pair, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Fabric Meta loader response: {e}"))
}

pub fn parse_server_json(body: &[u8]) -> Result<ServerJson, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Fabric Meta server json: {e}"))
}

/// A Maven `.sha256` sidecar: the hex digest (some repositories append the file name).
pub fn parse_sidecar(body: &[u8]) -> Result<Sha256Hex, String> {
    let text = String::from_utf8_lossy(body);
    let hex = text.split_whitespace().next().unwrap_or_default();
    hex.parse()
        .map_err(|_| format!("unexpected Maven .sha256 sidecar {:?}", text.trim()))
}

/// Why Fabric Meta refused a `/versions/loader/{game}/{loader}` with HTTP 400: `[]` for a game
/// version it doesn't know, a plain-text message for a loader it doesn't know.
pub fn refusal(body: &[u8]) -> Refusal {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text == "[]" {
        Refusal::UnknownGame
    } else {
        Refusal::Other(text.chars().take(200).collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    UnknownGame,
    Other(String),
}

/// The newest stable entry (Meta lists newest first).
pub fn latest_stable(versions: &[Version]) -> Option<&Version> {
    versions.iter().find(|v| v.stable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/golden/fabric/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn parses_real_fabric_meta_versions_responses() {
        let games = parse_versions(&golden("versions-game.json")).unwrap();
        assert!(games.len() > 500);
        assert_eq!(latest_stable(&games).unwrap().version, "26.4");
        assert!(games.iter().any(|g| g.version == "26.3" && g.stable));
        assert!(games.iter().any(|g| g.version == "26.4-rc-2" && !g.stable));
        let loaders = parse_versions(&golden("versions-loader.json")).unwrap();
        assert_eq!(latest_stable(&loaders).unwrap().version, "0.20.1");
        assert!(loaders.iter().any(|l| l.version == "0.20.0" && !l.stable));
        let installers = parse_versions(&golden("versions-installer.json")).unwrap();
        assert_eq!(latest_stable(&installers).unwrap().version, "1.1.2");
        // Intermediary is listed in the same shape.
        assert!(
            !parse_versions(&golden("versions-intermediary.json"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn parses_real_fabric_meta_loader_and_server_json() {
        let p = parse_pair(&golden("versions-loader-26.3-0.20.1.json")).unwrap();
        assert_eq!(
            p.loader,
            Version {
                version: "0.20.1".into(),
                stable: true
            }
        );
        let j = parse_server_json(&golden("loader-26.3-0.20.1-server-json.json")).unwrap();
        assert_eq!(j.libraries.len(), 7);
        assert_eq!(
            j.libraries[0].sha256.unwrap().to_string(),
            "ed825d10ab1399c8c0cb669e688cf0c8c82629b4c8399b58352b68e92ca10fcb"
        );
        // fabric-loader itself comes without a digest: the Maven sidecar has it.
        let loader = j.libraries.iter().find(|l| l.name.starts_with(LOADER)).unwrap();
        assert_eq!(loader.sha256, None);
        assert_eq!(
            sidecar_url(MAVEN, &loader.name).unwrap(),
            "https://maven.fabricmc.net/net/fabricmc/fabric-loader/0.20.1/fabric-loader-0.20.1.jar.sha256"
        );
        assert_eq!(
            parse_sidecar(&golden("loader-0.20.1.jar.sha256"))
                .unwrap()
                .to_string(),
            "d0c5a082e07410aaff9de7ab196aa6b4236002870f9ba3ad5c1260fcce5110ad"
        );
    }

    #[test]
    fn parses_real_fabric_meta_errors() {
        // HTTP 400 `[]`: an unknown game version.
        assert_eq!(refusal(&golden("versions-loader-9.9.json")), Refusal::UnknownGame);
        // HTTP 400 plain text: an unknown loader.
        assert_eq!(
            refusal(&golden("versions-loader-26.3-0.0.0.json")),
            Refusal::Other("no loader version found for 0.0.0".into())
        );
        assert!(parse_pair(&golden("versions-loader-26.3-0.0.0.json")).is_err());
    }

    #[test]
    fn edge_cases() {
        assert!(
            parse_versions(b"{}")
                .unwrap_err()
                .contains("unexpected Fabric Meta versions")
        );
        assert!(parse_server_json(b"[]").unwrap_err().contains("server json"));
        assert!(parse_sidecar(b"nope").unwrap_err().contains("sidecar"));
        let h = "ab".repeat(32);
        assert_eq!(
            parse_sidecar(format!("{h}  fabric-loader.jar\n").as_bytes())
                .unwrap()
                .to_string(),
            h
        );
        assert!(sidecar_url(MAVEN, "bad").is_none());
        assert_eq!(latest_stable(&[]), None);
        assert_eq!(
            launcher_url(META, "26.3", "0.20.1", "1.1.2"),
            "https://meta.fabricmc.net/v2/versions/loader/26.3/0.20.1/1.1.2/server/jar"
        );
        assert_eq!(
            pair_url(META, "26.3", "0.20.1"),
            "https://meta.fabricmc.net/v2/versions/loader/26.3/0.20.1"
        );
        assert_eq!(
            server_json_url(META, "26.3", "0.20.1"),
            "https://meta.fabricmc.net/v2/versions/loader/26.3/0.20.1/server/json"
        );
        assert_eq!(
            versions_url(META, "game"),
            "https://meta.fabricmc.net/v2/versions/game"
        );
        assert_eq!(refusal(&b"x".repeat(500)), Refusal::Other("x".repeat(200)));
    }
}
