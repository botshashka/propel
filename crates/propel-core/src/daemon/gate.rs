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
//! A request refused while others wait is told what the one ahead of it is short of
//! (`resource`, `unit`, `need`, `available` of its last refusal), not that it is short itself.
//!
//! A request waiting for its turn must hold nothing the head of the queue needs: the head waits
//! for capacity that only a release frees, and nothing behind it moves until the head does. A
//! spawn lets its snapshot's hot tier go before it queues (`snapshots::pin_hot` pins it again
//! once admitted) and wakes a blocked head as it does ([`Gate::released`]).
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
    /// Turns waiting for capacity (their last admission was refused). Usually the head; a
    /// priority turn (a reset) may queue in front of it meanwhile, and may itself wait.
    blocked: u32,
    /// Bumped on every release: a blocked head retries only after one.
    epoch: u64,
    /// The last refusal of a blocked turn: what a request failing while queued behind it is
    /// told it waits for. Cleared once no turn is blocked.
    short: Option<Short>,
    /// Shutting down: every waiter fails.
    closed: bool,
}

impl State {
    /// A blocked turn retries or leaves; the last one takes its shortfall with it.
    fn unblock(&mut self) {
        self.blocked -= 1;
        if self.blocked == 0 {
            self.short = None;
        }
    }
}

#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<State>,
    cv: Condvar,
}

/// A blocked turn's shortfall, as its refusal named it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Short {
    resource: String,
    unit: String,
    need: u64,
    available: u64,
}

impl Short {
    fn of(e: &PropelError) -> Option<Short> {
        match e {
            PropelError::CapacityExhausted {
                resource,
                unit,
                need,
                available,
                ..
            } => Some(Short {
                resource: resource.clone(),
                unit: unit.clone(),
                need: *need,
                available: *available,
            }),
            _ => None,
        }
    }
}

/// A request refused while queued (`why`): the shortfall of the blocked turn ahead of it when
/// there is one (`ahead`), else a turn it never got (`instances`: 1 needed, 0 available).
fn exhausted(why: &str, ahead: Option<&Short>) -> PropelError {
    let (resource, unit, need, available) = match ahead {
        Some(s) => (
            format!("{} ({why}; the request ahead of it waits for this)", s.resource),
            s.unit.clone(),
            s.need,
            s.available,
        ),
        None => (format!("capacity: {why}"), "instances".to_owned(), 1, 0),
    };
    PropelError::CapacityExhausted {
        unit,
        resource,
        need,
        available,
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
    /// `deadline`. Without a deadline and with any turn blocked on capacity (at the head, or
    /// behind a priority turn), it fails at once with `capacity_exhausted`.
    pub fn turn(self: &Arc<Gate>, deadline: Option<Instant>, priority: bool) -> Result<Turn> {
        let mut g = self.lock();
        if g.closed {
            return Err(shutting_down());
        }
        if !priority && deadline.is_none() && g.blocked > 0 {
            return Err(exhausted(
                &format!(
                    "{} request(s) are already queued for it: queue behind them with --wait-capacity DUR",
                    g.queue.len()
                ),
                g.short.as_ref(),
            ));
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
                    exhausted("still queued when --wait-capacity ran out", g.short.as_ref())
                } else {
                    stopped()
                });
            }
        }
    }

    /// Capacity was freed (an instance ended, a slot or hot tier went back, a queued spawn let its
    /// hot tier go): a blocked head retries.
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
        // Blocked for the whole wait, even while a priority turn stands in front of it: a
        // request without a deadline must still fail fast rather than queue behind it.
        g.blocked += 1;
        if let Some(s) = Short::of(&last) {
            g.short = Some(s);
        }
        gate.cv.notify_all();
        loop {
            let mine = g.queue.front() == Some(&self.ticket) && !g.busy;
            if !g.closed && mine && g.epoch != epoch {
                g.busy = true;
                g.unblock();
                return Ok(());
            }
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
                g.unblock();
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
