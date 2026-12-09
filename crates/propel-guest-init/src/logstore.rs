//! The Paper log: the JVM's stdout+stderr, appended to `/run/paper.out` with monotonic byte
//! offsets (spec §4.2 step 6).
//!
//! Only complete lines reach the file, so every offset the store hands out (`end`, `next`) is a
//! line boundary: `console` can return "the offset before my write" and the host streams from
//! exactly there. A line longer than [`MAX_LINE`] is split. At `rotate_at` bytes the file is
//! renamed to `paper.out.1` (replacing the previous one) and a new one starts at the same
//! offset, so offsets never go backwards and at most two segments exist.

use propel_proto::control::LogLine;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Spec §4.2: rotate at 64 MiB.
pub const ROTATE_AT: u64 = 64 << 20;
/// A line is split once it reaches this many bytes without a newline.
pub const MAX_LINE: usize = 64 << 10;
/// `logs.max_bytes` is clamped into this range: one maximal line always fits, and a reply stays
/// well under the control frame limit even when every byte needs JSON escaping.
pub const MIN_READ: u64 = MAX_LINE as u64 + 1;
pub const MAX_READ: u64 = 128 << 10;

#[derive(Debug)]
struct Segment {
    path: PathBuf,
    base: u64,
    len: u64,
}

#[derive(Debug)]
struct Inner {
    path: PathBuf,
    rotate_at: u64,
    cur: Segment,
    file: File,
    prev: Option<Segment>,
    partial: Vec<u8>,
    closed: bool,
}

#[derive(Debug)]
pub struct LogStore {
    inner: Mutex<Inner>,
    cond: Condvar,
}

fn rotated(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".1");
    PathBuf::from(s)
}

impl Inner {
    fn end(&self) -> u64 {
        self.cur.base + self.cur.len
    }

    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        if self.cur.len >= self.rotate_at {
            let old = rotated(&self.path);
            std::fs::rename(&self.path, &old)?;
            self.file = File::create(&self.path)?;
            let base = self.end();
            self.prev = Some(Segment {
                path: old,
                base: self.cur.base,
                len: self.cur.len,
            });
            self.cur = Segment {
                path: self.path.clone(),
                base,
                len: 0,
            };
        }
        // One write per line: a reader never sees half of one.
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line);
        buf.push(b'\n');
        self.file.write_all(&buf)?;
        self.cur.len += buf.len() as u64;
        Ok(())
    }

    fn segment_for(&self, from: u64) -> &Segment {
        match &self.prev {
            Some(p) if from < self.cur.base => p,
            _ => &self.cur,
        }
    }

    fn earliest(&self) -> u64 {
        self.prev.as_ref().map_or(self.cur.base, |p| p.base)
    }
}

impl LogStore {
    /// Creates (truncating) the log at `path`.
    pub fn create(path: &Path, rotate_at: u64) -> io::Result<LogStore> {
        let file = File::create(path)?;
        let _ = std::fs::remove_file(rotated(path));
        Ok(LogStore {
            inner: Mutex::new(Inner {
                path: path.to_path_buf(),
                rotate_at: rotate_at.max(1),
                cur: Segment {
                    path: path.to_path_buf(),
                    base: 0,
                    len: 0,
                },
                file,
                prev: None,
                partial: Vec::new(),
                closed: false,
            }),
            cond: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock aborts (panic=abort in the guest profile); in tests the
        // data is still consistent line-wise, so keep serving.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Appends raw output; complete lines are written, the remainder is held back.
    pub fn append(&self, bytes: &[u8]) -> io::Result<()> {
        let mut g = self.lock();
        let mut rest = bytes;
        let mut wrote = false;
        let mut result = Ok(());
        while !rest.is_empty() {
            let room = MAX_LINE - g.partial.len();
            match rest.iter().take(room).position(|&b| b == b'\n') {
                Some(i) => {
                    let mut line = std::mem::take(&mut g.partial);
                    line.extend_from_slice(&rest[..i]);
                    rest = &rest[i + 1..];
                    result = result.and(g.write_line(&line));
                    wrote = true;
                }
                None if rest.len() >= room => {
                    let mut line = std::mem::take(&mut g.partial);
                    line.extend_from_slice(&rest[..room]);
                    rest = &rest[room..];
                    result = result.and(g.write_line(&line));
                    wrote = true;
                }
                None => {
                    g.partial.extend_from_slice(rest);
                    rest = &[];
                }
            }
        }
        drop(g);
        if wrote {
            self.cond.notify_all();
        }
        result
    }

    /// Appends one whole line (init's own messages).
    pub fn line(&self, text: &str) -> io::Result<()> {
        let mut s = text.replace('\n', " ");
        s.push('\n');
        self.append(s.as_bytes())
    }

    /// The writer is gone (the JVM's pipe hit EOF): flush the partial line and wake followers.
    pub fn close(&self) {
        let mut g = self.lock();
        if !g.partial.is_empty() {
            let line = std::mem::take(&mut g.partial);
            let _ = g.write_line(&line);
        }
        g.closed = true;
        drop(g);
        self.cond.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// The offset one past the last complete line.
    pub fn end(&self) -> u64 {
        self.lock().end()
    }

    /// Complete lines from `from`, at most `max_bytes` (clamped to `MIN_READ..=MAX_READ`) of
    /// them. An offset before the oldest kept segment starts there; one past the end reads
    /// nothing. `next` is where the following read continues.
    pub fn read(&self, from: u64, max_bytes: u64) -> io::Result<(Vec<LogLine>, u64)> {
        let g = self.lock();
        let from = from.clamp(g.earliest(), g.end());
        let seg = g.segment_for(from);
        let avail = seg.base + seg.len - from;
        let want = avail.min(max_bytes.clamp(MIN_READ, MAX_READ));
        let mut buf = vec![0u8; want as usize];
        let mut f = File::open(&seg.path)?;
        f.seek(SeekFrom::Start(from - seg.base))?;
        f.read_exact(&mut buf)?;
        let mut lines = Vec::new();
        let mut off = 0usize;
        while let Some(i) = buf[off..].iter().position(|&b| b == b'\n') {
            let raw = &buf[off..off + i];
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            lines.push(LogLine {
                offset: from + off as u64,
                text: String::from_utf8_lossy(raw).into_owned(),
            });
            off += i + 1;
        }
        let mut next = from + off as u64;
        // The previous segment is exhausted: continue seamlessly in the current one.
        if next == seg.base + seg.len && seg.base != g.cur.base {
            next = g.cur.base;
        }
        Ok((lines, next))
    }

    /// Waits until a line past `offset` exists or the store is closed; `true` if either holds.
    pub fn wait_beyond(&self, offset: u64, timeout: Duration) -> bool {
        let g = self.lock();
        let (g, _) = self
            .cond
            .wait_timeout_while(g, timeout, |i| i.end() <= offset && !i.closed)
            .unwrap_or_else(|e| e.into_inner());
        g.end() > offset || g.closed
    }
}

/// Copies `src` into `store` until EOF, then closes the store.
pub fn pump(mut src: impl Read, store: &LogStore) {
    let mut buf = vec![0u8; 16 << 10];
    loop {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = store.append(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    store.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn store(rotate: u64) -> (tempfile::TempDir, LogStore) {
        let d = tempfile::tempdir().unwrap();
        let s = LogStore::create(&d.path().join("paper.out"), rotate).unwrap();
        (d, s)
    }

    fn texts(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn only_complete_lines_are_visible_and_offsets_are_line_starts() {
        let (d, s) = store(ROTATE_AT);
        s.append(b"[INFO] one\n[INFO] tw").unwrap();
        assert_eq!(s.end(), 11);
        let (l, next) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["[INFO] one"]);
        assert_eq!((l[0].offset, next), (0, 11));
        s.append(b"o\r\nthree\n").unwrap();
        let (l, next) = s.read(11, u64::MAX).unwrap();
        assert_eq!(texts(&l), ["[INFO] two", "three"]);
        assert_eq!(l[1].offset, 23);
        assert_eq!(next, s.end());
        assert_eq!(
            std::fs::read_to_string(d.path().join("paper.out")).unwrap(),
            "[INFO] one\n[INFO] two\r\nthree\n"
        );
        // Past the end reads nothing and points at the end.
        assert_eq!(s.read(10_000, 0).unwrap(), (vec![], s.end()));
    }

    #[test]
    fn reads_are_bounded_by_max_bytes_but_always_fit_one_line() {
        let (_d, s) = store(ROTATE_AT);
        let long = "x".repeat(MAX_LINE - 1);
        s.line(&long).unwrap();
        s.line("after").unwrap();
        let (l, next) = s.read(0, 1).unwrap();
        assert_eq!(l.len(), 1, "the clamp lets one maximal line through");
        assert_eq!(l[0].text.len(), MAX_LINE - 1);
        assert_eq!(next, MAX_LINE as u64);
        let (l, _) = s.read(next, 1).unwrap();
        assert_eq!(texts(&l), ["after"]);
    }

    #[test]
    fn overlong_lines_are_split_and_close_flushes_the_tail() {
        let (_d, s) = store(ROTATE_AT);
        let mut big = vec![b'a'; MAX_LINE + 10];
        big.extend_from_slice(b"\npartial");
        s.append(&big).unwrap();
        let (l, _) = s.read(0, MAX_READ).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].text.len(), MAX_LINE);
        assert_eq!(l[1].text, "a".repeat(10));
        assert!(!s.is_closed());
        s.close();
        assert!(s.is_closed());
        let (l, _) = s.read(l[1].offset, MAX_READ).unwrap();
        assert_eq!(texts(&l), ["a".repeat(10).as_str(), "partial"]);
        // Split across appends: the held-back partial counts toward the limit.
        let (_d2, s2) = store(ROTATE_AT);
        s2.append(&vec![b'b'; MAX_LINE - 1]).unwrap();
        s2.append(b"bc\n").unwrap();
        let (l, _) = s2.read(0, MAX_READ).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].text.len(), MAX_LINE);
        assert_eq!(l[1].text, "c");
    }

    #[test]
    fn line_flattens_newlines_and_invalid_utf8_is_replaced() {
        let (_d, s) = store(ROTATE_AT);
        s.line("init: a\nb").unwrap();
        s.append(b"\xff\xfe ok\n").unwrap();
        let (l, _) = s.read(0, 0).unwrap();
        assert_eq!(l[0].text, "init: a b");
        assert_eq!(l[1].text, "\u{fffd}\u{fffd} ok");
    }

    #[test]
    fn rotation_keeps_offsets_monotonic_and_reads_span_segments() {
        let (d, s) = store(10);
        s.append(b"0123456789\n").unwrap(); // 11 bytes: the next line rotates
        s.append(b"abc\n").unwrap();
        assert!(d.path().join("paper.out.1").exists());
        assert_eq!(
            std::fs::read_to_string(d.path().join("paper.out")).unwrap(),
            "abc\n"
        );
        let (l, next) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["0123456789"]);
        assert_eq!(next, 11, "the old segment's end continues in the new one");
        let (l, next) = s.read(next, 0).unwrap();
        assert_eq!((texts(&l), l[0].offset, next), (vec!["abc"], 11, 15));
        // A third segment drops the first: reads before it start at the oldest kept line.
        s.append(b"0123456789\n").unwrap();
        s.append(b"z\n").unwrap();
        let (l, _) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["abc", "0123456789"]);
        assert_eq!(l[0].offset, 11);
    }

    #[test]
    fn rotation_failure_is_reported() {
        let (d, s) = store(1);
        s.append(b"a\n").unwrap();
        std::fs::remove_dir_all(d.path()).unwrap();
        assert!(s.append(b"b\n").is_err());
    }

    #[test]
    fn wait_beyond_wakes_on_new_lines_and_on_close() {
        let (_d, s) = store(ROTATE_AT);
        let s = Arc::new(s);
        assert!(!s.wait_beyond(0, Duration::from_millis(10)));
        let w = {
            let s = s.clone();
            std::thread::spawn(move || s.wait_beyond(0, Duration::from_secs(10)))
        };
        std::thread::sleep(Duration::from_millis(20));
        s.append(b"x").unwrap(); // a partial line wakes nobody
        std::thread::sleep(Duration::from_millis(20));
        assert!(!w.is_finished());
        s.append(b"\n").unwrap();
        assert!(w.join().unwrap());
        let end = s.end();
        let w = {
            let s = s.clone();
            std::thread::spawn(move || s.wait_beyond(end, Duration::from_secs(10)))
        };
        std::thread::sleep(Duration::from_millis(20));
        s.close();
        assert!(w.join().unwrap());
    }

    #[test]
    fn pump_copies_until_eof_and_closes() {
        let (_d, s) = store(ROTATE_AT);
        pump(&b"hello\nworld"[..], &s);
        assert!(s.is_closed());
        let (l, _) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["hello", "world"]);

        struct Flaky(u8);
        impl Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => {
                        buf[..3].copy_from_slice(b"ok\n");
                        Ok(3)
                    }
                    _ => Err(io::ErrorKind::BrokenPipe.into()),
                }
            }
        }
        let (_d, s) = store(ROTATE_AT);
        pump(Flaky(0), &s);
        assert!(s.is_closed());
        assert_eq!(texts(&s.read(0, 0).unwrap().0), ["ok"]);
    }
}
