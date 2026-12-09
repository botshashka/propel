//! Firecracker hybrid vsock handshake: the host connects to the instance's `v.sock` Unix socket,
//! writes `CONNECT <port>\n`, and Firecracker answers `OK <host_port>\n` once the guest accepts.

use std::fmt;
use std::io::{self, Read};

/// Guest vsock port of the control channel (NDJSON v1).
pub const CONTROL_PORT: u32 = 52;
/// Guest vsock port of the restore STEP helper.
pub const STEP_PORT: u32 = 53;
/// Longest handshake line either side accepts, newline included.
pub const MAX_HANDSHAKE_LINE: usize = 64;

/// The line the host writes to open a stream to guest `port`.
pub fn encode_connect(port: u32) -> String {
    format!("CONNECT {port}\n")
}

/// The guest port a `CONNECT <port>` line asks for (trailing newline optional).
pub fn decode_connect(line: &str) -> Result<u32, HandshakeError> {
    number_after(line, "CONNECT ")
}

/// Firecracker's answer once the guest accepted: `OK <host_port>\n`.
pub fn encode_connect_reply(host_port: u32) -> String {
    format!("OK {host_port}\n")
}

/// Parses Firecracker's handshake reply (`OK <host_port>`, trailing newline optional).
pub fn decode_connect_reply(line: &str) -> Result<u32, HandshakeError> {
    number_after(line, "OK ")
}

fn number_after(line: &str, prefix: &str) -> Result<u32, HandshakeError> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_prefix(prefix)
        .and_then(|rest| rest.parse::<u32>().ok())
        .ok_or_else(|| HandshakeError(line.to_owned()))
}

/// Reads one handshake line byte by byte, so nothing after the newline (the guest protocol) is
/// consumed. `None` when the peer closed first or sent more than [`MAX_HANDSHAKE_LINE`] bytes:
/// Firecracker closes the connection while no guest listener exists.
pub fn read_handshake_line(r: &mut impl Read) -> io::Result<Option<String>> {
    let mut line = Vec::with_capacity(16);
    let mut b = [0u8; 1];
    while line.last() != Some(&b'\n') {
        if line.len() >= MAX_HANDSHAKE_LINE || r.read(&mut b)? == 0 {
            return Ok(None);
        }
        line.push(b[0]);
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

/// The peer sent something other than the expected handshake line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeError(pub String);

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unexpected vsock handshake line {:?}", self.0)
    }
}

impl std::error::Error for HandshakeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_lines_round_trip_for_both_ports() {
        assert_eq!(encode_connect(CONTROL_PORT), "CONNECT 52\n");
        assert_eq!(encode_connect(STEP_PORT), "CONNECT 53\n");
        for p in [CONTROL_PORT, STEP_PORT] {
            assert_eq!(decode_connect(&encode_connect(p)), Ok(p));
        }
        for bad in ["", "CONNECT\n", "CONNECT x\n", "connect 52\n", "OK 52\n"] {
            assert!(decode_connect(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn decodes_real_firecracker_ok_reply() {
        // Firecracker v1.18 replies with the host-side ephemeral port; Gate B logs show e.g. "OK 7".
        assert_eq!(decode_connect_reply("OK 7\n"), Ok(7));
        assert_eq!(decode_connect_reply("OK 1073741824"), Ok(1_073_741_824));
        assert_eq!(decode_connect_reply(&encode_connect_reply(7)), Ok(7));
    }

    #[test]
    fn rejects_non_ok_replies() {
        for bad in [
            "", "\n", "OK", "OK \n", "OK x\n", "ERR\n", "ok 7\n", "OK 7 8\n", "OK -1\n",
        ] {
            let err = decode_connect_reply(bad).unwrap_err();
            assert!(
                err.to_string().contains("unexpected vsock handshake line"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn handshake_lines_stop_at_the_newline_and_are_bounded() {
        let mut r = &b"OK 7\nguest bytes"[..];
        assert_eq!(read_handshake_line(&mut r).unwrap().as_deref(), Some("OK 7\n"));
        assert_eq!(r, b"guest bytes", "nothing after the newline is consumed");
        assert_eq!(read_handshake_line(&mut &b"OK 7"[..]).unwrap(), None);
        let long = [b'x'; MAX_HANDSHAKE_LINE + 1];
        assert_eq!(read_handshake_line(&mut &long[..]).unwrap(), None);
    }
}
