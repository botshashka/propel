//! `propel ping <TARGET>`: a real Server List Ping (handshake → status → ping/pong). An address
//! target is pinged directly; an instance target needs the daemon.

use crate::Out;
use crate::cli::PingArgs;
use propel_core::mc::slp::{self, SlpError, SlpResult};
use propel_core::{PropelError, Result};
use std::io::Write;
use std::net::SocketAddr;
use std::time::Duration;

/// An address target's socket addresses; `None` for an instance name.
pub fn address(target: &str) -> Option<Result<Vec<SocketAddr>>> {
    slp::is_address(target).then(|| slp::resolve(target).map_err(PropelError::InvalidArgument))
}

/// A failed ping as a [`PropelError`]: a timeout, nothing Minecraft-speaking there
/// (`not_found`: refused, reset, or another protocol), or a local I/O failure.
pub fn slp_error(target: &str, timeout: Duration, e: SlpError) -> PropelError {
    match e {
        SlpError::Io(e) if propel_core::error::is_timeout(&e) => {
            PropelError::timeout(format!("Server List Ping to {target}"), timeout)
        }
        SlpError::Io(e) => PropelError::NotFound {
            kind: "server".into(),
            id: format!("{target} ({e})"),
        },
        SlpError::Protocol(m) => PropelError::NotFound {
            kind: "Minecraft server".into(),
            id: format!("{target} (not answering as a Minecraft server: {m})"),
        },
    }
}

pub fn render(r: &SlpResult) -> String {
    let players = r
        .players
        .as_ref()
        .map_or_else(|| "?/?".to_owned(), |p| format!("{}/{}", p.online, p.max));
    format!(
        "{}  {} (protocol {})  {players} players  {:?}  {:.1} ms",
        r.address, r.version, r.protocol, r.motd, r.latency_ms
    )
}

pub fn ping(a: &PingArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let Some(addrs) = address(&a.target) else {
        return Err(PropelError::NotImplemented {
            feature: "propel ping <INSTANCE>".into(),
            available_in: Some("M4".into()),
        });
    };
    let addrs = addrs?;
    let timeout = Duration::from_millis(a.timeout.as_millis().max(1));
    let r = slp::ping_any(&addrs, timeout).map_err(|e| slp_error(&a.target, timeout, e))?;
    if o.json {
        return crate::emit_json(out, &r);
    }
    writeln!(out, "{}", render(&r)).map_err(PropelError::internal)
}
