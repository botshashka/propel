use super::*;
use std::io::Cursor;

const P: u64 = 4096;

/// Deterministic pseudo-random bytes (xorshift), compressible-ish like real guest memory.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if i % 3 == 0 { 0 } else { x as u8 }
        })
        .collect()
}

/// pages: 0 data, 1 zero, 2 data, 3 zero, 4 data (short tail when `tail` > 0).
fn image(tail: usize) -> Vec<u8> {
    let p = P as usize;
    let mut v = Vec::new();
    v.extend(noise(p, 1));
    v.extend(vec![0u8; p]);
    v.extend(noise(p, 2));
    v.extend(vec![0u8; p]);
    v.extend(noise(if tail > 0 { tail } else { p }, 3));
    v
}

fn pack(img: &[u8], page: u64) -> (ChunkIndex, Vec<u8>) {
    let mut out = Vec::new();
    let ix = write_chunks(Cursor::new(img), page, &mut out).unwrap();
    (ix, out)
}

fn unpack(ix: &ChunkIndex, body: &[u8]) -> Result<Vec<u8>, ChunkError> {
    let mut r = ChunkReader::new(ix.clone(), Cursor::new(body))?;
    let mut out = Vec::new();
    let n = r.restore_to(&mut out)?;
    assert_eq!(n as usize, out.len());
    Ok(out)
}

#[test]
fn round_trips_and_omits_zero_pages() {
    let img = image(0);
    let (ix, body) = pack(&img, P);
    assert_eq!(ix.format, "propel.chunks/v1");
    assert_eq!(ix.compression, "zstd-1");
    assert_eq!(ix.total_bytes, img.len() as u64);
    assert_eq!(ix.page_count(), 5);
    assert_eq!(ix.pages.iter().map(|e| e.idx).collect::<Vec<_>>(), [0, 2, 4]);
    assert_eq!(ix.stored_bytes(), body.len() as u64);
    assert_eq!(ix.nonzero_bytes(), 3 * P);
    assert!(body.len() < img.len(), "compressed");
    assert_eq!(unpack(&ix, &body).unwrap(), img);
}

#[test]
fn short_tail_page_round_trips() {
    let img = image(1000);
    let (ix, body) = pack(&img, P);
    assert_eq!(ix.page_count(), 5);
    assert_eq!(ix.page_len(4), 1000);
    assert_eq!(ix.nonzero_bytes(), 2 * P + 1000);
    assert_eq!(unpack(&ix, &body).unwrap(), img);

    // A trailing short zero page is omitted too.
    let mut z = noise(P as usize, 9);
    z.extend(vec![0u8; 10]);
    let (ix, body) = pack(&z, P);
    assert_eq!((ix.page_count(), ix.pages.len()), (2, 1));
    assert_eq!(unpack(&ix, &body).unwrap(), z);
}

#[test]
fn empty_and_all_zero_images() {
    let (ix, body) = pack(&[], P);
    assert_eq!(
        (ix.total_bytes, ix.page_count(), ix.pages.len(), body.len()),
        (0, 0, 0, 0)
    );
    assert_eq!(unpack(&ix, &body).unwrap(), Vec::<u8>::new());

    let zeros = vec![0u8; 3 * P as usize];
    let (ix, body) = pack(&zeros, P);
    assert!(ix.pages.is_empty() && body.is_empty());
    assert_eq!(unpack(&ix, &body).unwrap(), zeros);
}

#[test]
fn default_2mib_pages_round_trip() {
    let mut img = vec![0u8; 3 * DEFAULT_PAGE_BYTES as usize];
    img[DEFAULT_PAGE_BYTES as usize + 7] = 0xaa;
    let (ix, body) = pack(&img, DEFAULT_PAGE_BYTES);
    assert_eq!(ix.pages.len(), 1);
    assert_eq!(ix.pages[0].idx, 1);
    assert_eq!(unpack(&ix, &body).unwrap(), img);
}

#[test]
fn random_access_reads_single_pages() {
    let img = image(0);
    let (ix, body) = pack(&img, P);
    let mut r = ChunkReader::new(ix, Cursor::new(body)).unwrap();
    let mut buf = vec![0xffu8; P as usize];
    assert!(!r.read_page(1, &mut buf).unwrap(), "zero page");
    assert!(buf.iter().all(|&b| b == 0));
    assert!(r.read_page(2, &mut buf).unwrap());
    assert_eq!(buf, &img[2 * P as usize..3 * P as usize]);
    assert!(matches!(r.read_page(5, &mut buf), Err(ChunkError::OutOfRange(5))));
    assert!(matches!(
        r.read_page(0, &mut buf[..10]),
        Err(ChunkError::InvalidIndex(_))
    ));
    assert_eq!(r.index().pages.len(), 3);
}

#[test]
fn flipped_byte_is_detected_and_names_the_chunk() {
    let (ix, mut body) = pack(&image(0), P);
    let target = &ix.pages[1]; // page idx 2
    body[(target.off + target.len / 2) as usize] ^= 0x01;
    let e = unpack(&ix, &body).unwrap_err();
    assert!(matches!(e, ChunkError::Corrupt { idx: 2, .. }), "{e}");
    let pe = e.into_propel();
    assert_eq!(pe.code(), propel_proto::ErrorCode::RestoreFailed);
    let want = format!("chunk 2 (mem.chunks offset {}) is corrupt: sha256", target.off);
    assert!(pe.to_string().contains(&want), "{pe}");
}

#[test]
fn truncated_body_is_detected() {
    let (ix, body) = pack(&image(0), P);
    let e = unpack(&ix, &body[..body.len() - 3]).unwrap_err();
    let last = ix.pages.last().unwrap();
    let want = format!("chunk 4 (mem.chunks offset {}) is corrupt: truncated", last.off);
    assert!(e.to_string().contains(&want), "{e}");
}

#[test]
fn tampered_index_digest_is_detected() {
    let (mut ix, body) = pack(&image(0), P);
    ix.pages[0].sha256 = Sha256Hex([0; 32]);
    let e = unpack(&ix, &body).unwrap_err();
    assert!(matches!(e, ChunkError::Corrupt { idx: 0, .. }));
}

#[test]
fn valid_frame_of_the_wrong_size_is_detected() {
    // A well-formed, correctly hashed zstd frame that decompresses to the wrong length.
    for len in [10usize, 2 * P as usize] {
        let z = zstd::bulk::compress(&vec![7u8; len], 1).unwrap();
        let ix = ChunkIndex {
            format: FORMAT.into(),
            compression: COMPRESSION.into(),
            page_bytes: P,
            total_bytes: P,
            pages: vec![ChunkEntry {
                idx: 0,
                off: 0,
                len: z.len() as u64,
                sha256: Sha256Hex::of(&z),
            }],
        };
        let e = unpack(&ix, &z).unwrap_err();
        assert!(matches!(e, ChunkError::Corrupt { idx: 0, .. }), "{len}: {e}");
    }
    // Garbage that hashes correctly but isn't zstd.
    let junk = b"not a zstd frame".to_vec();
    let ix = ChunkIndex {
        format: FORMAT.into(),
        compression: COMPRESSION.into(),
        page_bytes: P,
        total_bytes: P,
        pages: vec![ChunkEntry {
            idx: 0,
            off: 0,
            len: junk.len() as u64,
            sha256: Sha256Hex::of(&junk),
        }],
    };
    assert!(unpack(&ix, &junk).unwrap_err().to_string().contains("zstd"));
}

#[test]
fn index_json_round_trips_canonically() {
    let (ix, _) = pack(&image(0), P);
    let json = ix.to_json();
    assert!(json.starts_with(b"{\"compression\":\"zstd-1\",\"format\":\"propel.chunks/v1\""));
    assert_eq!(ChunkIndex::from_json(&json).unwrap(), ix);
    assert_eq!(ix.sha256(), Sha256Hex::of(&json));
    assert!(ChunkIndex::from_json(b"{}").is_err());
    let mut v: serde_json::Value = serde_json::from_slice(&json).unwrap();
    v["extra"] = serde_json::json!(1);
    assert!(
        ChunkIndex::from_json(&serde_json::to_vec(&v).unwrap()).is_err(),
        "strict"
    );
}

#[test]
fn structurally_invalid_indexes_are_rejected() {
    let (good, body) = pack(&image(0), P);
    type Mutation = (fn(&mut ChunkIndex), &'static str);
    let mutations: Vec<Mutation> = vec![
        (|ix| ix.format = "propel.chunks/v2".into(), "format"),
        (|ix| ix.compression = "zstd-3".into(), "compression"),
        (|ix| ix.page_bytes = 0, "page_bytes"),
        (|ix| ix.page_bytes = 1000, "page_bytes"),
        (|ix| ix.page_bytes = MAX_PAGE_BYTES + 4096, "page_bytes"),
        (
            |ix| ix.pages[2].len = max_frame_len(P) + 1,
            "above the zstd bound",
        ),
        (
            |ix| {
                let (a, b) = (ix.pages[0].idx, ix.pages[1].idx);
                (ix.pages[0].idx, ix.pages[1].idx) = (b, a);
            },
            "out of order",
        ),
        (|ix| ix.pages[1].idx = 0, "out of order or duplicated"),
        (|ix| ix.pages[2].idx = 9, "beyond"),
        (|ix| ix.pages[1].off += 1, "at offset"),
        (|ix| ix.pages[0].len = 0, "zero length"),
        (
            |ix| ix.total_bytes = crate::jcs::MAX_SAFE_INTEGER + 1,
            "exceeds 2^53",
        ),
    ];
    for (mutate, needle) in mutations {
        let mut ix = good.clone();
        mutate(&mut ix);
        let e = ChunkReader::new(ix, Cursor::new(&body)).unwrap_err();
        assert!(
            matches!(e, ChunkError::InvalidIndex(_)) && e.to_string().contains(needle),
            "{needle}: {e}"
        );
    }
    assert!(write_chunks(Cursor::new(&[1u8]), 100, Vec::new()).is_err());
    assert!(write_chunks(Cursor::new(&[1u8]), MAX_PAGE_BYTES * 2, Vec::new()).is_err());
    assert!(max_frame_len(P) > P, "incompressible pages still fit");
}

#[test]
fn io_errors_propagate() {
    struct Failing;
    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("disk gone"))
        }
    }
    struct Interrupted(bool);
    impl Read for Interrupted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if std::mem::replace(&mut self.0, false) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            buf[0] = 1;
            Ok(1)
        }
    }
    let e = write_chunks(Failing, P, Vec::new()).unwrap_err();
    assert!(e.to_string().contains("disk gone"));
    // EINTR is retried; the 1-byte reads then fill exactly one page.
    let ix = write_chunks(std::io::Read::take(Interrupted(true), P), P, Vec::new()).unwrap();
    assert_eq!((ix.total_bytes, ix.pages.len()), (P, 1));
}

#[test]
fn the_compression_name_records_the_level_used() {
    assert_eq!(COMPRESSION, format!("zstd-{ZSTD_LEVEL}"));
}

#[test]
fn verify_frames_checks_every_chunk_without_decompressing() {
    let (ix, mut body) = pack(&image(100), P);
    let mut r = ChunkReader::new(ix.clone(), Cursor::new(body.clone())).unwrap();
    assert_eq!(r.verify_frames().unwrap(), 3);
    let target = &ix.pages[2];
    body[target.off as usize] ^= 0xFF;
    let mut r = ChunkReader::new(ix.clone(), Cursor::new(body)).unwrap();
    let e = r.verify_frames().unwrap_err();
    assert!(matches!(e, ChunkError::Corrupt { idx: 4, .. }), "{e}");
}

#[test]
fn zero_detection_and_fill() {
    assert!(is_zero(&[]));
    assert!(is_zero(&[0u8; 37]));
    for i in [0, 8, 36] {
        let mut v = [0u8; 37];
        v[i] = 1;
        assert!(!is_zero(&v), "{i}");
        // An unaligned start sees it too (unless it was cut off).
        assert_eq!(is_zero(&v[1..]), i == 0, "{i}");
    }
    let mut buf = [0u8; 10];
    assert_eq!(fill(&mut Cursor::new(b"abc"), &mut buf).unwrap(), 3);
}

fn file_of(d: &std::path::Path, name: &str, bytes: &[u8]) -> std::fs::File {
    let p = d.join(name);
    std::fs::write(&p, bytes).unwrap();
    std::fs::File::open(p).unwrap()
}

#[test]
fn parallel_compression_writes_exactly_what_the_streaming_one_does() {
    let d = tempfile::tempdir().unwrap();
    // Many pages (so workers run ahead and wait), zero pages between, short and zero tails.
    let mut big = Vec::new();
    for i in 0..61u64 {
        if i % 4 == 1 {
            big.extend(vec![0u8; P as usize]);
        } else {
            big.extend(noise(P as usize, i + 7));
        }
    }
    let mut zero_tail = image(0);
    zero_tail.extend(vec![0u8; 100]);
    for (n, img) in [
        image(0),
        image(100),
        big,
        zero_tail,
        Vec::new(),
        vec![0u8; 3 * P as usize],
    ]
    .into_iter()
    .enumerate()
    {
        let (want_ix, want_body) = pack(&img, P);
        let f = file_of(d.path(), &format!("img{n}"), &img);
        for threads in [1, 2, 4, 16] {
            let mut body = Vec::new();
            let ix = write_chunks_parallel(&f, P, threads, &mut body, &|| Ok(())).unwrap();
            assert_eq!(ix, want_ix, "image {n}, {threads} thread(s)");
            assert!(
                body == want_body,
                "image {n}, {threads} thread(s): the bytes differ"
            );
            assert_eq!(unpack(&ix, &body).unwrap(), img);
        }
    }
    assert!(write_chunks_parallel(&file_of(d.path(), "x", b"x"), 4095, 4, Vec::new(), &|| Ok(())).is_err());
}

#[test]
fn a_parallel_compression_stops_at_the_first_error() {
    let d = tempfile::tempdir().unwrap();
    let img: Vec<u8> = (0..40u64).flat_map(|i| noise(P as usize, i + 1)).collect();
    let f = file_of(d.path(), "img", &img);
    // `between` refusing (a cancel): the run ends with its error, whatever was claimed.
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let e = write_chunks_parallel(&f, P, 4, Vec::new(), &|| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 5 {
            Err(io::Error::other("cancelled"))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert!(calls.into_inner() < 40, "it stopped early");
    // A writer that fails: the error is returned and the workers stop.
    struct Full;
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("disk full"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let e = write_chunks_parallel(&f, P, 4, Full, &|| Ok(())).unwrap_err();
    assert!(e.to_string().contains("disk full"), "{e}");
    assert!(threads_for(4, 0) == 1 && threads_for(4, 2) <= 2 && threads_for(0, 9) == 1);
}

#[test]
fn a_frame_decoder_reads_pages_by_position_and_checks_them() {
    let d = tempfile::tempdir().unwrap();
    let img = image(100);
    let (ix, body) = pack(&img, P);
    let f = file_of(d.path(), "chunks", &body);
    let mut dec = FrameDecoder::new().unwrap();
    assert!(format!("{dec:?}").contains("FrameDecoder"));
    // Out of order, from one decoder.
    for pos in [2, 0, 1] {
        let e = &ix.pages[pos];
        let len = ix.page_len(e.idx) as usize;
        let mut out = vec![0u8; len];
        dec.decode(&ix, pos, &f, &mut out).unwrap();
        let start = (e.idx * P) as usize;
        assert!(out == img[start..start + len]);
    }
    let mut wrong = vec![0u8; 3];
    assert!(
        dec.decode(&ix, 0, &f, &mut wrong)
            .unwrap_err()
            .to_string()
            .contains("buffer is 3 bytes")
    );
    // A flipped byte names its chunk; a truncated file too.
    let mut bad = body.clone();
    bad[ix.pages[1].off as usize] ^= 0xff;
    let f = file_of(d.path(), "bad", &bad);
    let mut out = vec![0u8; P as usize];
    let e = dec.decode(&ix, 1, &f, &mut out).unwrap_err();
    assert!(matches!(e, ChunkError::Corrupt { idx: 2, .. }), "{e}");
    let f = file_of(d.path(), "short", &body[..body.len() - 1]);
    let e = dec.decode(&ix, 2, &f, &mut [0u8; 100]).unwrap_err();
    assert!(e.to_string().contains("truncated"), "{e}");
    // A frame whose sha256 matches but that decodes to the wrong size.
    let mut z = zstd::bulk::compress(&[7u8; 10], 1).unwrap();
    let mut short_ix = ix.clone();
    short_ix.pages = vec![ChunkEntry {
        idx: 0,
        off: 0,
        len: z.len() as u64,
        sha256: Sha256Hex::of(&z),
    }];
    let f = file_of(d.path(), "small", &z);
    let e = dec
        .decode(&short_ix, 0, &f, &mut vec![0u8; P as usize])
        .unwrap_err();
    assert!(e.to_string().contains("decompressed to 10"), "{e}");
    // Garbage that hashes right: zstd refuses it.
    z.fill(0x55);
    short_ix.pages[0].sha256 = Sha256Hex::of(&z);
    let f = file_of(d.path(), "garbage", &z);
    let e = dec
        .decode(&short_ix, 0, &f, &mut vec![0u8; P as usize])
        .unwrap_err();
    assert!(e.to_string().contains("zstd"), "{e}");
}
