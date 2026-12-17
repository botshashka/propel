//! The resolver's blob downloads: queued while the recipe is resolved, then fetched at once by a
//! bounded pool of [`THREADS`] (the server jar, a Paperclip's vanilla jar and every plugin side
//! by side), each verified exactly as one at a time would be. Which blob ends up where never
//! depends on the order they finish in, so `propel.lock` stays the same.
//!
//! A Paperclip's vanilla jar is named inside the Paperclip (`META-INF/download-context`), which
//! used to serialize the two biggest downloads. [`Ranged`] reads that one entry through HTTP
//! Range requests (the zip's end, then the entry), so the vanilla jar is queued beside its
//! Paperclip; once both are in, the context is read again from the verified jar and must match.
//! A server that ignores `Range` answers with the whole jar, which is then simply kept.

use super::Resolver;
use crate::assets::download::{Fail, Http, VerifyError, download_failed};
use crate::digest::Sha256Hex;
use crate::jar::DownloadContext;
use crate::store::Check;
use crate::{PropelError, Result};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Downloads at once.
pub const THREADS: usize = 4;

/// One queued download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetch {
    pub url: String,
    pub check: Check,
}

/// The downloads a resolve queued.
#[derive(Debug, Default)]
pub struct Fetches {
    pub jobs: Vec<Fetch>,
    /// Blobs this resolve takes from the network: the queued ones and those fetched at once.
    pub downloads: u32,
}

impl Fetches {
    /// Queues `url` unless its blob (`check.sha256`) is in the store or already queued.
    pub fn want(&mut self, store: &crate::store::Store, url: &str, check: Check) {
        let sha = check.sha256.expect("a wanted blob has its sha256");
        if store.blob(&sha).is_file() || self.jobs.iter().any(|j| j.check.sha256 == Some(sha)) {
            return;
        }
        self.add(url, check);
    }

    /// Queues `url`, whose sha256 isn't known yet (pinned on first resolve); its index, for
    /// [`Resolver::fetch_all`]'s result.
    pub fn add(&mut self, url: &str, check: Check) -> usize {
        self.downloads += 1;
        self.jobs.push(Fetch {
            url: url.to_owned(),
            check,
        });
        self.jobs.len() - 1
    }
}

impl Resolver<'_> {
    /// Downloads every queued blob, [`THREADS`] at a time; each one's sha256, in queue order.
    /// The first failure (in queue order) is the error, and no job starts after one failed.
    pub(super) fn fetch_all(
        &self,
        jobs: &[Fetch],
        progress: &mut dyn FnMut(String),
    ) -> Result<Vec<Sha256Hex>> {
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let results: Mutex<Vec<Option<Result<Sha256Hex>>>> =
            Mutex::new((0..jobs.len()).map(|_| None).collect());
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::scope(|s| {
            for _ in 0..THREADS.min(jobs.len()) {
                let tx = tx.clone();
                let (next, failed, results) = (&next, &failed, &results);
                s.spawn(move || {
                    loop {
                        if failed.load(Ordering::SeqCst) {
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        let Some(j) = jobs.get(i) else { break };
                        let _ = tx.send(format!("downloading {}", j.url));
                        let r = self.fetch(&j.url, &j.check);
                        if r.is_err() {
                            failed.store(true, Ordering::SeqCst);
                        }
                        results.lock().unwrap()[i] = Some(r);
                    }
                });
            }
            drop(tx);
            for m in rx {
                progress(m);
            }
        });
        let mut out = Vec::with_capacity(jobs.len());
        for (i, r) in results.into_inner().unwrap().into_iter().enumerate() {
            match r {
                Some(r) => out.push(r?),
                // Never started: an earlier job failed, and its error comes first.
                None => unreachable!("job {i} never ran, yet no earlier job failed"),
            }
        }
        Ok(out)
    }

    /// One verified download into the blob store.
    pub(super) fn fetch(&self, url: &str, check: &Check) -> Result<Sha256Hex> {
        match self
            .http
            .download_with(url, &[], |body| self.store.ingest(body, check))
        {
            Ok((sha, _)) => Ok(sha),
            Err(Fail::Status(r)) => Err(download_failed(url, format!("HTTP {}", r.status))),
            Err(Fail::Exhausted(m)) => Err(download_failed(url, m)),
            Err(Fail::Fatal(e)) => Err(e),
        }
    }

    /// The download context of the Paperclip at `url` (verified as `check` once whole), without
    /// downloading it: `Peeked::Ranges` when the server served the ranges, `Peeked::Whole` when
    /// it sent the whole jar instead (now in the store), `None` when neither worked (the caller
    /// downloads it first, as before).
    pub(super) fn peek_context(&self, url: &str, check: &Check) -> Result<Option<Peeked>> {
        let r = match self.http.get(url, &[("range", &format!("bytes=-{TAIL}"))]) {
            Ok(r) => r,
            Err(Fail::Fatal(e)) => return Err(e),
            Err(_) => return Ok(None),
        };
        if r.status == 200 {
            return match self.store.ingest(r.body, check) {
                Ok(_) => Ok(Some(Peeked::Whole)),
                Err(VerifyError::Mismatch(m)) => Err(download_failed(url, m)),
                Err(VerifyError::Local(e)) => Err(e),
                Err(VerifyError::Read(_)) => Ok(None),
            };
        }
        let Some(file) = Ranged::from_tail(self.http, url, r, check.size) else {
            return Ok(None);
        };
        let ctx = crate::jar::Jar::open(file).and_then(crate::jar::download_context_in);
        Ok(match ctx {
            // Unverified bytes: only a Mojang URL is fetched on their word before the jar is in.
            Ok(Some(c)) if mojang_download(&c.url) => Some(Peeked::Ranges(c)),
            // Not a Paperclip, unreadable by ranges, or a vanilla jar from anywhere else: the
            // whole (verified) jar decides.
            Ok(_) | Err(_) => None,
        })
    }
}

/// Whether `url` is one of Mojang's download hosts, where a Paperclip's vanilla jar lives.
pub fn mojang_download(url: &str) -> bool {
    ["https://piston-data.mojang.com/", "https://launcher.mojang.com/"]
        .iter()
        .any(|h| url.starts_with(h))
}

/// What [`Resolver::peek_context`] learned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Peeked {
    /// The context, read from ranges of the remote jar (checked against the whole jar later).
    Ranges(DownloadContext),
    /// The server sent the whole jar: it is in the store, verified.
    Whole,
}

/// The first range read: the zip's end record and, in a Paperclip, its whole central directory.
const TAIL: u64 = 128 << 10;
/// The least a later range fetches.
const BLOCK: u64 = 64 << 10;
/// Range requests one peek may make after the first.
const MAX_FETCHES: u32 = 4;

/// A remote file read through HTTP Range requests: what it has fetched, fetching more (at least
/// [`BLOCK`] at a time, at most [`MAX_FETCHES`] times) when a read leaves it.
#[derive(Debug)]
pub struct Ranged<'a> {
    http: &'a Http,
    url: &'a str,
    len: u64,
    pos: u64,
    have: Vec<(u64, Vec<u8>)>,
    fetches: u32,
}

/// `bytes <first>-<last>/<len>`.
pub fn content_range(v: &str) -> Option<(u64, u64, u64)> {
    let (range, len) = v.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let (a, b, len) = (a.parse().ok()?, b.parse().ok()?, len.parse().ok()?);
    (a <= b && b < len).then_some((a, b, len))
}

/// The bytes of a 206 for `first..=last`, when its `Content-Range` says so, the range is at most
/// `max` bytes (what was asked for: a server never makes the daemon buffer more) and its body has
/// them.
fn partial(
    r: crate::assets::download::HttpResponse,
    len: Option<u64>,
    max: u64,
) -> Option<(u64, u64, Vec<u8>)> {
    if r.status != 206 {
        return None;
    }
    let (a, b, total) = content_range(r.header("content-range")?)?;
    if len.is_some_and(|l| l != total) {
        return None;
    }
    let want = b - a + 1;
    if want > max {
        return None;
    }
    let mut body = Vec::new();
    r.body.take(want + 1).read_to_end(&mut body).ok()?;
    (body.len() as u64 == want).then_some((a, total, body))
}

impl<'a> Ranged<'a> {
    /// From the answer to the first (suffix) range request; `None` unless it is a usable 206 of a
    /// file of length `len` (when known).
    pub fn from_tail(
        http: &'a Http,
        url: &'a str,
        r: crate::assets::download::HttpResponse,
        len: Option<u64>,
    ) -> Option<Ranged<'a>> {
        let (a, total, body) = partial(r, len, TAIL)?;
        // A suffix range ends at the end of the file.
        if a + body.len() as u64 != total {
            return None;
        }
        Some(Ranged {
            http,
            url,
            len: total,
            pos: 0,
            have: vec![(a, body)],
            fetches: 0,
        })
    }

    fn fetch(&mut self, at: u64) -> std::io::Result<()> {
        let err = |m: String| std::io::Error::other(m);
        if self.fetches == MAX_FETCHES {
            return Err(err(format!("more than {MAX_FETCHES} range reads")));
        }
        self.fetches += 1;
        let end = at.saturating_add(BLOCK).min(self.len) - 1;
        let range = format!("bytes={at}-{end}");
        let r = self
            .http
            .get(self.url, &[("range", &range)])
            .map_err(|_| err(format!("{range} failed")))?;
        match partial(r, Some(self.len), end - at + 1) {
            Some((a, _, body)) if a == at => {
                self.have.push((a, body));
                Ok(())
            }
            _ => Err(err(format!("{range}: not a partial answer for it"))),
        }
    }
}

impl Read for Ranged<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let pos = self.pos;
        let hit = |have: &[(u64, Vec<u8>)]| {
            have.iter()
                .position(|(a, b)| pos >= *a && pos < a + b.len() as u64)
        };
        let i = match hit(&self.have) {
            Some(i) => i,
            None => {
                self.fetch(pos)?;
                self.have.len() - 1
            }
        };
        let (a, b) = &self.have[i];
        let from = usize::try_from(pos - a).expect("in a fetched block");
        let n = buf.len().min(b.len() - from);
        buf[..n].copy_from_slice(&b[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Ranged<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = p.ok_or_else(|| std::io::Error::other("a seek out of range"))?;
        Ok(self.pos)
    }
}

/// The context `peeked` must match once the whole jar is in: a context read through ranges is a
/// hint until the jar it came from is verified.
pub fn confirm(
    peeked: &DownloadContext,
    whole: Option<&DownloadContext>,
    url: &str,
) -> std::result::Result<(), PropelError> {
    if whole == Some(peeked) {
        return Ok(());
    }
    Err(download_failed(
        url,
        format!(
            "the verified jar's {} differs from what its ranges said ({} {})",
            crate::jar::DOWNLOAD_CONTEXT,
            peeked.sha256,
            peeked.url
        ),
    ))
}

#[cfg(test)]
mod tests;
