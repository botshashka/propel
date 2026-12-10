//! The daemon's capacity gate (spec §3.3): admissions run one at a time, in FIFO order.
//!
//! A spawn takes a [`Turn`] before it admits (instance cap, slot, hugepages or RAM) and gives it
//! back right after, so the restore itself runs in parallel with other spawns. A turn whose
//! admission is refused for capacity:
//!
//! - fails at once when the request has no deadline (`wait_capacity_ms: 0`: HTTP 503 + `Retry-After`,
//!   CLI exit 7);
//! - otherwise stays at the head of the queue and retries after every release ([`Gate::released`])
//!   until it fits or its deadline passes. While it waits, a request without a deadline fails fast
//!   (it would only ever queue behind a waiter that is already short), and a later request with a
//!   deadline queues behind it: capacity goes to waiters in arrival order.
//!
//! A `reset` takes a priority turn (to the front of the queue) before it kills the old instance,
//! and holds it until the new instance is admitted: what the kill frees can't go to anyone else.

use crate::{PropelError, Result};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often a waiting turn checks for a stop ([`crate::boot::stop_requested`]).
const STOP_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
struct State {
    next: u64,
    /// Tickets in turn order; the front one may admit once `busy` is clear.
    queue: VecDeque<u64>,
    /// A turn is admitting now.
    busy: bool,
    /// The front ticket is waiting for capacity (its last admission was refused).
    blocked: bool,
    /// Bumped on every release: a blocked head retries only after one.
    epoch: u64,
    /// Shutting down: every waiter fails.
    closed: bool,
}

#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<State>,
    cv: Condvar,
}

fn exhausted(why: &str) -> PropelError {
    PropelError::CapacityExhausted {
        resource: why.to_owned(),
        need: 1,
        available: 0,
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    }
}

fn shutting_down() -> PropelError {
    PropelError::DaemonUnreachable {
        host: "this daemon".into(),
        message: "it is shutting down".into(),
    }
}

/// A waiter whose operation was stopped while it queued.
fn stopped() -> PropelError {
    crate::boot::stopped("while queued for capacity")
}

fn is_capacity(e: &PropelError) -> bool {
    e.code() == propel_proto::ErrorCode::CapacityExhausted
}

impl Gate {
    pub fn new() -> Arc<Gate> {
        Arc::new(Gate::default())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits on the condvar until `deadline` (or forever), returning whether it passed. Wakes
    /// at least every [`STOP_POLL`], so a waiter notices a stop (its instance killed, the daemon
    /// shutting down).
    fn wait<'a>(&self, g: MutexGuard<'a, State>, deadline: Option<Instant>) -> (MutexGuard<'a, State>, bool) {
        let now = Instant::now();
        if deadline.is_some_and(|d| now >= d) {
            return (g, true);
        }
        let slice = deadline.map_or(STOP_POLL, |d| (d - now).min(STOP_POLL));
        let (g, _) = self.cv.wait_timeout(g, slice).unwrap_or_else(|p| p.into_inner());
        (g, deadline.is_some_and(|d| Instant::now() >= d))
    }

    /// Takes a turn: queued behind earlier ones (or at the front with `priority`), until
    /// `deadline`. Without a deadline and with a waiter blocked on capacity at the head, it
    /// fails at once with `capacity_exhausted`.
    pub fn turn(self: &Arc<Gate>, deadline: Option<Instant>, priority: bool) -> Result<Turn> {
        let mut g = self.lock();
        if g.closed {
            return Err(shutting_down());
        }
        if !priority && deadline.is_none() && g.blocked {
            return Err(exhausted(&format!(
                "capacity: {} spawn(s) are already queued for it (pass a wait_capacity_ms to queue)",
                g.queue.len()
            )));
        }
        let ticket = g.next;
        g.next += 1;
        if priority {
            g.queue.push_front(ticket);
        } else {
            g.queue.push_back(ticket);
        }
        loop {
            if g.closed {
                g.queue.retain(|&t| t != ticket);
                self.cv.notify_all();
                return Err(shutting_down());
            }
            if g.queue.front() == Some(&ticket) && !g.busy {
                g.busy = true;
                return Ok(Turn {
                    gate: self.clone(),
                    ticket,
                    deadline,
                    done: false,
                });
            }
            let (ng, passed) = self.wait(g, deadline);
            g = ng;
            let ready = g.queue.front() == Some(&ticket) && !g.busy;
            if !ready && (passed || crate::boot::stop_requested()) {
                g.queue.retain(|&t| t != ticket);
                self.cv.notify_all();
                return Err(if passed {
                    exhausted("capacity: still queued when --wait-capacity ran out")
                } else {
                    stopped()
                });
            }
        }
    }

    /// Capacity was freed (an instance ended, a slot or hot tier went back): a blocked head
    /// retries.
    pub fn released(&self) {
        let mut g = self.lock();
        g.epoch += 1;
        self.cv.notify_all();
    }

    /// Fails every waiter and every later turn (shutdown).
    pub fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        self.cv.notify_all();
    }

    /// Requests waiting for a turn or for capacity (`Health.capacity_waiters`).
    pub fn waiters(&self) -> u32 {
        let g = self.lock();
        u32::try_from(g.queue.len()).unwrap_or(u32::MAX)
    }
}

/// The right to admit, held until dropped (or [`Turn::admit`] returns).
#[derive(Debug)]
pub struct Turn {
    gate: Arc<Gate>,
    ticket: u64,
    deadline: Option<Instant>,
    done: bool,
}

impl Turn {
    /// Runs `admit` under this turn. A capacity refusal is retried after each release until the
    /// turn's deadline (none: returned at once); anything else is returned as it is. The turn
    /// ends either way.
    pub fn admit<T>(mut self, mut admit: impl FnMut() -> Result<T>) -> Result<T> {
        loop {
            let epoch = self.gate.lock().epoch;
            let r = admit();
            match r {
                Err(e) if is_capacity(&e) && self.deadline.is_some_and(|d| Instant::now() < d) => {
                    self.wait_release(epoch, e)?;
                }
                other => return other,
            }
        }
    }

    /// Lets go of `busy` while blocked (a priority turn may admit meanwhile) and waits for a
    /// release after `epoch`, then for the turn again. `last` is the refusal to return if the
    /// deadline passes first.
    fn wait_release(&mut self, epoch: u64, last: PropelError) -> Result<()> {
        let gate = self.gate.clone();
        let mut g = gate.lock();
        g.busy = false;
        g.blocked = g.queue.front() == Some(&self.ticket);
        gate.cv.notify_all();
        loop {
            let mine = g.queue.front() == Some(&self.ticket) && !g.busy;
            if !g.closed && mine && g.epoch != epoch {
                g.busy = true;
                g.blocked = false;
                return Ok(());
            }
            // While a priority turn admits, this one is still the head waiting for capacity.
            g.blocked = g.queue.front() == Some(&self.ticket);
            let passed = if g.closed {
                true
            } else {
                let (ng, passed) = gate.wait(g, self.deadline);
                g = ng;
                passed
            };
            let stop = crate::boot::stop_requested();
            if passed || stop {
                // Out of the queue without touching `busy`, which isn't ours now.
                self.done = true;
                if g.queue.front() == Some(&self.ticket) {
                    g.blocked = false;
                }
                g.queue.retain(|&t| t != self.ticket);
                gate.cv.notify_all();
                return Err(if g.closed {
                    shutting_down()
                } else if stop && !passed {
                    stopped()
                } else {
                    last
                });
            }
        }
    }

    fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let mut g = self.gate.lock();
        if g.queue.front() == Some(&self.ticket) {
            g.blocked = false;
        }
        g.queue.retain(|&t| t != self.ticket);
        g.busy = false;
        self.gate.cv.notify_all();
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests;
