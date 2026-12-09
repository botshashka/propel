//! Minecraft Server List Ping: handshake (next state = status) → status request → status JSON →
//! ping → pong. This is readiness for every Propel instance (spec §6.4 step 6): a server that
//! answers a real SLP is serving the game protocol, not merely listening.
//!
//! Framing: each packet is `VarInt length ‖ VarInt packet id ‖ payload`. VarInts are 7-bit
//! little-endian groups, at most 5 bytes for an `i32`. Strings are `VarInt byte length ‖ UTF-8`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Protocol version in the handshake: `-1` is the convention for "pinging to find the version";
/// servers answer status regardless.
pub const PING_PROTOCOL: i32 = -1;
/// Largest status response accepted (a favicon is a base64 PNG; vanilla caps strings at 32 KiB
/// chars, i.e. ≤ 128 KiB of UTF-8).
pub const MAX_PACKET: usize = 256 << 10;

#[derive(Debug)]
pub enum SlpError {
    Io(io::Error),
    Protocol(String),
}

impl fmt::Display for SlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlpError::Io(e) => write!(f, "{e}"),
            SlpError::Protocol(m) => write!(f, "protocol error: {m}"),
        }
    }
}

impl std::error::Error for SlpError {}

impl From<io::Error> for SlpError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            SlpError::Protocol("connection closed mid-packet".into())
        } else {
            SlpError::Io(e)
        }
    }
}

fn proto<T>(m: impl Into<String>) -> Result<T, SlpError> {
    Err(SlpError::Protocol(m.into()))
}

pub fn write_varint(out: &mut Vec<u8>, v: i32) {
    let mut u = v as u32;
    loop {
        let b = (u & 0x7f) as u8;
        u >>= 7;
        if u == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

pub fn read_varint(r: &mut impl Read) -> Result<i32, SlpError> {
    let mut v: u32 = 0;
    for i in 0..5 {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        if i == 4 && b[0] & 0xf0 != 0 {
            return proto("VarInt overflows 32 bits");
        }
        v |= u32::from(b[0] & 0x7f) << (7 * i);
        if b[0] & 0x80 == 0 {
            return Ok(v as i32);
        }
    }
    proto("VarInt longer than 5 bytes")
}

fn write_string(out: &mut Vec<u8>, s: &str) {
    write_varint(out, s.len() as i32);
    out.extend_from_slice(s.as_bytes());
}

fn frame(id: i32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(payload.len() + 5);
    write_varint(&mut body, id);
    body.extend_from_slice(payload);
    let mut out = Vec::with_capacity(body.len() + 5);
    write_varint(&mut out, body.len() as i32);
    out.extend(body);
    out
}

/// Handshake (id 0) with next state 1 (status), followed by the empty status request (id 0).
pub fn handshake_and_status_request(host: &str, port: u16) -> Vec<u8> {
    let mut hs = Vec::new();
    write_varint(&mut hs, PING_PROTOCOL);
    write_string(&mut hs, host);
    hs.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut hs, 1);
    let mut out = frame(0, &hs);
    out.extend(frame(0, &[]));
    out
}

pub fn ping_request(token: i64) -> Vec<u8> {
    frame(1, &token.to_be_bytes())
}

/// Reads one packet: its id and payload.
pub fn read_packet(r: &mut impl Read) -> Result<(i32, Vec<u8>), SlpError> {
    let len = read_varint(r)?;
    if len < 1 || len as usize > MAX_PACKET {
        return proto(format!("packet length {len}"));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body)?;
    let mut cur = &body[..];
    let id = read_varint(&mut cur)?;
    Ok((id, cur.to_vec()))
}

/// The status JSON from a status response payload (`String`).
pub fn decode_status(payload: &[u8]) -> Result<Value, SlpError> {
    let mut cur = payload;
    let n = read_varint(&mut cur)?;
    if n < 0 || n as usize != cur.len() {
        return proto(format!(
            "status string length {n}, payload has {} bytes",
            cur.len()
        ));
    }
    let text = std::str::from_utf8(cur).map_err(|_| SlpError::Protocol("status JSON is not UTF-8".into()))?;
    serde_json::from_str(text).map_err(|e| SlpError::Protocol(format!("status JSON: {e}")))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlpVersion {
    pub name: String,
    pub protocol: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlpPlayers {
    pub max: i64,
    pub online: i64,
}

/// `propel ping`'s result: `{version, protocol, players, latency_ms}` (spec §5.1) plus the
/// server's MOTD and how long the whole exchange took.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlpResult {
    pub address: String,
    pub version: String,
    pub protocol: i64,
    pub players: SlpPlayers,
    /// The MOTD as plain text (a chat component's `text`/`extra` flattened).
    pub motd: String,
    /// Ping → pong round trip.
    pub latency_ms: f64,
    /// Connect → pong.
    pub total_ms: f64,
}

/// A chat component (string, object with `text`/`extra`, or array) flattened to plain text.
pub fn flatten_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(flatten_text).collect(),
        Value::Object(o) => {
            let mut s = o.get("text").map(flatten_text).unwrap_or_default();
            if let Some(extra) = o.get("extra") {
                s.push_str(&flatten_text(extra));
            }
            s
        }
        _ => String::new(),
    }
}

/// The fields `propel ping` reports, from a status JSON.
pub fn summarize(status: &Value) -> Result<(SlpVersion, SlpPlayers, String), SlpError> {
    let version: SlpVersion = serde_json::from_value(status.get("version").cloned().unwrap_or(Value::Null))
        .map_err(|e| SlpError::Protocol(format!("status.version: {e}")))?;
    let players: SlpPlayers = serde_json::from_value(status.get("players").cloned().unwrap_or(Value::Null))
        .map_err(|e| SlpError::Protocol(format!("status.players: {e}")))?;
    let motd = status.get("description").map(flatten_text).unwrap_or_default();
    Ok((version, players, motd))
}

/// Runs the whole exchange over `stream` (already connected).
pub fn exchange(
    stream: &mut (impl Read + Write),
    host: &str,
    port: u16,
) -> Result<(Value, Duration), SlpError> {
    stream.write_all(&handshake_and_status_request(host, port))?;
    let (id, payload) = read_packet(stream)?;
    if id != 0 {
        return proto(format!("expected status response (0x00), got 0x{id:02x}"));
    }
    let status = decode_status(&payload)?;
    let token = 0x5052_4f50_454c_0001_i64; // "PROPEL" + 1
    let t = Instant::now();
    stream.write_all(&ping_request(token))?;
    let (id, payload) = read_packet(stream)?;
    let rtt = t.elapsed();
    if id != 1 || payload.len() != 8 {
        return proto(format!(
            "expected pong (0x01, 8 bytes), got 0x{id:02x} with {} bytes",
            payload.len()
        ));
    }
    if i64::from_be_bytes(payload.try_into().expect("8 bytes")) != token {
        return proto("pong echoed the wrong token");
    }
    Ok((status, rtt))
}

/// Pings `addr` with an overall `timeout` (connect, both round trips).
pub fn ping(addr: SocketAddr, timeout: Duration) -> Result<SlpResult, SlpError> {
    let t0 = Instant::now();
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    let left = timeout.saturating_sub(t0.elapsed()).max(Duration::from_millis(1));
    s.set_read_timeout(Some(left))?;
    s.set_write_timeout(Some(left))?;
    s.set_nodelay(true)?;
    let (status, rtt) = exchange(&mut s, &addr.ip().to_string(), addr.port())?;
    let (version, players, motd) = summarize(&status)?;
    Ok(SlpResult {
        address: addr.to_string(),
        version: version.name,
        protocol: version.protocol,
        players,
        motd,
        latency_ms: rtt.as_secs_f64() * 1e3,
        total_ms: t0.elapsed().as_secs_f64() * 1e3,
    })
}

/// Resolves `HOST:PORT`, `IP` or `HOST` (the game port 25565 when no port is given).
pub fn resolve(target: &str) -> Result<SocketAddr, String> {
    if let Ok(a) = target.parse::<SocketAddr>() {
        return Ok(a);
    }
    if let Ok(ip) = target.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, propel_proto::guest::GAME_PORT));
    }
    let with_port = match target.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => target.to_owned(),
        Some(_) => return Err(format!("{target:?}: expected HOST:PORT")),
        None => format!("{target}:{}", propel_proto::guest::GAME_PORT),
    };
    with_port
        .to_socket_addrs()
        .map_err(|e| format!("{target:?}: {e}"))?
        .next()
        .ok_or_else(|| format!("{target:?} resolved to no address"))
}

#[cfg(test)]
mod tests;
