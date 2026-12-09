//! Anonymous OCI registry blob pulls (Docker Registry HTTP API v2).
//!
//! A blob GET without credentials answers 401 with a `WWW-Authenticate: Bearer realm=…,
//! service=…,scope=…` challenge; the realm hands out an anonymous token. Docker Hub and Amazon
//! ECR Public both work this way (golden tests pin their real challenges and token bodies).
//! Blobs are content-addressed, so every source in the lock is tried in order and the bytes are
//! verified against the layer digest whichever registry served them.

use super::download::{Expected, Fail, Http, download_failed};
use super::{Layer, RegistrySource};
use crate::PropelError;
use crate::digest::Digest;
use serde::Deserialize;
use std::path::Path;

/// A parsed `WWW-Authenticate: Bearer …` challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub realm: String,
    pub service: Option<String>,
    pub scope: Option<String>,
}

/// Parses `Bearer realm="…",service="…",scope="…"` (quoted values; any order).
pub fn parse_bearer_challenge(header: &str) -> Option<Challenge> {
    let rest = header.trim();
    let rest = rest
        .strip_prefix("Bearer ")
        .or_else(|| rest.strip_prefix("bearer "))?;
    let (mut realm, mut service, mut scope) = (None, None, None);
    let mut s = rest.trim();
    while !s.is_empty() {
        let (key, after) = s.split_once('=')?;
        let after = after.strip_prefix('"')?;
        let end = after.find('"')?;
        let value = after[..end].to_owned();
        match key.trim() {
            "realm" => realm = Some(value),
            "service" => service = Some(value),
            "scope" => scope = Some(value),
            _ => {}
        }
        s = after[end + 1..].trim_start_matches([',', ' ']);
    }
    Some(Challenge {
        realm: realm?,
        service,
        scope,
    })
}

/// Minimal query-value encoding (RFC 3986 unreserved characters pass through, plus `:` and `/`,
/// which registries' scopes contain and token servers expect unescaped).
fn encode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~:/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl Challenge {
    pub fn token_url(&self) -> String {
        let mut q = Vec::new();
        if let Some(s) = &self.service {
            q.push(format!("service={}", encode(s)));
        }
        if let Some(s) = &self.scope {
            q.push(format!("scope={}", encode(s)));
        }
        if q.is_empty() {
            return self.realm.clone();
        }
        let sep = if self.realm.contains('?') { '&' } else { '?' };
        format!("{}{sep}{}", self.realm, q.join("&"))
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

/// The bearer token from a token-server response (`token`, or OAuth2's `access_token`).
pub fn parse_token(body: &[u8]) -> Result<String, String> {
    let t: TokenResponse = serde_json::from_slice(body).map_err(|e| format!("token response: {e}"))?;
    t.token
        .or(t.access_token)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "token response has no token".to_owned())
}

pub fn blob_url(src: &RegistrySource, digest: &Digest) -> String {
    format!("{}/v2/{}/blobs/{digest}", src.registry, src.repository)
}

/// A token response, bounded: a token server never needs more than 1 MiB.
fn read_small(r: impl std::io::Read) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut v = Vec::new();
    r.take(1 << 20).read_to_end(&mut v)?;
    Ok(v)
}

/// What one registry did with a blob request.
enum Outcome {
    Fetched(u64),
    /// Unreachable, refused or out of retries: try the next source.
    Unavailable(String),
    /// The bytes were wrong (or the local write failed): stop.
    Fatal(PropelError),
}

impl Outcome {
    fn of(url: &str, r: Result<u64, Fail>, status_note: &str) -> Outcome {
        match r {
            Ok(n) => Outcome::Fetched(n),
            Err(Fail::Fatal(e)) => Outcome::Fatal(e),
            Err(Fail::Status(r)) => Outcome::Unavailable(format!("{url}: HTTP {}{status_note}", r.status)),
            Err(Fail::Exhausted(m)) => Outcome::Unavailable(format!("{url}: {m}")),
        }
    }
}

/// One source: anonymous GET, and on a 401 challenge, token + authenticated GET.
fn try_source(http: &Http, src: &RegistrySource, layer: &Layer, dst: &Path) -> Outcome {
    let url = blob_url(src, &layer.digest);
    let want = Expected {
        sha256: layer.digest.into(),
        size: Some(layer.size),
        mode: 0o644,
    };
    let resp = match http.download(&url, &[], &want, dst) {
        Err(Fail::Status(r)) if r.status == 401 => r,
        r => return Outcome::of(&url, r, ""),
    };
    let Some(challenge) = resp.header("www-authenticate").and_then(parse_bearer_challenge) else {
        return Outcome::Unavailable(format!("{url}: HTTP 401 without a Bearer challenge"));
    };
    let token_url = challenge.token_url();
    let token = http
        .get(&token_url, &[])
        .map_err(|f| match f {
            Fail::Status(r) => format!("HTTP {}", r.status),
            Fail::Exhausted(m) => m,
            Fail::Fatal(e) => e.to_string(),
        })
        .and_then(|r| read_small(r.body).map_err(|e| e.to_string()))
        .and_then(|b| parse_token(&b));
    let token = match token {
        Ok(t) => t,
        Err(e) => return Outcome::Unavailable(format!("{token_url}: {e}")),
    };
    let auth = format!("Bearer {token}");
    Outcome::of(
        &url,
        http.download(&url, &[("Authorization", &auth)], &want, dst),
        " with a token",
    )
}

/// Downloads `layer` into `dst` from the first source that serves it. Wrong bytes fail at once
/// (`download_failed`); a source that is unreachable, refuses, or keeps breaking off falls
/// through to the next one.
pub fn fetch_blob(http: &Http, sources: &[RegistrySource], layer: &Layer, dst: &Path) -> crate::Result<u64> {
    let mut errors = Vec::new();
    for src in sources {
        match try_source(http, src, layer, dst) {
            Outcome::Fetched(n) => return Ok(n),
            Outcome::Fatal(e) => return Err(e),
            Outcome::Unavailable(e) => errors.push(e),
        }
    }
    let first = sources
        .first()
        .map(|s| blob_url(s, &layer.digest))
        .unwrap_or_default();
    Err(download_failed(
        &first,
        format!("no registry served {}: {}", layer.digest, errors.join("; ")),
    ))
}

#[cfg(test)]
mod tests;
