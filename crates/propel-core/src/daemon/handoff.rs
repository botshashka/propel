//! Zero-kick `reset`: the players connected to the old instance are sent vanilla's
//! `minecraft:transfer` back to the address they used (Minecraft 1.20.5+), their reconnects are
//! held on the same host port while the old VM is killed and the new one restored, and spliced
//! into the new one once it answers SLP.
//!
//! [`drain`] runs before the old instance is killed: with no transferable player it does nothing
//! (a 0-player reset pays nothing); otherwise it drains the slot's gate *before* the console
//! lines go out (a fast reconnect never races back into the old VM), sends them, waits up to
//! [`DRAIN_TIMEOUT`] for those players' clients to leave, and hands the gate off: `Starting`,
//! never `Idle`, so the old instance's teardown keeps the held reconnects for the new one, whose
//! restore takes the gate over (and keeps the hand-off across a retry). The returned [`Handoff`]
//! idles a gate still handed off when dropped before [`Handoff::done`] — a failed admission or
//! restore, a cancellation or a panic closes the held clients instead of leaving them hanging
//! until the reset's deadline. A drain whose lines all failed is a plain reset: the gate idles.
//!
//! No supervisor, pool or instance lock is held across [`drain`]: it sends over vsock and waits.

use crate::net::forward::GateHandle;
use std::time::{Duration, Instant};

/// How long the old instance's players get to follow their `/transfer` before their sessions
/// are cut — and, separately, the budget for sending the console lines.
pub const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// The console command that sends `kind`'s players elsewhere, or `None` for a server without
/// one. Bukkit's console (Paper and its forks) takes the namespaced `minecraft:transfer`, which
/// no plugin's alias shadows; a vanilla dispatcher (Fabric, a vanilla jar, an unknown type)
/// knows only `transfer`. Velocity has no `transfer` command (a proxy's console says `This
/// command does not exist.`): a reset or checkpoint of a proxy cuts its players instead, as a
/// reset with no transferable player does.
pub fn transfer_verb(kind: &crate::recipe::ServerType) -> Option<&'static str> {
    use crate::mc::handshake::{TRANSFER_NAMESPACED, TRANSFER_PLAIN};
    match kind {
        k if k.is_proxy() => None,
        k if k.paper_family() => Some(TRANSFER_NAMESPACED),
        _ => Some(TRANSFER_PLAIN),
    }
}

/// What a drain did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Drained {
    /// Players sent a `transfer` (lines the console took).
    pub transferred: u32,
    /// Sessions still open at the drain timeout, cut.
    pub cut: u32,
    /// Draining → lines sent → every player gone (ms).
    pub drain_ms: f64,
}

/// A gate handed off to the reset's new instance (see the module docs).
#[derive(Debug)]
pub struct Handoff {
    gate: Option<GateHandle>,
    pub drained: Drained,
}

impl Handoff {
    /// The new instance is live (its gate with it): nothing left to clean up.
    pub fn done(mut self) -> Drained {
        self.gate = None;
        self.drained
    }
}

impl Drop for Handoff {
    /// Idles the gate unless an instance took it meanwhile (a new instance's restore does, and
    /// closes what it held itself if it fails; a later spawn may have leased the slot since).
    fn drop(&mut self) {
        if let Some(g) = self.gate.take() {
            g.cancel_hand_off();
        }
    }
}

/// Drains `gate` for a reset: `None` when no connected player can be transferred, or no line
/// went through. Each line is `verb` ([`transfer_verb`]) and its arguments; `send` gets every player's console line at once (one control connection),
/// logs what fails and returns how many the console took: a failed transfer only means that
/// player is cut at the drain timeout, never a failed reset. Reconnects are held until `until`
/// (the reset's deadline; the new instance's restore re-arms it).
pub fn drain(
    gate: &GateHandle,
    verb: &str,
    send: impl FnOnce(&[String]) -> usize,
    drain_timeout: Duration,
    until: Instant,
) -> Option<Handoff> {
    if !gate.players().iter().any(|p| p.transferable()) {
        return None;
    }
    let t0 = Instant::now();
    gate.draining(until);
    // From here on a panic or an early return idles the gate (the guard), never strands it.
    let mut handoff = Handoff {
        gate: Some(gate.clone()),
        drained: Drained {
            transferred: 0,
            cut: 0,
            drain_ms: 0.0,
        },
    };
    // Draining kept exactly the transferable players' sessions. A name two sessions claim is
    // nobody's to send: `/transfer` picks the player by name alone, and the server matches
    // names ignoring case (`Steve` and `steve` are one player to it).
    let players = gate.players();
    let lines: Vec<String> = players
        .iter()
        .filter(|p| {
            players
                .iter()
                .filter(|q| q.name.eq_ignore_ascii_case(&p.name))
                .count()
                == 1
        })
        .filter_map(|p| p.transfer_command(verb))
        .collect();
    let sent = if lines.is_empty() { 0 } else { send(&lines) };
    if sent == 0 {
        // Nobody will follow a transfer: a plain reset, nothing to hold.
        gate.idle();
        return None;
    }
    handoff.drained.transferred = u32::try_from(sent).unwrap_or(u32::MAX);
    let cut = gate.wait_drained(drain_timeout);
    handoff.drained.cut = u32::try_from(cut).unwrap_or(u32::MAX);
    handoff.drained.drain_ms = crate::boot::ms(t0.elapsed());
    gate.hand_off(until);
    Some(handoff)
}

/// Hands `gate` off with nobody drained (a checkpoint's blink with no transferable player): new
/// connections are held until `until` for the instance that takes the gate over, and the
/// returned [`Handoff`] idles it if none does.
pub fn hold(gate: &GateHandle, until: Instant) -> Handoff {
    gate.hand_off(until);
    Handoff {
        gate: Some(gate.clone()),
        drained: Drained {
            transferred: 0,
            cut: 0,
            drain_ms: 0.0,
        },
    }
}

#[cfg(test)]
mod tests;
