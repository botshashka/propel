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
//! restore takes the gate over. The returned [`Handoff`] idles a gate still handed off when
//! dropped before [`Handoff::done`] — a failed admission, a cancellation or a panic closes the
//! held clients instead of leaving them hanging until [`HOLD`] runs out (a restore that took the
//! gate and failed closes them itself).
//!
//! No supervisor, pool or instance lock is held across [`drain`]: it sends over vsock and waits.

use crate::net::forward::GateHandle;
use std::time::{Duration, Instant};

/// How long the old instance's players get to follow their `/transfer` before their sessions
/// are cut.
pub const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the reconnects are held for the new instance (its restore extends it).
pub const HOLD: Duration = Duration::from_secs(10);

/// What a drain did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Drained {
    /// Players sent `minecraft:transfer`.
    pub transferred: u32,
    /// Sessions still open at the drain timeout, cut.
    pub cut: u32,
    /// Draining → every player gone (ms).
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

/// Drains `gate` for a reset: `None` when no connected player can be transferred. `send` gets
/// every player's console line at once (one control connection) and logs what fails: a failed
/// transfer only means that player is cut at the drain timeout, never a failed reset.
pub fn drain(
    gate: &GateHandle,
    send: impl FnOnce(&[String]),
    drain_timeout: Duration,
    hold: Duration,
) -> Option<Handoff> {
    if !gate.players().iter().any(|p| p.transferable()) {
        return None;
    }
    let t0 = Instant::now();
    let until = t0 + drain_timeout + hold;
    gate.draining(until);
    let mut handoff = Handoff {
        gate: Some(gate.clone()),
        drained: Drained {
            transferred: 0,
            cut: 0,
            drain_ms: 0.0,
        },
    };
    // Draining kept exactly the transferable players' sessions.
    let lines: Vec<String> = gate
        .players()
        .iter()
        .filter_map(|p| p.transfer_command())
        .collect();
    handoff.drained.transferred = u32::try_from(lines.len()).unwrap_or(u32::MAX);
    if !lines.is_empty() {
        send(&lines);
    }
    let cut = gate.wait_drained(drain_timeout);
    handoff.drained.cut = u32::try_from(cut).unwrap_or(u32::MAX);
    handoff.drained.drain_ms = crate::boot::ms(t0.elapsed());
    gate.hand_off(until);
    Some(handoff)
}

#[cfg(test)]
mod tests;
