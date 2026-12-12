//! The native userfaultfd handler (spec §6.3, `uffd-4k` backing): Firecracker restores the guest
//! into anonymous 4 KiB memory registered with userfaultfd, and Propel serves every missing page
//! from the snapshot's [`PageSource`](crate::pagesource::PageSource) with `UFFDIO_COPY` (or
//! `UFFDIO_ZEROPAGE` for an all-zero block). No Python, no helper process: direct ioctls.
//!
//! **Handshake (Firecracker v1.18, `src/vmm/src/persist.rs` `send_uffd_handshake`).** Propel
//! binds `<instance>/uffd.sock` before `PUT /snapshot/load {"mem_backend": {"backend_type":
//! "Uffd", "backend_path": "uffd.sock"}}`. Firecracker connects and sends, in one `sendmsg`, the
//! JSON array of [`Region`]s with the userfaultfd as one `SCM_RIGHTS` descriptor, then keeps the
//! connection open (it never closes it). The uffd was created `O_NONBLOCK | O_CLOEXEC` with
//! `UFFD_FEATURE_EVENT_REMOVE`, every region registered in MISSING mode.
//!
//! **Faults.** A fault is served as the aligned [`BLOCK`] (64 KiB, the granularity proven in
//! [CF]) around it, clipped to its region. The kernel's answers: a full copy wakes the range; a
//! partial one (a page in the block already present) returns the bytes done, and the rest is
//! resumed page by page, skipping (and waking) present pages; `EAGAIN` with nothing done means
//! the address space is changing (a pending `UFFD_EVENT_REMOVE`), so the fault is retried after
//! the queue is drained; `ESRCH` means Firecracker's memory is gone (the VM exited).
//!
//! **Lifecycle.** One thread per instance; [`linux::UffdServer`] stops and joins it on drop (a
//! pipe wakes its `poll`), closing the uffd and the socket. A fatal error is recorded for the
//! instance's supervisor, which kills the VM rather than leaving a frozen guest.

use crate::{PropelError, Result};
use serde::Deserialize;

/// The fault-service granularity: one aligned 64 KiB block per fault [CF].
pub const BLOCK: u64 = 64 << 10;
/// The socket Firecracker connects to, relative to its working directory (the instance dir).
pub const SOCKET: &str = "uffd.sock";
/// Latency samples kept for the percentiles (a 2 GiB guest has 32 Ki blocks).
pub const MAX_SAMPLES: usize = 1 << 16;

/// One guest memory region as Firecracker describes it (`GuestRegionUffdMapping`): the contents
/// of `size` bytes at `offset` in the memory file belong at `base_host_virt_addr` in
/// Firecracker's address space. Its deprecated `page_size_kib` (a misnamed duplicate of
/// `page_size`) and any later field are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Region {
    pub base_host_virt_addr: u64,
    pub size: u64,
    pub offset: u64,
    pub page_size: u64,
}

impl Region {
    pub fn end(&self) -> u64 {
        self.base_host_virt_addr + self.size
    }

    pub fn contains(&self, addr: u64) -> bool {
        addr >= self.base_host_virt_addr && addr < self.end()
    }

    /// The block to serve for a fault at `addr`: `(dst, len, src_offset)`, the aligned
    /// `block` around it clipped to the region (`block` is a multiple of the page size).
    pub fn block_for(&self, addr: u64, block: u64) -> (u64, u64, u64) {
        let start = (addr & !(block - 1)).max(self.base_host_virt_addr);
        let end = ((addr & !(block - 1)) + block).min(self.end());
        (
            start,
            end - start,
            self.offset + (start - self.base_host_virt_addr),
        )
    }

    /// The page holding `addr`.
    pub fn page_of(&self, addr: u64) -> u64 {
        addr & !(self.page_size - 1)
    }
}

fn bad(msg: impl std::fmt::Display) -> PropelError {
    PropelError::restore_failed(format!("Firecracker's UFFD handshake: {msg}"))
}

/// Parses and checks the handshake's region list against a memory image of `source_len` bytes.
/// `Ok(None)` when `bytes` is a valid prefix that needs more data.
pub fn parse_regions(bytes: &[u8], source_len: u64) -> Result<Option<Vec<Region>>> {
    let regions: Vec<Region> = match serde_json::from_slice(bytes) {
        Ok(r) => r,
        Err(e) if e.is_eof() => return Ok(None),
        Err(e) => return Err(bad(format!("{e} in {:?}", String::from_utf8_lossy(bytes)))),
    };
    if regions.is_empty() {
        return Err(bad("no memory regions"));
    }
    for r in &regions {
        if !r.page_size.is_power_of_two() || r.page_size < 4096 {
            return Err(bad(format!(
                "page size {} is not a power of two ≥ 4096",
                r.page_size
            )));
        }
        if r.size == 0 || r.size % r.page_size != 0 || r.base_host_virt_addr % r.page_size != 0 {
            return Err(bad(format!("region {r:?} is not page-aligned")));
        }
        if r.base_host_virt_addr.checked_add(r.size).is_none()
            || r.offset.checked_add(r.size).is_none_or(|end| end > source_len)
        {
            return Err(bad(format!(
                "region {r:?} reaches beyond the {source_len}-byte memory image"
            )));
        }
    }
    Ok(Some(regions))
}

/// The block size for regions of `page_size`: [`BLOCK`], or the page when pages are larger.
pub fn block_size(page_size: u64) -> u64 {
    BLOCK.max(page_size)
}

/// The `_IOC` encoding shared by x86_64 and aarch64 (asm-generic): dir, size, type 0xAA, nr.
const fn ioc(dir: u64, nr: u64, size: u64) -> u64 {
    (dir << 30) | (size << 16) | (0xAA << 8) | nr
}
const IOC_READ: u64 = 2;
const IOC_RW: u64 = 3;
/// `struct uffdio_api` (24 bytes).
pub const UFFDIO_API: u64 = ioc(IOC_RW, 0x3F, 24);
/// `struct uffdio_register` (32 bytes). Firecracker registers; the tests stand in for it.
#[cfg(test)]
pub const UFFDIO_REGISTER: u64 = ioc(IOC_RW, 0x00, 32);
/// `struct uffdio_range` (16 bytes).
pub const UFFDIO_UNREGISTER: u64 = ioc(IOC_READ, 0x01, 16);
pub const UFFDIO_WAKE: u64 = ioc(IOC_READ, 0x02, 16);
/// `struct uffdio_copy` (40 bytes).
pub const UFFDIO_COPY: u64 = ioc(IOC_RW, 0x03, 40);
/// `struct uffdio_zeropage` (32 bytes).
pub const UFFDIO_ZEROPAGE: u64 = ioc(IOC_RW, 0x04, 32);
pub const UFFD_API: u64 = 0xAA;
#[cfg(test)]
pub const UFFD_FEATURE_EVENT_REMOVE: u64 = 1 << 3;
#[cfg(test)]
pub const UFFDIO_REGISTER_MODE_MISSING: u64 = 1;
#[cfg(test)]
pub const UFFD_USER_MODE_ONLY: i32 = 1;
/// `sizeof(struct uffd_msg)`.
pub const MSG_BYTES: usize = 32;
const EVENT_PAGEFAULT: u8 = 0x12;
const EVENT_REMOVE: u8 = 0x15;

/// A `struct uffd_msg`, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Pagefault {
        addr: u64,
        flags: u64,
    },
    Remove {
        start: u64,
        end: u64,
    },
    /// An event the handler never asked for (fork, remap, unmap): counted and ignored.
    Other(u8),
}

/// Decodes one 32-byte `uffd_msg` (native endianness: it came from this kernel).
pub fn decode(m: &[u8; MSG_BYTES]) -> Event {
    let u = |at: usize| u64::from_ne_bytes(m[at..at + 8].try_into().expect("8 bytes"));
    // event (u8), 7 reserved bytes, then the 24-byte union.
    match m[0] {
        EVENT_PAGEFAULT => Event::Pagefault {
            addr: u(16),
            flags: u(8),
        },
        EVENT_REMOVE => Event::Remove {
            start: u(8),
            end: u(16),
        },
        other => Event::Other(other),
    }
}

/// `s` with its page source's chunk-tier counters (`disk` or `remote`) filled in.
pub fn with_chunks(
    mut s: propel_proto::api::UffdStats,
    c: Option<(crate::pagesource::ChunkTier, propel_proto::api::ChunkStats)>,
) -> propel_proto::api::UffdStats {
    match c {
        Some((crate::pagesource::ChunkTier::Disk, c)) => s.disk = Some(c),
        Some((crate::pagesource::ChunkTier::Remote, c)) => s.remote = Some(c),
        None => {}
    }
    s
}

/// p50 and p99 of latency samples (microseconds).
pub fn percentiles(mut s: Vec<u32>) -> (Option<f64>, Option<f64>) {
    if s.is_empty() {
        return (None, None);
    }
    s.sort_unstable();
    let at = |q: f64| f64::from(s[((s.len() - 1) as f64 * q).round() as usize]);
    (Some(at(0.50)), Some(at(0.99)))
}

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact message `send_uffd_handshake` builds in Firecracker v1.18 (serde_json of
    /// `Vec<GuestRegionUffdMapping>`, field order as declared, the deprecated duplicate included):
    /// one 2 GiB region of 4 KiB pages.
    const V1_18_HANDSHAKE: &str = r#"[{"base_host_virt_addr":140028090105856,"size":2147483648,"offset":0,"page_size":4096,"page_size_kib":4096}]"#;

    #[test]
    fn chunk_stats_land_under_their_tier() {
        use crate::pagesource::ChunkTier;
        use propel_proto::api::{ChunkStats, UffdStats};
        let c = ChunkStats {
            bytes_total: 7,
            ..ChunkStats::default()
        };
        let s = with_chunks(UffdStats::default(), Some((ChunkTier::Disk, c.clone())));
        assert_eq!((s.disk.as_ref(), s.remote.as_ref()), (Some(&c), None));
        let s = with_chunks(UffdStats::default(), Some((ChunkTier::Remote, c.clone())));
        assert_eq!((s.disk.as_ref(), s.remote.as_ref()), (None, Some(&c)));
        assert_eq!(with_chunks(UffdStats::default(), None), UffdStats::default());
    }

    #[test]
    fn parses_firecracker_1_18_handshake_shape() {
        let r = parse_regions(V1_18_HANDSHAKE.as_bytes(), 2 << 30)
            .unwrap()
            .unwrap();
        assert_eq!(
            r,
            [Region {
                base_host_virt_addr: 140_028_090_105_856,
                size: 2 << 30,
                offset: 0,
                page_size: 4096,
            }]
        );
        // A prefix asks for more; the full message is the only accepted shape.
        let half = &V1_18_HANDSHAKE.as_bytes()[..40];
        assert_eq!(parse_regions(half, 2 << 30).unwrap(), None);
        // Two regions (an x86 guest above the 32-bit gap), back to back in the file.
        let two = r#"[{"base_host_virt_addr":4096,"size":8192,"offset":0,"page_size":4096},
                      {"base_host_virt_addr":1048576,"size":4096,"offset":8192,"page_size":4096,"later":1}]"#;
        assert_eq!(parse_regions(two.as_bytes(), 12288).unwrap().unwrap().len(), 2);
    }

    #[test]
    fn rejects_handshakes_that_dont_fit_the_image() {
        let e = |s: &str, len: u64| parse_regions(s.as_bytes(), len).unwrap_err().to_string();
        let r = |base: u64, size: u64, off: u64, ps: u64| {
            format!(r#"[{{"base_host_virt_addr":{base},"size":{size},"offset":{off},"page_size":{ps}}}]"#)
        };
        assert!(e("[]", 1).contains("no memory regions"));
        assert!(e("{\"x\":1}", 1).contains("handshake"));
        assert!(e(&r(4096, 4096, 0, 4096), 4095).contains("beyond"));
        assert!(e(&r(4096, 4096, u64::MAX, 4096), 1 << 40).contains("beyond"));
        assert!(e(&r(4096, 4096, 0, 3000), 1 << 20).contains("power of two"));
        assert!(e(&r(4096, 4096, 0, 2048), 1 << 20).contains("power of two"));
        assert!(e(&r(4097, 4096, 0, 4096), 1 << 20).contains("page-aligned"));
        assert!(e(&r(4096, 0, 0, 4096), 1 << 20).contains("page-aligned"));
        assert!(e(&r(4096, 6000, 0, 4096), 1 << 20).contains("page-aligned"));
        assert!(e(&r(u64::MAX - 4095, 8192, 0, 4096), 1 << 20).contains("beyond"));
        let err = parse_regions(b"[]", 1).unwrap_err();
        assert_eq!(err.code(), propel_proto::ErrorCode::RestoreFailed);
    }

    #[test]
    fn blocks_are_aligned_and_clipped_to_their_region() {
        let r = Region {
            base_host_virt_addr: 0x1_0000 + 0x3000,
            size: 0x2_0000,
            offset: 0x5000,
            page_size: 4096,
        };
        assert!(r.contains(r.base_host_virt_addr) && !r.contains(r.end()));
        // A fault in the first, partial block: clipped at the region's start.
        assert_eq!(r.block_for(0x1_3100, BLOCK), (0x1_3000, 0xD000, 0x5000));
        // A whole block in the middle.
        assert_eq!(
            r.block_for(0x2_4444, BLOCK),
            (0x2_0000, 0x1_0000, 0x5000 + 0xD000)
        );
        // The last block, clipped at the region's end (0x33000).
        assert_eq!(
            r.block_for(0x3_2FFF, BLOCK),
            (0x3_0000, 0x3000, 0x5000 + 0x1_D000)
        );
        assert_eq!(r.page_of(0x2_4444), 0x2_4000);
        assert_eq!(block_size(4096), BLOCK);
        assert_eq!(block_size(2 << 20), 2 << 20);
    }

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        // linux/userfaultfd.h, as `printf("%#lx", UFFDIO_*)` prints them on x86_64 and arm64.
        assert_eq!(UFFDIO_API, 0xc018_aa3f);
        assert_eq!(UFFDIO_REGISTER, 0xc020_aa00);
        assert_eq!(UFFDIO_UNREGISTER, 0x8010_aa01);
        assert_eq!(UFFDIO_WAKE, 0x8010_aa02);
        assert_eq!(UFFDIO_COPY, 0xc028_aa03);
        assert_eq!(UFFDIO_ZEROPAGE, 0xc020_aa04);
    }

    #[test]
    fn decodes_uffd_msgs() {
        let mut m = [0u8; MSG_BYTES];
        m[0] = 0x12;
        m[8..16].copy_from_slice(&1u64.to_ne_bytes());
        m[16..24].copy_from_slice(&0xdead_b000u64.to_ne_bytes());
        assert_eq!(
            decode(&m),
            Event::Pagefault {
                addr: 0xdead_b000,
                flags: 1
            }
        );
        m[0] = 0x15;
        assert_eq!(
            decode(&m),
            Event::Remove {
                start: 1,
                end: 0xdead_b000
            }
        );
        m[0] = 0x13;
        assert_eq!(decode(&m), Event::Other(0x13));
    }

    #[test]
    fn latency_percentiles() {
        assert_eq!(percentiles(vec![]), (None, None));
        assert_eq!(percentiles(vec![7]), (Some(7.0), Some(7.0)));
        let v: Vec<u32> = (1..=100).rev().collect();
        assert_eq!(percentiles(v), (Some(51.0), Some(99.0)));
    }
}
