//! Verified downloads: every byte is hashed on the way to disk, a mismatch is `download_failed`
//! (exit 10) and never retried, and HTTP 429/5xx and transport errors are retried with backoff
//! (a Maven Central 429 killed the only AWS leg of Gate C-follow-up [CF]).
//!
//! The HTTP stack sits behind [`Transport`] so the retry and verification rules are tested with
//! scripted responses; [`UreqTransport`] is the real one (rustls on ring, webpki roots).

use crate::PropelError;
use crate::digest::Sha256Hex;
use sha2::{Digest as _, Sha256};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A response: status, headers (names lowercased), and a streaming body.
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// `GET url` with extra request headers. Redirects are followed by the transport; non-2xx
/// statuses are returned, not raised; only transport failures are `Err`.
pub trait Transport: Send + Sync {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> std::io::Result<HttpResponse>;
}

/// The real transport.
#[derive(Debug, Clone)]
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl Default for UreqTransport {
    fn default() -> Self {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        // ring, not aws-lc-rs: it cross-compiles to static musl with `cargo zigbuild` alone.
        // rustls deprecates it for lacking post-quantum key exchange, which doesn't matter here:
        // every byte is verified against a pinned sha256, so TLS only guards availability.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(10)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .user_agent(format!("propel/{}", crate::VERSION))
            .build()
            .new_agent();
        UreqTransport { agent }
    }
}

impl Transport for UreqTransport {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> std::io::Result<HttpResponse> {
        let mut req = self.agent.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.call().map_err(std::io::Error::other)?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = Box::new(resp.into_body().into_reader());
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// Retry schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Tries per URL.
    pub attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            attempts: 5,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// The wait before try `n + 1` (n ≥ 1): exponential, or the server's `Retry-After` seconds,
    /// capped at `max_delay` either way.
    pub fn delay(&self, n: u32, retry_after: Option<&str>) -> Duration {
        let backoff = self.base_delay.saturating_mul(1 << (n - 1).min(16));
        let d = retry_after
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(backoff);
        d.min(self.max_delay)
    }
}

pub fn retryable_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

/// Retrying GETs over a [`Transport`].
pub struct Http {
    pub transport: Arc<dyn Transport>,
    pub policy: RetryPolicy,
    pub sleep: fn(Duration),
}

impl std::fmt::Debug for Http {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

/// Why a single URL gave up.
#[derive(Debug)]
pub enum Fail {
    /// Not worth retrying anywhere else with the same request (e.g. 401 needs a token first).
    Status(HttpResponse),
    Exhausted(String),
}

impl Http {
    pub fn new(transport: Arc<dyn Transport>) -> Http {
        Http {
            transport,
            policy: RetryPolicy::default(),
            sleep: std::thread::sleep,
        }
    }

    /// GETs `url`, retrying 429/5xx and transport errors. Returns the first non-retryable
    /// response: 2xx as `Ok`, anything else as `Fail::Status`.
    pub fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse, Fail> {
        let mut last = String::new();
        for n in 1..=self.policy.attempts {
            let retry_after = match self.transport.get(url, headers) {
                Ok(r) if (200..300).contains(&r.status) => return Ok(r),
                Ok(r) if retryable_status(r.status) => {
                    last = format!("HTTP {}", r.status);
                    r.header("retry-after").map(str::to_owned)
                }
                Ok(r) => return Err(Fail::Status(r)),
                Err(e) => {
                    last = e.to_string();
                    None
                }
            };
            if n < self.policy.attempts {
                (self.sleep)(self.policy.delay(n, retry_after.as_deref()));
            }
        }
        Err(Fail::Exhausted(format!(
            "{last} after {} attempts",
            self.policy.attempts
        )))
    }
}

pub fn download_failed(url: &str, message: impl Into<String>) -> PropelError {
    PropelError::DownloadFailed {
        url: url.to_owned(),
        message: message.into(),
    }
}

/// Streams `body` into `dst` (via `dst.partial`, renamed only once the sha256 matches).
/// Returns the byte count. A mismatch deletes the partial file and is `download_failed`.
pub fn write_verified(
    mut body: impl Read,
    dst: &Path,
    expected: &Sha256Hex,
    url: &str,
) -> crate::Result<u64> {
    let partial = dst.with_extension("partial");
    let io = |e: std::io::Error| PropelError::Internal(format!("write {}: {e}", partial.display()));
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let mut f = std::fs::File::create(&partial).map_err(io)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = std::fs::remove_file(&partial);
                return Err(download_failed(url, format!("reading the body: {e}")));
            }
        };
        h.update(&buf[..n]);
        f.write_all(&buf[..n]).map_err(io)?;
        total += n as u64;
    }
    f.sync_all().map_err(io)?;
    drop(f);
    let got = Sha256Hex(h.finalize().into());
    if got != *expected {
        let _ = std::fs::remove_file(&partial);
        return Err(download_failed(
            url,
            format!(
                "sha256 mismatch: expected {expected}, got {got} ({total} bytes); the file was discarded"
            ),
        ));
    }
    std::fs::rename(&partial, dst).map_err(io)?;
    Ok(total)
}

/// Hashes a file.
pub fn sha256_file(path: &Path) -> std::io::Result<Sha256Hex> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match f.read(&mut buf)? {
            0 => break,
            n => h.update(&buf[..n]),
        }
    }
    Ok(Sha256Hex(h.finalize().into()))
}

/// Downloads `url` into `dst`, verified. Any non-2xx left after retries is `download_failed`.
pub fn fetch_verified(
    http: &Http,
    url: &str,
    headers: &[(&str, &str)],
    expected: &Sha256Hex,
    dst: &Path,
) -> crate::Result<u64> {
    match http.get(url, headers) {
        Ok(r) => write_verified(r.body, dst, expected, url),
        Err(Fail::Status(r)) => Err(download_failed(url, format!("HTTP {}", r.status))),
        Err(Fail::Exhausted(m)) => Err(download_failed(url, m)),
    }
}

#[cfg(test)]
pub(crate) mod tests;
