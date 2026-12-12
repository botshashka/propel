//! Where a restore's guest memory comes from (spec §6.3): the native UFFD handler reads every
//! page it serves through a [`PageSource`], so the backing store is interchangeable behind it.
//!
//! - [`MappedFile`] (v0.1): the snapshot's hot file (tmpfs or hugetlbfs), mapped read-only, so a
//!   fault is one `UFFDIO_COPY` straight out of the mapping.
//! - [`ChunkSource`]: the disk tier (`propel.chunks/v1`: per-2 MiB zstd-1 frames, zero pages
//!   omitted, per-chunk sha256) read in place. It is the v0.2 `LocalCompressedChunks` seam, and
//!   `RemoteChunks` (object storage, Range GETs over the same format) plugs in next to it without
//!   touching the handler.

use crate::chunks::{ChunkIndex, ChunkReader};
use crate::{PropelError, Result};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A guest memory image, read at byte offsets.
pub trait PageSource: Send + Sync + std::fmt::Debug {
    /// The image's length in bytes.
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `dst` with the bytes at `off..off + dst.len()`, which must lie within [`Self::len`].
    fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()>;

    /// The bytes at `off..off + len` without a copy, when the source lives in memory.
    fn mapped(&self, _off: u64, _len: usize) -> Option<&[u8]> {
        None
    }
}

fn out_of_range(what: &dyn std::fmt::Debug, off: u64, len: usize, total: u64) -> PropelError {
    PropelError::restore_failed(format!(
        "{what:?}: read of {len} bytes at {off} is beyond the {total}-byte memory image"
    ))
}

fn check_range(src: &dyn PageSource, off: u64, len: usize) -> Result<()> {
    match off.checked_add(len as u64) {
        Some(end) if end <= src.len() => Ok(()),
        _ => Err(out_of_range(src, off, len, src.len())),
    }
}

/// A whole file mapped read-only (`MAP_SHARED`: the hot file's own pages, never a copy).
#[derive(Debug)]
pub struct MappedFile {
    path: PathBuf,
    ptr: *const u8,
    len: u64,
}

// SAFETY: the mapping is read-only and lives as long as `self`; nothing writes through it.
unsafe impl Send for MappedFile {}
// SAFETY: as above — shared reads of immutable memory.
unsafe impl Sync for MappedFile {}

impl MappedFile {
    pub fn open(path: &Path) -> Result<MappedFile> {
        use std::os::fd::AsRawFd;
        let f = std::fs::File::open(path).map_err(|e| PropelError::io("open", path, e))?;
        let len = f.metadata().map_err(|e| PropelError::io("read", path, e))?.len();
        let ptr = if len == 0 {
            std::ptr::null()
        } else {
            // SAFETY: a fresh read-only shared mapping of the whole file we just opened.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len as usize,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(PropelError::io("map", path, std::io::Error::last_os_error()));
            }
            p.cast::<u8>().cast_const()
        };
        Ok(MappedFile {
            path: path.to_path_buf(),
            ptr,
            len,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn slice(&self) -> &[u8] {
        if self.ptr.is_null() {
            return &[];
        }
        // SAFETY: `ptr` maps `len` readable bytes for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: unmapping exactly what `open` mapped.
            unsafe { libc::munmap(self.ptr.cast_mut().cast(), self.len as usize) };
        }
    }
}

impl PageSource for MappedFile {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()> {
        let src = self
            .mapped(off, dst.len())
            .ok_or_else(|| out_of_range(self, off, dst.len(), self.len))?;
        dst.copy_from_slice(src);
        Ok(())
    }

    fn mapped(&self, off: u64, len: usize) -> Option<&[u8]> {
        let end = off.checked_add(len as u64).filter(|&e| e <= self.len)?;
        Some(&self.slice()[off as usize..end as usize])
    }
}

/// Decompressed pages a [`ChunkSource`] keeps (32 MiB of 2 MiB pages). A restoring guest faults
/// in 64 KiB blocks from a few pages at a time: with one page cached, faults alternating between
/// two pages decompressed each again and again (~4800 decodes for ~130 pages, ~8 s to SLP).
pub const CHUNK_CACHE_PAGES: usize = 16;

/// The disk tier read in place: each stored 2 MiB page is verified (sha256) and decompressed
/// once, then served from an LRU of [`CHUNK_CACHE_PAGES`] pages; omitted pages read as zeros.
pub struct ChunkSource<R> {
    total: u64,
    page_bytes: u64,
    inner: Mutex<ChunkState<R>>,
}

struct ChunkState<R> {
    reader: ChunkReader<R>,
    /// `(page index, its bytes)`, the most recently used last.
    pages: Vec<(u64, Vec<u8>)>,
    /// Pages verified and decompressed so far.
    decoded: u64,
}

impl<R: Read + Seek> ChunkState<R> {
    /// Page `idx`'s bytes, decoded unless cached; evicts the least recently used page.
    fn page(&mut self, idx: u64, page_bytes: u64) -> Result<&[u8]> {
        let len = self.reader.index().page_len(idx) as usize;
        if let Some(i) = self.pages.iter().position(|(p, _)| *p == idx) {
            let hit = self.pages.remove(i);
            self.pages.push(hit);
        } else {
            let mut buf = if self.pages.len() >= CHUNK_CACHE_PAGES {
                self.pages.remove(0).1
            } else {
                vec![0; page_bytes as usize]
            };
            self.reader
                .read_page(idx, &mut buf[..len])
                .map_err(|e| e.into_propel())?;
            self.decoded += 1;
            self.pages.push((idx, buf));
        }
        let (_, buf) = self.pages.last().expect("just pushed");
        Ok(&buf[..len])
    }
}

impl<R> std::fmt::Debug for ChunkSource<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkSource")
            .field("total", &self.total)
            .field("page_bytes", &self.page_bytes)
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek> ChunkSource<R> {
    pub fn new(index: ChunkIndex, src: R) -> Result<ChunkSource<R>> {
        let (total, page_bytes) = (index.total_bytes, index.page_bytes);
        let reader = ChunkReader::new(index, src).map_err(|e| e.into_propel())?;
        Ok(ChunkSource {
            total,
            page_bytes,
            inner: Mutex::new(ChunkState {
                reader,
                pages: Vec::with_capacity(CHUNK_CACHE_PAGES),
                decoded: 0,
            }),
        })
    }

    /// Pages verified and decompressed so far (each cache miss).
    pub fn decoded(&self) -> u64 {
        self.inner.lock().expect("chunk source lock").decoded
    }
}

impl ChunkSource<std::io::BufReader<std::fs::File>> {
    /// A snapshot's disk tier: `mem.index.json` + `mem.chunks` in `dir`.
    pub fn open(dir: &Path) -> Result<Self> {
        let idx_path = dir.join(crate::store::MEM_INDEX);
        let raw = std::fs::read(&idx_path).map_err(|e| PropelError::io("read", &idx_path, e))?;
        let index = ChunkIndex::from_json(&raw).map_err(|e| e.into_propel())?;
        let path = dir.join(crate::store::MEM_CHUNKS);
        let f = std::fs::File::open(&path).map_err(|e| PropelError::io("open", &path, e))?;
        ChunkSource::new(index, std::io::BufReader::new(f))
    }
}

impl<R: Read + Seek + Send> PageSource for ChunkSource<R> {
    fn len(&self) -> u64 {
        self.total
    }

    fn read_at(&self, mut off: u64, dst: &mut [u8]) -> Result<()> {
        check_range(self, off, dst.len())?;
        let mut st = self.inner.lock().expect("chunk source lock");
        let mut done = 0;
        while done < dst.len() {
            let idx = off / self.page_bytes;
            let at = (off % self.page_bytes) as usize;
            let page = st.page(idx, self.page_bytes)?;
            let n = (page.len() - at).min(dst.len() - done);
            dst[done..done + n].copy_from_slice(&page[at..at + n]);
            done += n;
            off += n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Vec<u8> {
        // Two 4 KiB "pages" of data around a zero one, and a short tail.
        let mut v = vec![0u8; 3 * 4096 + 100];
        for (i, b) in v.iter_mut().enumerate().take(4096) {
            *b = (i % 251) as u8;
        }
        v[2 * 4096 + 7] = 9;
        v[3 * 4096 + 99] = 3;
        v
    }

    fn chunked(v: &[u8], page: u64) -> ChunkSource<std::io::Cursor<Vec<u8>>> {
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(v, page, &mut out).unwrap();
        ChunkSource::new(index, std::io::Cursor::new(out)).unwrap()
    }

    #[test]
    fn a_mapped_file_reads_and_lends_its_bytes() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        let v = image();
        std::fs::write(&p, &v).unwrap();
        let m = MappedFile::open(&p).unwrap();
        assert_eq!(
            (m.len(), m.is_empty(), m.path()),
            (v.len() as u64, false, p.as_path())
        );
        let mut buf = vec![0u8; 5000];
        m.read_at(4000, &mut buf).unwrap();
        assert_eq!(buf, v[4000..9000]);
        assert_eq!(m.mapped(8192, 4096).unwrap(), &v[8192..12288]);
        assert!(m.mapped(v.len() as u64 - 1, 2).is_none());
        assert!(m.mapped(u64::MAX, 2).is_none(), "no overflow");
        let e = m.read_at(v.len() as u64, &mut [0u8; 1]).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RestoreFailed);
        assert!(e.to_string().contains("beyond"), "{e}");
        // Empty files map to nothing.
        std::fs::write(&p, b"").unwrap();
        let empty = MappedFile::open(&p).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.mapped(0, 0), Some(&[][..]));
        assert!(MappedFile::open(&d.path().join("missing")).is_err());
    }

    #[test]
    fn the_disk_tier_reads_like_the_image_it_came_from() {
        let v = image();
        let src = chunked(&v, 4096);
        assert_eq!(src.len(), v.len() as u64);
        assert!(src.mapped(0, 1).is_none(), "nothing to lend");
        // Every alignment, across stored pages, the omitted zero page and the short tail.
        for (off, len) in [
            (0, 4096),
            (100, 5000),
            (4096, 4096),
            (8000, 4196),
            (12288, 100),
            (0, v.len()),
        ] {
            let mut buf = vec![0xAAu8; len];
            src.read_at(off as u64, &mut buf).unwrap();
            assert_eq!(buf, v[off..off + len], "{off}+{len}");
        }
        assert!(src.read_at(v.len() as u64 - 1, &mut [0u8; 2]).is_err());
        assert!(src.read_at(u64::MAX, &mut [0u8; 1]).is_err());
        assert!(format!("{src:?}").contains("page_bytes: 4096"));
    }

    #[test]
    fn interleaved_faults_decode_each_page_once_until_it_is_evicted() {
        let pages = CHUNK_CACHE_PAGES + 1;
        let v: Vec<u8> = (0..pages * 4096).map(|i| (i / 4096 + 1) as u8).collect();
        let src = chunked(&v, 4096);
        let mut buf = [0u8; 1024];
        // Two pages, block by block, alternating: 2 decodes, not 8.
        for block in 0..4 {
            for page in [0u64, 1] {
                src.read_at(page * 4096 + block * 1024, &mut buf).unwrap();
                assert_eq!(buf, [page as u8 + 1; 1024]);
            }
        }
        assert_eq!(src.decoded(), 2);
        // Filling the cache evicts the least recently used page (0) only.
        for page in 2..pages as u64 {
            src.read_at(page * 4096, &mut buf).unwrap();
        }
        assert_eq!(src.decoded(), pages as u64);
        src.read_at(4096, &mut buf).unwrap();
        assert_eq!(src.decoded(), pages as u64, "page 1 is still cached");
        src.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, [1; 1024]);
        assert_eq!(src.decoded(), pages as u64 + 1, "page 0 was evicted");
    }

    #[test]
    fn a_corrupt_chunk_fails_the_read_naming_it() {
        let v = image();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&v[..], 4096, &mut out).unwrap();
        let n = out.len();
        out[n / 2] ^= 0xFF;
        let src = ChunkSource::new(index, std::io::Cursor::new(out)).unwrap();
        let mut buf = vec![0u8; v.len()];
        let e = src.read_at(0, &mut buf).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RestoreFailed);
        assert!(e.to_string().contains("is corrupt"), "{e}");
    }

    #[test]
    fn a_snapshot_dir_opens_as_a_chunk_source() {
        let d = tempfile::tempdir().unwrap();
        let v = image();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&v[..], 4096, &mut out).unwrap();
        std::fs::write(d.path().join(crate::store::MEM_CHUNKS), out).unwrap();
        std::fs::write(d.path().join(crate::store::MEM_INDEX), index.to_json()).unwrap();
        let src = ChunkSource::open(d.path()).unwrap();
        let mut buf = vec![0u8; v.len()];
        src.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, v);
        std::fs::write(d.path().join(crate::store::MEM_INDEX), b"{}").unwrap();
        assert!(ChunkSource::open(d.path()).is_err());
        assert!(ChunkSource::open(&d.path().join("none")).is_err());
    }
}
