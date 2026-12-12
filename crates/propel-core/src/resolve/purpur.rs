//! Purpur v2 (`https://api.purpurmc.org/v2/purpur`): builds and their jar.
//!
//! - `GET /{version}` → `{"builds":{"latest":"2662","all":[…]}}` (build numbers are strings,
//!   global across Minecraft versions);
//! - `GET /{version}/{build}` (or `/{version}/latest`) → one build: `result` (`SUCCESS` or
//!   `FAILURE`) and the jar's `md5`;
//! - `GET /{version}/{build}/download` → the jar.
//!
//! Purpur publishes no sha256 and no size: the md5 is a transport check only, and Propel computes
//! the sha256 on the first resolve and pins it in `propel.lock` (enforced under `--locked`).
//! Errors are HTTP 404 `{"error":"version not found"|"build not found"}`. The golden tests parse
//! responses captured from the live API.

use serde::Deserialize;

pub const BASE: &str = "https://api.purpurmc.org/v2/purpur";
pub const SUCCESS: &str = "SUCCESS";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Build {
    pub version: String,
    pub build: String,
    pub result: String,
    pub md5: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ApiError {
    pub error: String,
}

pub fn build_url(base: &str, version: &str, build: Option<u32>) -> String {
    match build {
        Some(n) => format!("{base}/{version}/{n}"),
        None => format!("{base}/{version}/latest"),
    }
}

pub fn download_url(base: &str, version: &str, build: u32) -> String {
    format!("{base}/{version}/{build}/download")
}

pub fn parse_build(body: &[u8]) -> Result<Build, String> {
    serde_json::from_slice(body).map_err(|e| format!("unexpected Purpur build response: {e}"))
}

pub fn parse_error(body: &[u8]) -> Option<ApiError> {
    serde_json::from_slice(body).ok()
}

impl Build {
    /// The build number (Purpur sends it as a string).
    pub fn id(&self) -> Result<u32, String> {
        self.build
            .parse()
            .map_err(|_| format!("Purpur build {:?} is not a number", self.build))
    }

    /// The md5 Purpur publishes, as bytes.
    pub fn md5(&self) -> Result<[u8; 16], String> {
        crate::assets::download::parse_hex(&self.md5)
            .ok_or_else(|| format!("Purpur md5 {:?} is not an md5", self.md5))
    }

    pub fn succeeded(&self) -> bool {
        self.result == SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/golden/purpur/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn parses_real_purpur_v2_build_response() {
        let b = parse_build(&golden("26.3-2662.json")).unwrap();
        assert_eq!((b.version.as_str(), b.id().unwrap()), ("26.3", 2662));
        assert!(b.succeeded());
        assert_eq!(hex::encode(b.md5().unwrap()), "ac6615584dee8a92947ae2e5c927c2d1");
        assert_eq!(parse_build(&golden("26.3-latest.json")).unwrap(), b);
    }

    #[test]
    fn parses_real_purpur_v2_errors() {
        assert_eq!(
            parse_error(&golden("26.3-99999-404.json")).unwrap().error,
            "build not found"
        );
        assert_eq!(
            parse_error(&golden("9.9-404.json")).unwrap().error,
            "version not found"
        );
        assert!(parse_error(b"<html>").is_none());
    }

    #[test]
    fn edge_cases() {
        let mut b = parse_build(&golden("26.3-2662.json")).unwrap();
        b.result = "FAILURE".into();
        assert!(!b.succeeded());
        b.build = "x".into();
        assert!(b.id().unwrap_err().contains("not a number"));
        b.md5 = "zz".into();
        assert!(b.md5().unwrap_err().contains("not an md5"));
        assert!(parse_build(b"{}").unwrap_err().contains("unexpected Purpur"));
        assert_eq!(
            build_url(BASE, "26.3", None),
            "https://api.purpurmc.org/v2/purpur/26.3/latest"
        );
        assert_eq!(
            build_url(BASE, "26.3", Some(2662)),
            "https://api.purpurmc.org/v2/purpur/26.3/2662"
        );
        assert_eq!(
            download_url(BASE, "26.3", 2662),
            "https://api.purpurmc.org/v2/purpur/26.3/2662/download"
        );
    }
}
