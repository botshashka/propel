//! `propel ping <HOST:PORT>`: a real Server List Ping (handshake → status → ping/pong). Instance
//! targets need the daemon (M4).

use crate::Out;
use crate::cli::PingArgs;
use propel_core::mc::slp::{self, SlpError, SlpResult};
use propel_core::{PropelError, Result};
use std::io::Write;
use std::net::SocketAddr;
use std::time::Duration;

/// A target is an address when it is an IP or has a `:PORT`; a bare name is an instance.
pub fn address(target: &str) -> Option<Result<SocketAddr>> {
    let is_addr = target.parse::<std::net::IpAddr>().is_ok() || target.rsplit_once(':').is_some();
    is_addr.then(|| slp::resolve(target).map_err(PropelError::InvalidArgument))
}

pub fn slp_error(addr: SocketAddr, timeout: Duration, e: SlpError) -> PropelError {
    match e {
        SlpError::Io(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            PropelError::Timeout {
                what: format!("Server List Ping to {addr}"),
                after_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            }
        }
        SlpError::Io(e) => PropelError::NotFound {
            kind: "server".into(),
            id: format!("{addr} ({e})"),
        },
        SlpError::Protocol(m) => {
            PropelError::Internal(format!("{addr} is not answering as a Minecraft server: {m}"))
        }
    }
}

pub fn render(r: &SlpResult) -> String {
    format!(
        "{}  {} (protocol {})  {}/{} players  {:?}  {:.1} ms",
        r.address, r.version, r.protocol, r.players.online, r.players.max, r.motd, r.latency_ms
    )
}

pub fn ping(a: &PingArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let Some(addr) = address(&a.target) else {
        return Err(PropelError::NotImplemented {
            feature: "propel ping <INSTANCE>".into(),
            available_in: Some("M4".into()),
        });
    };
    let addr = addr?;
    let timeout = Duration::from_millis(a.timeout.as_millis().max(1));
    let r = slp::ping(addr, timeout).map_err(|e| slp_error(addr, timeout, e))?;
    if o.json {
        return crate::emit_json(out, &r);
    }
    writeln!(out, "{}", render(&r)).map_err(PropelError::internal)
}
