//! The daemon's log lines (`propel-engine serve: …` on stderr, which systemd hands to the journal).
//!
//! Each line is one `write(2)` straight to fd 2, never through std's stderr lock: the daemon logs
//! from its API workers, its supervisor and its UFFD handlers, and a thread that holds the lock
//! (`std::io::stderr().lock()` kept for a whole run once did, in `main`) must not be able to
//! wedge them — that hung every request on the very first accept. Whole lines also keep
//! concurrent threads' messages from interleaving.
//!
//! Test builds (and the `testkit` feature) print through `eprint!` instead, so the test
//! harness captures the lines of in-process daemons.

#[cfg(unix)]
use std::os::fd::RawFd;

/// Writes all of `buf` to `fd`, retrying partial writes and `EINTR`.
#[cfg(unix)]
pub fn write_fd(fd: RawFd, mut buf: &[u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: write(2) from a live slice of the length we pass.
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n.cast_unsigned()..];
    }
    Ok(())
}

/// `args` and a newline: the bytes of one log line.
pub fn render(args: std::fmt::Arguments<'_>) -> String {
    let mut s = std::fmt::format(args);
    s.push('\n');
    s
}

/// Logs one line on stderr (see the module docs). A failed write is dropped: logging never fails
/// the daemon.
#[allow(
    clippy::disallowed_macros,
    reason = "the one sanctioned eprint!: tests (the harness captures it, not fd 2) and Windows"
)]
pub fn line(args: std::fmt::Arguments<'_>) {
    let s = render(args);
    #[cfg(unix)]
    if !cfg!(any(test, feature = "testkit")) {
        let _ = write_fd(libc::STDERR_FILENO, s.as_bytes());
        return;
    }
    // Tests, and Windows (which runs no daemon).
    eprint!("{s}");
}

/// `eprintln!` for the daemon: [`line`] with `format!` arguments.
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        $crate::log::line(format_args!($($arg)*))
    };
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    fn pipe() -> (std::fs::File, std::fs::File) {
        let mut fds = [0; 2];
        // SAFETY: pipe(2) into a two-int array; both fds are ours from here on.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: as above.
        unsafe {
            use std::os::fd::FromRawFd;
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        }
    }

    #[test]
    fn a_line_is_written_whole() {
        let (mut r, w) = pipe();
        let big = "x".repeat(200_000);
        let t = std::thread::spawn(move || {
            // More than a pipe holds: the write completes in parts.
            write_fd(
                w.as_raw_fd(),
                render(format_args!("propel-engine serve: {big}")).as_bytes(),
            )
            .unwrap();
        });
        let mut got = String::new();
        r.read_to_string(&mut got).unwrap();
        t.join().unwrap();
        assert_eq!(got.len(), "propel-engine serve: ".len() + 200_000 + 1);
        assert!(got.starts_with("propel-engine serve: xx") && got.ends_with("x\n"));
    }

    #[test]
    fn errors_are_reported_and_line_never_fails() {
        let (r, w) = pipe();
        drop(r);
        // SIGPIPE is ignored in the test harness: the write fails with EPIPE.
        assert_eq!(
            write_fd(w.as_raw_fd(), b"x\n").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert!(write_fd(-1, b"x").is_err());
        assert!(write_fd(-1, b"").is_ok(), "nothing to write is no write");
        crate::logln!("propel-engine serve: a test line ({})", 1);
    }

    /// The hang M4's first daemon shipped with: `main` held std's stderr lock for the whole run,
    /// so a worker thread's first log line blocked forever. The fd path takes no lock.
    #[test]
    fn a_held_stderr_lock_does_not_block_a_log_line() {
        #[allow(clippy::disallowed_methods, reason = "the hang this test reproduces")]
        let held = std::io::stderr().lock();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = write_fd(libc::STDERR_FILENO, b"");
            let r2 = write_fd(
                libc::STDERR_FILENO,
                render(format_args!("propel-engine serve: lock test")).as_bytes(),
            );
            tx.send((r.is_ok(), r2.is_ok())).unwrap();
        });
        let got = rx.recv_timeout(Duration::from_secs(10));
        drop(held);
        assert_eq!(got.unwrap(), (true, true));
    }
}
