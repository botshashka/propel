//! The bounded line reader every newline-framed channel shares (STEP on port 53, control NDJSON
//! on port 52, guest and host side alike), so a peer can never make the reader buffer more than
//! one frame's limit.

use std::io::{self, BufRead};

/// What [`read_line`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    /// `buf` holds one complete line, newline included.
    Complete,
    /// The peer closed the stream; `buf` holds whatever partial line preceded the close.
    Eof,
    /// More than `max` bytes arrived without a newline.
    TooLong,
}

/// Appends to `buf` until a newline, EOF, or `max` bytes (newline included). `buf` may already
/// hold the start of a line that an earlier read cut short with a timeout; it counts toward
/// `max`. An I/O error (a read timeout included) leaves the bytes read so far in `buf`.
pub fn read_line(r: &mut impl BufRead, max: usize, buf: &mut Vec<u8>) -> io::Result<Line> {
    let room = (max + 1).saturating_sub(buf.len());
    io::Read::take(&mut *r, room as u64).read_until(b'\n', buf)?;
    Ok(if buf.last() == Some(&b'\n') && buf.len() <= max {
        Line::Complete
    } else if buf.len() > max {
        Line::TooLong
    } else {
        Line::Eof
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(input: &[u8], max: usize) -> Vec<(Line, Vec<u8>)> {
        let mut r = input;
        let mut out = Vec::new();
        loop {
            let mut buf = Vec::new();
            let l = read_line(&mut r, max, &mut buf).unwrap();
            out.push((l, buf));
            if l != Line::Complete {
                return out;
            }
        }
    }

    #[test]
    fn lines_up_to_the_limit_pass_and_longer_ones_do_not() {
        assert_eq!(
            all(b"ab\ncd\n", 3),
            [
                (Line::Complete, b"ab\n".to_vec()),
                (Line::Complete, b"cd\n".to_vec()),
                (Line::Eof, vec![]),
            ]
        );
        // Exactly `max` bytes with the newline is fine; one more is too long.
        assert_eq!(all(b"abc\n", 4)[0], (Line::Complete, b"abc\n".to_vec()));
        assert_eq!(all(b"abcd\n", 4)[0].0, Line::TooLong);
        assert_eq!(all(b"abcde", 4)[0].0, Line::TooLong);
        // A partial line at EOF is reported as such, never as a line.
        assert_eq!(all(b"ab", 4), [(Line::Eof, b"ab".to_vec())]);
        assert_eq!(all(b"", 4), [(Line::Eof, vec![])]);
    }

    #[test]
    fn a_line_resumed_after_a_timeout_counts_what_it_already_holds() {
        let mut buf = b"abc".to_vec();
        assert_eq!(read_line(&mut &b"d\n"[..], 5, &mut buf).unwrap(), Line::Complete);
        assert_eq!(buf, b"abcd\n");
        let mut buf = b"abcd".to_vec();
        assert_eq!(read_line(&mut &b"e\n"[..], 5, &mut buf).unwrap(), Line::TooLong);
    }
}
