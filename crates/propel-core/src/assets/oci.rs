//! Anonymous OCI registry blob pulls (Docker Registry HTTP API v2).
//!
//! A blob GET without credentials answers 401 with a `WWW-Authenticate: Bearer realm=…,
//! service=…,scope=…` challenge; the realm hands out an anonymous token. Docker Hub and Amazon
//! ECR Public both work this way (golden tests pin their real challenges and token bodies).
//! Blobs are content-addressed, so every source in the lock is tried in order and the bytes are
//! verified against the layer digest whichever registry served them.

use super::RegistrySource;
use super::download::{Fail, Http, download_failed, write_verified};
use crate::digest::{Digest, Sha256Hex};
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

fn read_small(mut r: impl std::io::Read) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut v = Vec::new();
    r.by_ref().take(1 << 20).read_to_end(&mut v)?;
    Ok(v)
}

/// One source: anonymous GET, and on a 401 challenge, token + authenticated GET.
fn try_source(
    http: &Http,
    src: &RegistrySource,
    digest: &Digest,
    dst: &Path,
) -> Result<crate::Result<u64>, String> {
    let url = blob_url(src, digest);
    let expected = Sha256Hex(digest.0);
    let resp = match http.get(&url, &[]) {
        Ok(r) => return Ok(write_verified(r.body, dst, &expected, &url)),
        Err(Fail::Exhausted(m)) => return Err(format!("{url}: {m}")),
        Err(Fail::Status(r)) => r,
    };
    if resp.status != 401 {
        return Err(format!("{url}: HTTP {}", resp.status));
    }
    let challenge = resp
        .header("www-authenticate")
        .and_then(parse_bearer_challenge)
        .ok_or_else(|| format!("{url}: HTTP 401 without a Bearer challenge"))?;
    let token_url = challenge.token_url();
    let token = match http.get(&token_url, &[]) {
        Ok(r) => read_small(r.body)
            .map_err(|e| format!("{token_url}: {e}"))
            .and_then(|b| parse_token(&b).map_err(|e| format!("{token_url}: {e}")))?,
        Err(Fail::Status(r)) => return Err(format!("{token_url}: HTTP {}", r.status)),
        Err(Fail::Exhausted(m)) => return Err(format!("{token_url}: {m}")),
    };
    let auth = format!("Bearer {token}");
    match http.get(&url, &[("Authorization", &auth)]) {
        Ok(r) => Ok(write_verified(r.body, dst, &expected, &url)),
        Err(Fail::Status(r)) => Err(format!("{url}: HTTP {} with a token", r.status)),
        Err(Fail::Exhausted(m)) => Err(format!("{url}: {m}")),
    }
}

/// Downloads blob `digest` into `dst` from the first source that serves it. A digest mismatch
/// fails at once (`download_failed`); unreachable sources fall through to the next one.
pub fn fetch_blob(
    http: &Http,
    sources: &[RegistrySource],
    digest: &Digest,
    dst: &Path,
) -> crate::Result<u64> {
    let mut errors = Vec::new();
    for src in sources {
        match try_source(http, src, digest, dst) {
            Ok(result) => return result,
            Err(e) => errors.push(e),
        }
    }
    let first = sources.first().map(|s| blob_url(s, digest)).unwrap_or_default();
    Err(download_failed(
        &first,
        format!("no registry served {digest}: {}", errors.join("; ")),
    ))
}

#[cfg(test)]
mod tests;
