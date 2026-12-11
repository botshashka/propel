//! The daemon's slot pool: the network slots its instances restore in, locked for the daemon's
//! whole life, each with its host ports bound (the forwarder) and its netns built ahead of time.
//!
//! A spawn's admission [`SlotPool::lease`]s a slot: the first free one, built already (a cold
//! one is built on the spot), with its egress route switched only when it differs from the last
//! lease's. Building a slot is ~10 `ip`/`iptables` commands (tens of ms each), so the pool builds
//! every slot in the background at startup ([`SlotPool::warm`]) and keeps them across leases:
//! between two leases a slot only forgets the previous guest's connections (`conntrack -F`).
//! The pool's size is the daemon's instance cap (`propel serve --max-instances`): a spawn that
//! finds every slot leased is `capacity_exhausted`.
//!
//! `reset` keeps an instance's address: it [`SlotPool::reserve`]s the slot for the new instance
//! before it kills the old one, so the slot it frees goes to nobody else — only while the old
//! instance still holds it. A zero-kick reset also drains the [`Reserved::gate`] and hands it
//! off: the old instance's release then leaves the players' reconnects held for the new one
//! (`daemon::handoff`), and a reservation that lapses unused idles a hand-off nobody took.

use crate::net::forward::{Forwarder, GateHandle};
use crate::net::slots::{MAX_SLOTS, Slot, SlotLock, SlotManager, SlotNet};
use crate::setup::Runner;
use crate::{PropelError, Result};
use propel_proto::guest::LaunchEgress;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub use crate::boot::SlotRelease;

/// How the pool finds and builds its slots.
pub struct PoolConfig {
    pub net: SlotNet,
    /// Slots to hold: the daemon's instance cap.
    pub size: usize,
    /// Where slot locks live (shared with builds' boots, which skip the pool's slots).
    pub lock_dir: PathBuf,
    /// Where slot netns appear (`/run/netns`): a slot whose netns vanished is rebuilt.
    pub netns_dir: PathBuf,
    /// The forwarders' address (`127.0.0.1`).
    pub bind: Ipv4Addr,
    pub runner: Arc<dyn Runner + Send + Sync>,
}

impl std::fmt::Debug for PoolConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolConfig")
            .field("net", &self.net)
            .field("size", &self.size)
            .field("lock_dir", &self.lock_dir)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Built {
    No,
    Warming,
    Yes,
}

#[derive(Debug)]
struct Entry {
    slot: Slot,
    _lock: SlotLock,
    /// `None` while leased (the instance holds it).
    forwarder: Option<Forwarder>,
    /// The forwarder's gate, leased or not (a reset drains it).
    gate: GateHandle,
    leased: bool,
    /// The instance holding the lease.
    leased_by: Option<String>,
    built: Built,
    /// The egress route the slot has now; `None` when unknown (rebuilt or a switch failed).
    egress: Option<LaunchEgress>,
    /// Only this instance may lease it (a reset keeps its address).
    reserved_for: Option<String>,
}

#[derive(Debug, Default)]
struct Inner {
    entries: Vec<Entry>,
    closed: bool,
    host_nat: bool,
}

pub struct SlotPool {
    cfg: PoolConfig,
    inner: Mutex<Inner>,
    cv: Condvar,
    on_release: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for SlotPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotPool")
            .field("cfg", &self.cfg)
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// What a lease asks for.
#[derive(Debug, Clone, Copy)]
pub struct LeaseRequest<'a> {
    /// A specific slot (a reset's), else the first free one.
    pub want: Option<u16>,
    /// The instance it is for (a reserved slot goes only to its instance, which may lease it
    /// again — a retry — until it drops the [`Reserved`]).
    pub id: &'a str,
    pub egress: LaunchEgress,
}

/// A leased slot: netns built, egress set, forwarder bound and idle. Dropped unused, it goes
/// back to the pool.
pub struct Lease {
    pub slot: Slot,
    pool: Arc<SlotPool>,
    index: usize,
    forwarder: Option<Forwarder>,
    release: Option<SlotRelease>,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("slot", &self.slot.n)
            .finish_non_exhaustive()
    }
}

impl Lease {
    /// The slot, its forwarder, and what hands both back.
    pub fn into_parts(mut self) -> (Slot, Forwarder, SlotRelease) {
        let f = self.forwarder.take().expect("a lease holds its forwarder");
        let r = self.release.take().expect("a lease holds its release");
        (self.slot, f, r)
    }
}

impl Drop for Lease {
    /// Unused: back to the pool without a release notice — the admission that leased it is
    /// the one that failed, and no one else is admitting meanwhile (the gate's turn), so nothing
    /// changed for the waiters.
    fn drop(&mut self) {
        if self.release.take().is_some() {
            self.pool.give_back(self.index, self.forwarder.take(), false);
        }
    }
}

/// A slot reserved for one instance; dropped before that instance leased it, the reservation
/// lapses.
#[derive(Debug)]
pub struct Reserved {
    pool: Arc<SlotPool>,
    pub slot: u16,
    /// The slot's gate, as it was when reserved (for a reset to drain).
    pub gate: GateHandle,
    id: String,
}

impl Drop for Reserved {
    /// Lapses: a hand-off its instance never took (it failed, or never started) is idled under
    /// the pool lock, before anyone else can lease the slot and splice the held clients into
    /// another server.
    fn drop(&mut self) {
        let mut g = self.pool.lock();
        if let Some(e) = g.entries.iter_mut().find(|e| e.slot.n == self.slot)
            && e.reserved_for.as_deref() == Some(self.id.as_str())
        {
            e.gate.cancel_hand_off();
            e.reserved_for = None;
            drop(g);
            self.pool.cv.notify_all();
            (self.pool.on_release)();
        }
    }
}

enum Pick {
    Take(usize),
    Wait,
    Fail(PropelError),
}

fn shutting_down() -> PropelError {
    PropelError::DaemonUnreachable {
        host: "this daemon".into(),
        message: "it is shutting down".into(),
    }
}

impl SlotPool {
    /// Locks the first `cfg.size` slots that are free — not locked by a build, their host ports
    /// not held by anything else — and binds their forwarders. Fewer than `size` when the slot
    /// range runs out; [`SlotPool::size`] says how many.
    pub fn open(cfg: PoolConfig, on_release: Box<dyn Fn() + Send + Sync>) -> Result<Arc<SlotPool>> {
        let mut entries = Vec::new();
        for n in 0..MAX_SLOTS {
            if entries.len() >= cfg.size {
                break;
            }
            let Ok(slot) = cfg.net.slot(n) else {
                break;
            };
            let lock = match slot.lock(&cfg.lock_dir) {
                Ok(l) => l,
                Err(PropelError::InUse { .. }) => continue,
                Err(e) => return Err(e),
            };
            let forwarder = match Forwarder::bind_game(cfg.bind, &slot.host_ports()) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(e) => return Err(PropelError::Internal(format!("forwarder: {e}"))),
            };
            entries.push(Entry {
                slot,
                _lock: lock,
                gate: forwarder.handle(),
                forwarder: Some(forwarder),
                leased: false,
                leased_by: None,
                built: Built::No,
                egress: None,
                reserved_for: None,
            });
        }
        Ok(Arc::new(SlotPool {
            cfg,
            inner: Mutex::new(Inner {
                entries,
                ..Inner::default()
            }),
            cv: Condvar::new(),
            on_release,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn mgr(&self) -> SlotManager<'_> {
        SlotManager {
            net: self.cfg.net,
            runner: &*self.cfg.runner,
        }
    }

    /// Slots the pool holds.
    pub fn size(&self) -> usize {
        self.lock().entries.len()
    }

    /// Slots free to lease now.
    pub fn free(&self) -> usize {
        self.lock()
            .entries
            .iter()
            .filter(|e| !e.leased && e.reserved_for.is_none())
            .count()
    }

    /// The slot numbers the pool holds.
    pub fn slots(&self) -> Vec<u16> {
        self.lock().entries.iter().map(|e| e.slot.n).collect()
    }

    /// Builds every free, cold slot's netns in parallel; leases wait for a slot being built
    /// rather than build it twice. Returns once all are built (run it on a thread of its own).
    pub fn warm(&self) {
        let todo: Vec<(usize, Slot)> = {
            let mut g = self.lock();
            g.entries
                .iter_mut()
                .enumerate()
                .filter(|(_, e)| !e.leased && e.built == Built::No)
                .map(|(i, e)| {
                    e.built = Built::Warming;
                    (i, e.slot)
                })
                .collect()
        };
        std::thread::scope(|s| {
            for (i, slot) in todo {
                s.spawn(move || {
                    let ok = self.mgr().ensure(&slot).is_ok();
                    let mut g = self.lock();
                    let e = &mut g.entries[i];
                    e.built = if ok { Built::Yes } else { Built::No };
                    e.egress = ok.then_some(LaunchEgress::None);
                    drop(g);
                    self.cv.notify_all();
                });
            }
        });
    }

    fn pick(g: &Inner, r: &LeaseRequest<'_>) -> Pick {
        if let Some(n) = r.want {
            let Some(i) = g.entries.iter().position(|e| e.slot.n == n) else {
                return Pick::Fail(PropelError::InvalidArgument(format!(
                    "slot {n} is not one of this daemon's slots"
                )));
            };
            let e = &g.entries[i];
            let mine = e.reserved_for.as_deref() == Some(r.id);
            if e.reserved_for.is_some() && !mine || e.leased && !mine {
                return Pick::Fail(PropelError::InUse {
                    kind: crate::net::slots::SLOT_KIND.into(),
                    id: n.to_string(),
                    dependents: vec![
                        e.reserved_for
                            .clone()
                            .unwrap_or_else(|| "another instance".into()),
                    ],
                });
            }
            return if e.leased || e.built == Built::Warming {
                Pick::Wait
            } else {
                Pick::Take(i)
            };
        }
        let open = |e: &Entry| !e.leased && e.reserved_for.is_none();
        let best = g
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| open(e) && e.built != Built::Warming)
            .min_by_key(|(_, e)| (e.built != Built::Yes, e.slot.n));
        match best {
            Some((i, _)) => Pick::Take(i),
            None if g.entries.iter().any(|e| open(e) && e.built == Built::Warming) => Pick::Wait,
            None => Pick::Fail(PropelError::CapacityExhausted {
                resource: format!(
                    "instances: all {} of this daemon's slots are in use (propel serve --max-instances)",
                    g.entries.len()
                ),
                need: 1,
                available: 0,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            }),
        }
    }

    fn set(&self, i: usize, built: Built, egress: Option<LaunchEgress>) {
        let mut g = self.lock();
        g.entries[i].built = built;
        g.entries[i].egress = egress;
    }

    /// Leases a slot (see the module docs): built, `req.egress` set, its forwarder idle (or
    /// holding a reset's hand-off).
    pub fn lease(self: &Arc<Self>, req: &LeaseRequest<'_>) -> Result<Lease> {
        let mut g = self.lock();
        let i = loop {
            if g.closed {
                return Err(shutting_down());
            }
            match Self::pick(&g, req) {
                Pick::Take(i) => break i,
                Pick::Wait if crate::boot::stop_requested() => {
                    return Err(crate::boot::stopped("while waiting for a network slot"));
                }
                Pick::Wait => {
                    g = self
                        .cv
                        .wait_timeout(g, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
                Pick::Fail(e) => return Err(e),
            }
        };
        let e = &mut g.entries[i];
        e.leased = true;
        e.leased_by = Some(req.id.to_owned());
        let (slot, built, mut egress) = (e.slot, e.built, e.egress);
        let forwarder = e.forwarder.take();
        drop(g);
        let pool = self.clone();
        let lease = Lease {
            slot,
            pool: self.clone(),
            index: i,
            forwarder,
            release: Some(Box::new(move |f| pool.give_back(i, f, true))),
        };
        let mgr = self.mgr();
        if built != Built::Yes || !self.cfg.netns_dir.join(slot.netns()).exists() {
            self.set(i, Built::No, None);
            mgr.ensure(&slot)?;
            egress = Some(LaunchEgress::None);
            self.set(i, Built::Yes, egress);
        }
        if egress != Some(req.egress) {
            if req.egress == LaunchEgress::Nat {
                self.ensure_host_nat(&mgr)?;
            }
            self.set(i, Built::Yes, None);
            mgr.route_egress(&slot, req.egress)?;
            self.set(i, Built::Yes, Some(req.egress));
        }
        if lease.forwarder.is_none() {
            return Err(PropelError::Internal(format!(
                "slot {}'s forwarder is gone (its host ports could not be bound again)",
                slot.n
            )));
        }
        Ok(lease)
    }

    /// The host side of `nat` egress, once per daemon.
    fn ensure_host_nat(&self, mgr: &SlotManager<'_>) -> Result<()> {
        if self.lock().host_nat {
            return Ok(());
        }
        mgr.ensure_host_nat()?;
        self.lock().host_nat = true;
        Ok(())
    }

    /// A lease ended: the slot forgets its guest's connections and is free again (or kept for
    /// the instance it is reserved for).
    fn give_back(&self, i: usize, f: Option<Forwarder>, notify: bool) {
        let (slot, built) = {
            let g = self.lock();
            (g.entries[i].slot, g.entries[i].built)
        };
        if built == Built::Yes {
            self.mgr().release(&slot);
        }
        let f = f.or_else(|| Forwarder::bind_game(self.cfg.bind, &slot.host_ports()).ok());
        let mut g = self.lock();
        let e = &mut g.entries[i];
        if let Some(f) = f {
            // Idle, unless a reset handed its held connections to the slot's next instance.
            f.release();
            e.gate = f.handle();
            e.forwarder = Some(f);
        }
        // A slot whose host ports could not be bound again stays leased: lost until restart.
        e.leased = e.forwarder.is_none();
        if !e.leased {
            e.leased_by = None;
        }
        drop(g);
        self.cv.notify_all();
        if notify {
            (self.on_release)();
        }
    }

    /// Keeps slot `n` (leased by `from`, an instance about to be killed) for instance `id`
    /// alone. Refused when another reservation holds it, or another instance leased it since
    /// (`from` died, and a spawn took its slot): a reset must never drain someone else's gate.
    pub fn reserve(self: &Arc<Self>, n: u16, id: &str, from: &str) -> Result<Reserved> {
        let mut g = self.lock();
        let e = g.entries.iter_mut().find(|e| e.slot.n == n).ok_or_else(|| {
            PropelError::InvalidArgument(format!("slot {n} is not one of this daemon's slots"))
        })?;
        let holder = match (&e.reserved_for, &e.leased_by) {
            (Some(other), _) => Some(other.clone()),
            (None, Some(by)) if e.leased && by != from => Some(by.clone()),
            _ => None,
        };
        if let Some(other) = holder {
            return Err(PropelError::InUse {
                kind: crate::net::slots::SLOT_KIND.into(),
                id: n.to_string(),
                dependents: vec![other],
            });
        }
        e.reserved_for = Some(id.to_owned());
        Ok(Reserved {
            pool: self.clone(),
            slot: n,
            gate: e.gate.clone(),
            id: id.to_owned(),
        })
    }

    /// Refuses every later lease (shutdown); a lease waiting for a slot fails.
    pub fn close(&self) {
        self.lock().closed = true;
        self.cv.notify_all();
    }

    /// Tears down every slot not leased and unbinds its ports (the last step of a shutdown,
    /// once every instance is gone). The slot locks go with the pool.
    pub fn teardown(&self) {
        let free: Vec<(Slot, Built, Option<Forwarder>)> = {
            let mut g = self.lock();
            g.closed = true;
            g.entries
                .iter_mut()
                .filter(|e| !e.leased)
                .map(|e| {
                    let built = std::mem::replace(&mut e.built, Built::No);
                    e.leased = true;
                    (e.slot, built, e.forwarder.take())
                })
                .collect()
        };
        let mgr = self.mgr();
        for (slot, built, f) in free {
            drop(f);
            if built != Built::No || self.cfg.netns_dir.join(slot.netns()).exists() {
                mgr.teardown(&slot);
            }
        }
        self.cv.notify_all();
    }
}

#[cfg(test)]
mod tests;
