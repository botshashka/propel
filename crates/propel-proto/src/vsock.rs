//! Firecracker hybrid vsock handshake: the host connects to the instance's `v.sock` Unix socket,
//! writes `CONNECT <port>\n`, and Firecracker answers `OK <host_port>\n` once the guest accepts.

use std::fmt;

/// Guest vsock port of the control channel (NDJSON v1).
pub const CONTROL_PORT: u32 = 52;
/// Guest vsock port of the restore STEP helper.
pub const STEP_PORT: u32 = 53;

/// The line the host writes to open a stream to guest `port`.
pub fn encode_connect(port: u32) -> String {
    format!("CONNECT {port}\n")
}

/// Parses Firecracker's handshake reply (`OK <host_port>`, trailing newline optional).
pub fn decode_connect_reply(line: &str) -> Result<u32, HandshakeError> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let rest = line
        .strip_prefix("OK ")
        .ok_or_else(|| HandshakeError(line.to_owned()))?;
    rest.parse::<u32>().map_err(|_| HandshakeError(line.to_owned()))
}

/// Firecracker answered something other than `OK <port>` (typically the connection is closed
/// because no guest listener exists yet — the caller retries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeError(pub String);

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unexpected vsock handshake reply {:?}", self.0)
    }
}

impl std::error::Error for HandshakeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_connect_lines_for_both_ports() {
        assert_eq!(encode_connect(CONTROL_PORT), "CONNECT 52\n");
        assert_eq!(encode_connect(STEP_PORT), "CONNECT 53\n");
    }

    #[test]
    fn decodes_real_firecracker_ok_reply() {
        // Firecracker v1.18 replies with the host-side ephemeral port; Gate B logs show e.g. "OK 7".
        assert_eq!(decode_connect_reply("OK 7\n"), Ok(7));
        assert_eq!(decode_connect_reply("OK 1073741824"), Ok(1_073_741_824));
    }

    #[test]
    fn rejects_non_ok_replies() {
        for bad in [
            "", "\n", "OK", "OK \n", "OK x\n", "ERR\n", "ok 7\n", "OK 7 8\n", "OK -1\n",
        ] {
            let err = decode_connect_reply(bad).unwrap_err();
            assert!(
                err.to_string().contains("unexpected vsock handshake reply"),
                "{bad:?}"
            );
        }
    }
}
