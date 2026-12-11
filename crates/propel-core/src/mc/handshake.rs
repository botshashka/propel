//! The first packets a Minecraft client sends on the game port, as far as the forwarder needs
//! them for a zero-kick `reset`: the `Handshake` (id `0x00`: protocol, server address, port,
//! next state) and, for a login (`next_state` 2) or a transfer (3), the `Login Start` (id `0x00`:
//! the player's name).
//!
//! [`sniff`] reads them incrementally — at most [`MAX_PREFIX`] bytes, under one overall
//! deadline — and keeps every byte it read, so the forwarder replays the prefix verbatim to the
//! guest: encryption stays end-to-end (`online-mode=true`) and a Forge/FML host suffix reaches
//! Paper untouched. The one change it may make is [`Prefix::login_intent`]: a transfer's
//! `next_state` 3 becomes 2, so the reconnect after `/transfer` is an ordinary login that Paper's
//! stock `accepts-transfers=false` admits.
//!
//! [`transfer_host`] and [`safe_player`] gate what reaches the guest's console: only a valid
//! player name and a plain or quoted host make a `minecraft:transfer` line
//! ([`transfer_command`]).

use std::fmt;
use std::io::{self, Read};
use std::net::{Ipv6Addr, TcpStream};
use std::time::{Duration, Instant};

/// The most bytes read before the prefix is complete; past it the client is refused.
pub const MAX_PREFIX: usize = 2048;
/// How long a client has to send its whole prefix.
pub const SNIFF_TIMEOUT: Duration = Duration::from_secs(2);
/// Minecraft 1.20.5: the first protocol with `ClientboundTransferPacket`.
pub const TRANSFER_PROTOCOL: i32 = 766;
/// The legacy (pre-1.7) Server List Ping's first byte; 1.4+ follow it with `0x01`, 1.6 then with
/// `0xFA` (`MC|PingHost`). A modern packet of length 254, 382, … starts with `0xFE` too.
pub const LEGACY_PING: u8 = 0xFE;
/// Vanilla's longest server address (characters).
const MAX_ADDRESS_CHARS: usize = 255;
/// Vanilla's longest player name (characters).
const MAX_NAME_CHARS: usize = 16;

const STATUS: i32 = 1;
const LOGIN: i32 = 2;
const TRANSFER: i32 = 3;

/// What the client asked for in its handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Status,
    Login,
    /// A reconnect after `ClientboundTransferPacket`.
    Transfer,
}

/// The parsed `Handshake` packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub protocol: i32,
    /// The server address exactly as sent, suffixes (`\0FML3\0`, …) included.
    pub address: String,
    pub port: u16,
    pub intent: Intent,
    /// Where `next_state` sits in the prefix (one byte: 1, 2 or 3; a longer encoding is refused).
    state_at: usize,
}

/// What the prefix turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sniffed {
    /// A legacy `0xFE` ping: passed through raw.
    Legacy,
    /// A Server List Ping: passed through raw.
    Status(Handshake),
    /// A login or a transfer, with the name from `Login Start` (lossy UTF-8).
    Login { handshake: Handshake, name: String },
}

/// The bytes read so far and what they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefix {
    pub bytes: Vec<u8>,
    pub sniffed: Sniffed,
}

impl Prefix {
    /// The bytes to replay to the guest with a transfer's `next_state` (3) rewritten to a
    /// login's (2) — one byte, same length — so the reconnect needs no `accepts-transfers`.
    /// Everything else, and every other kind of prefix, is replayed as read.
    pub fn login_intent(&self) -> Vec<u8> {
        let mut out = self.bytes.clone();
        if let Sniffed::Login { handshake, .. } = &self.sniffed
            && handshake.intent == Intent::Transfer
        {
            out[handshake.state_at] = LOGIN as u8;
        }
        out
    }
}

#[derive(Debug)]
pub enum SniffError {
    /// Not a Minecraft prefix (bad framing, an unknown packet or next state).
    Malformed(String),
    /// More than [`MAX_PREFIX`] bytes without a complete prefix.
    TooLong,
    /// The deadline passed first.
    Timeout,
    /// The client closed before its prefix was complete.
    Closed,
    Io(io::Error),
}

impl fmt::Display for SniffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SniffError::Malformed(m) => write!(f, "not a Minecraft handshake: {m}"),
            SniffError::TooLong => write!(f, "no complete handshake within {MAX_PREFIX} bytes"),
            SniffError::Timeout => write!(f, "no complete handshake in time"),
            SniffError::Closed => write!(f, "the client closed mid-handshake"),
            SniffError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SniffError {}

/// A reader whose blocking reads can be bounded (a socket).
pub trait TimedRead: Read {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()>;
}

impl TimedRead for TcpStream {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, t)
    }
}

impl TimedRead for &TcpStream {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, t)
    }
}

/// Reads the client's prefix until it is complete, refused, or `timeout` has passed overall
/// (a client trickling a byte at a time gets no more than that). Leaves the read timeout unset.
pub fn sniff(r: &mut impl TimedRead, timeout: Duration) -> Result<Prefix, SniffError> {
    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; MAX_PREFIX];
    let mut len = 0;
    let out = loop {
        match parse(&buf[..len]) {
            Ok(Some(sniffed)) => {
                buf.truncate(len);
                break Ok(Prefix { bytes: buf, sniffed });
            }
            Ok(None) if len >= MAX_PREFIX => break Err(SniffError::TooLong),
            Ok(None) => {}
            Err(e) => break Err(e),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(SniffError::Timeout);
        }
        if let Err(e) = r.set_read_timeout(Some(left)) {
            break Err(SniffError::Io(e));
        }
        match r.read(&mut buf[len..]) {
            Ok(0) => break Err(SniffError::Closed),
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                break Err(SniffError::Timeout);
            }
            Err(e) => break Err(SniffError::Io(e)),
        }
    };
    let _ = r.set_read_timeout(None);
    out
}

/// What a cursor over a partial buffer can say.
enum Need {
    More,
    Bad(String),
}

impl From<Need> for SniffError {
    fn from(n: Need) -> Self {
        match n {
            Need::More => SniffError::Malformed("truncated".into()),
            Need::Bad(m) => SniffError::Malformed(m),
        }
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    /// At most 5 bytes; the 5th carries the top 4 bits and no continuation.
    fn varint(&mut self) -> Result<i32, Need> {
        let mut v: u32 = 0;
        for i in 0..5 {
            let Some(&b) = self.buf.get(self.at) else {
                return Err(Need::More);
            };
            self.at += 1;
            if i == 4 && b & 0xf0 != 0 {
                return Err(Need::Bad("VarInt longer than 32 bits".into()));
            }
            v |= u32::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                break;
            }
        }
        Ok(v as i32)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Need> {
        let end = self.at + n;
        let s = self.buf.get(self.at..end).ok_or(Need::More)?;
        self.at = end;
        Ok(s)
    }

    /// A length-prefixed string of at most `max` bytes.
    fn string(&mut self, max: usize, what: &str) -> Result<&'a [u8], Need> {
        let len = self.varint()?;
        if len < 0 || len as usize > max {
            return Err(Need::Bad(format!("{what} length {len}")));
        }
        self.take(len as usize)
    }

    /// One framed packet: its body (id + payload), bounded by [`MAX_PREFIX`].
    fn packet(&mut self) -> Result<Cursor<'a>, Need> {
        let len = self.varint()?;
        if len < 1 || len as usize > MAX_PREFIX {
            return Err(Need::Bad(format!("packet length {len}")));
        }
        let body = self.take(len as usize)?;
        Ok(Cursor { buf: body, at: 0 })
    }

    fn done(&self) -> bool {
        self.at == self.buf.len()
    }
}

/// `Ok(None)` while the prefix is incomplete. A complete body that is short is malformed (its
/// packet is all there), not incomplete.
fn parse(buf: &[u8]) -> Result<Option<Sniffed>, SniffError> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    // Vanilla's test: `FE`, `FE 01` or `FE 01 FA`; `FE 01 xx` is a modern packet of length 254.
    if first == LEGACY_PING && buf.get(1).is_none_or(|&b| b == 0x01) && buf.get(2).is_none_or(|&b| b == 0xFA)
    {
        return Ok(Some(Sniffed::Legacy));
    }
    let mut c = Cursor { buf, at: 0 };
    let short = |n: Need, what: &str| match n {
        Need::More => SniffError::Malformed(format!("{what} is truncated")),
        bad => bad.into(),
    };
    let mut hs = match c.packet() {
        Ok(p) => p,
        Err(Need::More) => return Ok(None),
        Err(bad) => return Err(bad.into()),
    };
    let body_at = c.at - hs.buf.len();
    let handshake = (|| {
        let id = hs.varint()?;
        if id != 0 {
            return Err(Need::Bad(format!("first packet id {id:#04x}, not a handshake")));
        }
        let protocol = hs.varint()?;
        // Suffixes (Forge, Bungee's forwarded identity) may run past vanilla's 255 characters.
        let address = hs.string(MAX_PREFIX, "server address")?;
        let port = u16::from_be_bytes(hs.take(2)?.try_into().expect("two bytes"));
        let state_at = body_at + hs.at;
        let intent = match hs.varint()? {
            STATUS => Intent::Status,
            LOGIN => Intent::Login,
            TRANSFER => Intent::Transfer,
            n => return Err(Need::Bad(format!("next state {n}"))),
        };
        // Overlong (`83 00` for 3): the one-byte rewrite would leave a stray byte behind.
        if body_at + hs.at != state_at + 1 {
            return Err(Need::Bad("next state is not one byte".into()));
        }
        if !hs.done() {
            return Err(Need::Bad("trailing bytes after the handshake".into()));
        }
        Ok(Handshake {
            protocol,
            address: String::from_utf8_lossy(address).into_owned(),
            port,
            intent,
            state_at,
        })
    })()
    .map_err(|n| short(n, "the handshake"))?;
    if handshake.intent == Intent::Status {
        return Ok(Some(Sniffed::Status(handshake)));
    }
    let mut ls = match c.packet() {
        Ok(p) => p,
        Err(Need::More) => return Ok(None),
        Err(bad) => return Err(bad.into()),
    };
    let name = (|| {
        let id = ls.varint()?;
        if id != 0 {
            return Err(Need::Bad(format!("login packet id {id:#04x}, not Login Start")));
        }
        // The rest (a UUID, or older versions' signature data) varies by protocol: not ours.
        ls.string(MAX_NAME_CHARS * 4, "player name")
    })()
    .map_err(|n| short(n, "Login Start"))?;
    Ok(Some(Sniffed::Login {
        handshake,
        name: String::from_utf8_lossy(name).into_owned(),
    }))
}

/// The host a `minecraft:transfer` should send the client back to, from the handshake's raw
/// server address, as a console token: suffixes after `\0` (Forge, FML, Bungee) and a trailing
/// `.` dropped; an IPv6 literal (bracketed or not) quoted; any other host outside brigadier's
/// unquoted set quoted. `None` for an empty or overlong host or one with whitespace, a control
/// character, a quote or a backslash — nothing that could end the console line or the argument.
pub fn transfer_host(raw: &str) -> Option<String> {
    let host = raw.split('\0').next().unwrap_or_default();
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.chars().count() > MAX_ADDRESS_CHARS {
        return None;
    }
    if host
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        return None;
    }
    if host.contains(':') {
        let bare = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let ip: Ipv6Addr = bare.parse().ok()?;
        return Some(format!("\"{ip}\""));
    }
    let unquoted = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'));
    Some(if unquoted {
        host.to_owned()
    } else {
        format!("\"{host}\"")
    })
}

/// `name` if it is a valid Minecraft player name (`[A-Za-z0-9_]`, 1–16 characters): never a
/// target selector, a space or anything else a console line could be bent with.
pub fn safe_player(name: &str) -> Option<&str> {
    let ok = (1..=MAX_NAME_CHARS).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    ok.then_some(name)
}

/// `minecraft:transfer <host> <port> <player>` for a player on `protocol`, or `None` when the
/// client predates transfers (< 1.20.5), the port is 0, or the host or name is unsafe. The
/// namespaced command never hits a plugin's alias.
pub fn transfer_command(protocol: i32, raw_host: &str, port: u16, name: &str) -> Option<String> {
    if protocol < TRANSFER_PROTOCOL || port == 0 {
        return None;
    }
    let host = transfer_host(raw_host)?;
    let name = safe_player(name)?;
    Some(format!("minecraft:transfer {host} {port} {name}"))
}

#[cfg(test)]
pub(crate) mod wire;

#[cfg(test)]
mod tests;
