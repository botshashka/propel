//! Digest value types.
//!
//! - [`Sha256Hex`]: bare lowercase hex — fields literally named `sha256`.
//! - [`Digest`]: `sha256:<hex>` — identity hashes (`recipe_hash`, `assets_hash`, `cpu_fingerprint`,
//!   `fingerprint_hash`).
//! - [`Sha512Hex`]: bare lowercase hex — the sha512 Modrinth publishes.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::Sha256;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sha256Hex(pub [u8; 32]);

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest(pub [u8; 32]);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha512Hex(pub [u8; 64]);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid digest {0:?}: expected {1}")]
pub struct DigestParseError(pub String, pub &'static str);

fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N || s.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let mut out = [0u8; N];
    hex::decode_to_slice(s, &mut out).ok()?;
    Some(out)
}

impl From<Digest> for Sha256Hex {
    fn from(d: Digest) -> Self {
        Sha256Hex(d.0)
    }
}

impl From<Sha256Hex> for Digest {
    fn from(h: Sha256Hex) -> Self {
        Digest(h.0)
    }
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    Sha256::digest(bytes).into()
}

impl Sha256Hex {
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha256(bytes))
    }

    /// A digest as the HTTP API takes it: `sha256:<hex>` or the bare hex.
    pub fn from_api(s: &str) -> Result<Self, String> {
        s.strip_prefix("sha256:")
            .unwrap_or(s)
            .parse()
            .map_err(|_| format!("{s:?} is not sha256:<64 hex digits>"))
    }
}

impl Digest {
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha256(bytes))
    }

    /// The 64 hex chars, without the `sha256:` prefix (for file names, which can't hold `:`).
    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }

    /// `sha256:` and the first 12 hex chars: enough to tell digests apart in progress lines.
    /// `sha256-<hex>`: the digest as a file name (no `:`).
    pub fn file_stem(&self) -> String {
        format!("sha256-{}", self.hex())
    }

    /// The inverse of [`Digest::file_stem`].
    pub fn from_file_stem(stem: &str) -> Option<Digest> {
        stem.strip_prefix("sha256-").and_then(parse_hex).map(Digest)
    }

    pub fn short(&self) -> String {
        format!("sha256:{}", &self.hex()[..12])
    }
}

impl FromStr for Sha256Hex {
    type Err = DigestParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_hex(s)
            .map(Self)
            .ok_or_else(|| DigestParseError(s.to_owned(), "a sha256 as 64 lowercase hex chars"))
    }
}

impl FromStr for Digest {
    type Err = DigestParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.strip_prefix("sha256:")
            .and_then(parse_hex)
            .map(Self)
            .ok_or_else(|| DigestParseError(s.to_owned(), "\"sha256:\" + 64 lowercase hex chars"))
    }
}

impl FromStr for Sha512Hex {
    type Err = DigestParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_hex(s)
            .map(Self)
            .ok_or_else(|| DigestParseError(s.to_owned(), "a sha512 as 128 lowercase hex chars"))
    }
}

impl fmt::Display for Sha512Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for Sha512Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha512Hex({self})")
    }
}

impl fmt::Display for Sha256Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{}", hex::encode(self.0))
    }
}

impl fmt::Debug for Sha256Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256Hex({self})")
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({self})")
    }
}

macro_rules! string_serde {
    ($t:ty) => {
        impl Serialize for $t {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }
        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}
string_serde!(Sha256Hex);
string_serde!(Digest);
string_serde!(Sha512Hex);

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn hashes_and_formats_both_spellings() {
        assert_eq!(Sha256Hex::of(b"").to_string(), EMPTY);
        assert_eq!(Digest::of(b"").to_string(), format!("sha256:{EMPTY}"));
        assert_eq!(format!("{:?}", Sha256Hex::of(b"")), format!("Sha256Hex({EMPTY})"));
        assert_eq!(
            format!("{:?}", Digest::of(b"")),
            format!("Digest(sha256:{EMPTY})")
        );
    }

    #[test]
    fn parses_and_round_trips_through_serde() {
        let h: Sha256Hex = serde_json::from_str(&format!("\"{EMPTY}\"")).unwrap();
        assert_eq!(h, Sha256Hex::of(b""));
        assert_eq!(serde_json::to_string(&h).unwrap(), format!("\"{EMPTY}\""));
        let d: Digest = serde_json::from_str(&format!("\"sha256:{EMPTY}\"")).unwrap();
        assert_eq!(d.0, h.0);
    }

    #[test]
    fn rejects_malformed_digests() {
        let upper = EMPTY.to_ascii_uppercase();
        for bad in [
            "",
            "…",
            &EMPTY[..63],
            &format!("{EMPTY}0"),
            &upper,
            &format!("sha256:{EMPTY}"),
            &EMPTY.replace('e', "g"),
        ] {
            assert!(bad.parse::<Sha256Hex>().is_err(), "{bad}");
        }
        for bad in [
            EMPTY.to_owned(),
            format!("sha512:{EMPTY}"),
            format!("sha256:{upper}"),
            "sha256:".into(),
        ] {
            let e = bad.parse::<Digest>().unwrap_err();
            assert!(e.to_string().contains("sha256:"), "{e}");
        }
        assert!(serde_json::from_str::<Digest>("\"nope\"").is_err());
        assert!(serde_json::from_str::<Sha256Hex>("1").is_err());
    }

    #[test]
    fn sha512_and_conversions() {
        let hex = "ab".repeat(64);
        let h: Sha512Hex = serde_json::from_str(&format!("\"{hex}\"")).unwrap();
        assert_eq!(h.to_string(), hex);
        assert_eq!(format!("{h:?}"), format!("Sha512Hex({hex})"));
        for bad in ["AB".repeat(64), "ab".repeat(63), EMPTY.to_owned()] {
            assert!(
                bad.parse::<Sha512Hex>()
                    .unwrap_err()
                    .to_string()
                    .contains("sha512")
            );
        }
        let d = Digest::of(b"");
        assert_eq!(Digest::from(Sha256Hex::from(d)), d);
    }
}
