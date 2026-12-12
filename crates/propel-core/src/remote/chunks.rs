//! [`RemoteChunks`]: a snapshot's memory paged in from an object store (spec §3.1).
//!
//! The index (`mem.index.json`) is local — `pull` fetched it, pinned by `index_sha256` — and
//! each stored 2 MiB page is one Range GET of its zstd frame in `mem.chunks`, checked against
//! the index's sha256 **before** it is decompressed, then kept in the same LRU discipline as the
//! disk tier ([`crate::pagesource::PageCache`]). Omitted (all-zero) pages cost no request.
//!
//! **Bounded retries** ([`FetchPolicy`]): a chunk gets at most `attempts` requests; a frame
//! that fails its sha256 is retried once from the origin, then fails for good; transport errors
//! back off exponentially (`backoff_min` → `backoff_max`). The instance's cumulative fault wait
//! is capped by `stall_budget`. Past any limit the read fails with `remote_fetch_failed` naming
//! the chunk, and the UFFD handler stops: the supervisor kills the VM (`crashed`, or `stopped`
//! for a volume, whose next wake cold-boots).
//!
//! **Concurrency:** the UFFD handler serves one instance's faults on one thread, so demand
//! fetches are serial per instance and share the store's keep-alive pool; nothing prefetches
//! (prefetch ships behind its own gate), so a demand fault never waits behind one.

use super::{ObjectStore, RangeGet, StoreError};
use crate::chunks::ChunkIndex;
use crate::digest::Sha256Hex;
use crate::pagesource::{CHUNK_CACHE_PAGES, ChunkTier, PageCache, PageSource, Telemetry};
use crate::{PropelError, Result};
use propel_proto::api::ChunkStats;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How hard a remote chunk is tried (spec §3.1 defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchPolicy {
    /// Requests per chunk, the first included.
    pub attempts: u32,
    /// Requests per chunk whose frames fail their sha256 (the first, then one from the origin).
    pub corrupt_attempts: u32,
    /// One request's whole budget.
    pub timeout: Duration,
    /// The first retry's backoff, doubled per retry up to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// The instance's cumulative fault wait on the store, retries and backoffs included.
    pub stall_budget: Duration,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        FetchPolicy {
            attempts: 3,
            corrupt_attempts: 2,
            timeout: Duration::from_secs(2),
            backoff_min: Duration::from_millis(50),
            backoff_max: Duration::from_millis(400),
            stall_budget: Duration::from_secs(10),
        }
    }
}

impl FetchPolicy {
    /// The backoff before retry `n` (1-based).
    pub fn backoff(&self, n: u32) -> Duration {
        self.backoff_min
            .saturating_mul(1 << (n.saturating_sub(1)).min(16))
            .min(self.backoff_max)
    }
}

/// A remote `propel.chunks/v1` image as a [`PageSource`].
pub struct RemoteChunks {
    total: u64,
    page_bytes: u64,
    /// `mem.chunks`' key.
    key: String,
    get: Arc<dyn RangeGet>,
    policy: FetchPolicy,
    telemetry: Telemetry,
    inner: Mutex<State>,
}

struct State {
    index: ChunkIndex,
    cache: PageCache,
    zstd: zstd::bulk::Decompressor<'static>,
    /// Fault wait spent on the store so far (the stall budget's meter).
    waited: Duration,
}

impl std::fmt::Debug for RemoteChunks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteChunks")
            .field("key", &self.key)
            .field("total", &self.total)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

fn fetch_failed(message: String, chunk: Option<u64>) -> PropelError {
    PropelError::RemoteFetchFailed { message, chunk }
}

impl RemoteChunks {
    /// Pages `index`'s image in from `key` (`mem.chunks`) through `get`.
    pub fn new(
        index: ChunkIndex,
        key: String,
        get: Arc<dyn RangeGet>,
        policy: FetchPolicy,
    ) -> Result<RemoteChunks> {
        index
            .validate()
            .map_err(|e| fetch_failed(format!("{key}: {e}"), None))?;
        let zstd = zstd::bulk::Decompressor::new().map_err(PropelError::internal)?;
        Ok(RemoteChunks {
            total: index.total_bytes,
            page_bytes: index.page_bytes,
            key,
            get,
            policy,
            telemetry: Telemetry::default(),
            inner: Mutex::new(State {
                index,
                cache: PageCache::new(CHUNK_CACHE_PAGES),
                zstd,
                waited: Duration::ZERO,
            }),
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

/// A lazy restore's page source for snapshot `m` (its remote tier ready), opened **before** the
/// VM is forked so a store that can't serve it fails the spawn or wake with nothing started:
/// the index is read locally (a pull left it there; re-fetched when missing or corrupt) and
/// checked against `index_sha256`, and `mem.chunks` must answer a HEAD with its recorded size.
/// Every failure is `remote_fetch_failed` (no chunk).
pub fn open(
    store: &crate::store::Store,
    m: &crate::manifest::Manifest,
    os: Arc<dyn ObjectStore>,
    policy: FetchPolicy,
) -> Result<RemoteChunks> {
    let tier = crate::eligibility::remote_ready(m)
        .ok_or_else(|| PropelError::Internal(format!("snapshot {} has no ready remote tier", m.id)))?;
    let failed = |why: String| fetch_failed(format!("snapshot {}: {why}", m.id), None);
    let local = store.snapshot_dir(&m.id).join(crate::store::MEM_INDEX);
    let mem = m.artifacts.mem.bytes;
    let index = match super::pull::read_index(&local, tier, mem) {
        Ok(i) => i,
        Err(why) => {
            crate::logln!("propel serve: {}: {why}; fetching the index again", m.id);
            let key = format!("{}/{}", tier.key_prefix, crate::store::MEM_INDEX);
            let raw = with_retries(&policy, || os.get(&key)).map_err(|e| failed(e.to_string()))?;
            crate::fsx::write_atomic(&local, &raw, 0o644)?;
            super::pull::read_index(&local, tier, mem).map_err(failed)?
        }
    };
    let key = format!("{}/{}", tier.key_prefix, crate::store::MEM_CHUNKS);
    match with_retries(&policy, || os.head(&key)) {
        Ok(Some(n)) if n == tier.bytes => {}
        Ok(Some(n)) => {
            return Err(failed(format!(
                "{key} has {n} bytes; the manifest says {}",
                tier.bytes
            )));
        }
        Ok(None) => return Err(failed(format!("{key}: no such object"))),
        Err(e) => return Err(failed(e.to_string())),
    }
    let get: Arc<dyn RangeGet> = os;
    RemoteChunks::new(index, key, get, policy)
}

/// `f` up to the policy's attempts, backing off between retryable failures.
fn with_retries<T>(
    p: &FetchPolicy,
    mut f: impl FnMut() -> std::result::Result<T, StoreError>,
) -> std::result::Result<T, StoreError> {
    let mut n = 0;
    loop {
        n += 1;
        match f() {
            Err(e) if e.retryable() && n < p.attempts => std::thread::sleep(p.backoff(n)),
            r => return r,
        }
    }
}

/// One stored page's frame: where it is in `mem.chunks` and what it must hash to.
#[derive(Debug, Clone, Copy)]
struct Frame {
    idx: u64,
    off: u64,
    len: u64,
    sha256: Sha256Hex,
}

/// Fetches `f` verified, within `p` and what is left of the stall budget (`waited`).
fn fetch(
    f: Frame,
    key: &str,
    get: &dyn RangeGet,
    p: &FetchPolicy,
    tm: &Telemetry,
    waited: &mut Duration,
) -> Result<Vec<u8>> {
    let t0 = Instant::now();
    let mut attempts = 0;
    let mut corrupt = 0;
    let result = loop {
        if *waited + t0.elapsed() >= p.stall_budget {
            break Err(format!(
                "the instance's {} ms fault-wait budget is spent",
                p.stall_budget.as_millis()
            ));
        }
        attempts += 1;
        tm.request();
        let why = match get.get_range(key, f.off, f.len) {
            Ok(b) if b.len() as u64 == f.len && Sha256Hex::of(&b) == f.sha256 => {
                tm.read(f.len);
                break Ok(b);
            }
            Ok(b) => {
                tm.failure();
                corrupt += 1;
                let why = if b.len() as u64 == f.len {
                    format!("sha256 {}, the index says {}", Sha256Hex::of(&b), f.sha256)
                } else {
                    format!("{} bytes, the index says {}", b.len(), f.len)
                };
                if corrupt >= p.corrupt_attempts {
                    break Err(why);
                }
                why
            }
            Err(e) => {
                tm.failure();
                if !e.retryable() {
                    break Err(e.to_string());
                }
                e.to_string()
            }
        };
        if attempts >= p.attempts {
            break Err(why);
        }
        tm.retry();
        std::thread::sleep(p.backoff(attempts));
    };
    let spent = t0.elapsed();
    *waited += spent;
    tm.wait(spent);
    result.map_err(|why| {
        fetch_failed(
            format!(
                "chunk {} ({key} bytes {}+{}): {why} after {attempts} request(s)",
                f.idx, f.off, f.len
            ),
            Some(f.idx),
        )
    })
}

impl PageSource for RemoteChunks {
    fn len(&self) -> u64 {
        self.total
    }

    fn read_at(&self, mut off: u64, dst: &mut [u8]) -> Result<()> {
        crate::pagesource::check_range(self, off, dst.len())?;
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let State {
            index,
            cache,
            zstd,
            waited,
        } = &mut *guard;
        let mut done = 0;
        while done < dst.len() {
            let idx = off / self.page_bytes;
            let at = (off % self.page_bytes) as usize;
            let len = index.page_len(idx) as usize;
            let frame = index.frame(idx).map(|e| Frame {
                idx,
                off: e.off,
                len: e.len,
                sha256: e.sha256,
            });
            let page = cache.get(idx, len, self.page_bytes as usize, |buf| {
                let Some(f) = frame else {
                    buf.fill(0);
                    return Ok(());
                };
                let bytes = fetch(f, &self.key, &*self.get, &self.policy, &self.telemetry, waited)?;
                match zstd.decompress_to_buffer(&bytes, buf) {
                    Ok(n) if n == buf.len() => Ok(()),
                    Ok(n) => Err(fetch_failed(
                        format!(
                            "chunk {idx} ({} bytes {}+{}) decompressed to {n} bytes, expected {}",
                            self.key,
                            f.off,
                            f.len,
                            buf.len()
                        ),
                        Some(idx),
                    )),
                    Err(e) => Err(fetch_failed(
                        format!("chunk {idx} ({} bytes {}+{}): zstd: {e}", self.key, f.off, f.len),
                        Some(idx),
                    )),
                }
            })?;
            let n = (page.len() - at).min(dst.len() - done);
            dst[done..done + n].copy_from_slice(&page[at..at + n]);
            done += n;
            off += n as u64;
        }
        Ok(())
    }

    fn chunk_stats(&self, login: Option<Instant>) -> Option<(ChunkTier, ChunkStats)> {
        Some((ChunkTier::Remote, self.telemetry.stats(login)))
    }
}

#[cfg(test)]
mod tests;
