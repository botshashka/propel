//! Per-key "one at a time" without a global lock held across slow work: the supervisor's
//! metadata pushes (`PUT …/metadata`) go out one per instance, in order, while one guest that
//! never answers stalls only its own instance's — never another tenant's push, reset or snap.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, MutexGuard};

/// The keys whose work is in flight.
#[derive(Debug, Default)]
pub struct InFlight {
    keys: Mutex<BTreeSet<String>>,
    done: Condvar,
}

/// The registry's lock while nothing is in flight for one key ([`InFlight::quiet`]). Holding it
/// keeps that key quiet: work only starts under it ([`Quiet::begin`]).
#[derive(Debug)]
pub struct Quiet<'a> {
    g: MutexGuard<'a, BTreeSet<String>>,
    owner: &'a InFlight,
    key: String,
}

/// Work in flight for one key; dropping it ends the work and wakes the waiters.
#[derive(Debug)]
#[must_use = "dropping it ends the work"]
pub struct Running<'a> {
    owner: &'a InFlight,
    key: String,
}

fn lock(m: &Mutex<BTreeSet<String>>) -> MutexGuard<'_, BTreeSet<String>> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl InFlight {
    pub fn new() -> InFlight {
        InFlight::default()
    }

    /// Waits until no work for `key` is in flight and returns the lock: what the caller checks
    /// or changes under it is ordered against every start and end of `key`'s work. Never waits
    /// for another key.
    pub fn quiet(&self, key: &str) -> Quiet<'_> {
        let mut g = lock(&self.keys);
        while g.contains(key) {
            g = self.done.wait(g).unwrap_or_else(|p| p.into_inner());
        }
        Quiet {
            g,
            owner: self,
            key: key.to_owned(),
        }
    }

    /// Whether work for `key` is in flight now.
    pub fn busy(&self, key: &str) -> bool {
        lock(&self.keys).contains(key)
    }
}

impl<'a> Quiet<'a> {
    /// Marks the key's work as started and releases the lock: the work runs without it.
    pub fn begin(mut self) -> Running<'a> {
        self.g.insert(self.key.clone());
        Running {
            owner: self.owner,
            key: std::mem::take(&mut self.key),
        }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        lock(&self.owner.keys).remove(&self.key);
        self.owner.done.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn a_slow_key_never_blocks_another() {
        let f = Arc::new(InFlight::new());
        let running = f.quiet("a").begin();
        assert!(f.busy("a") && !f.busy("b"));
        // Another instance's push (or freeze) goes straight through while `a` is on the wire.
        let t = Instant::now();
        let b = f.quiet("b").begin();
        assert!(t.elapsed() < Duration::from_millis(100));
        drop(b);
        drop(running);
        assert!(!f.busy("a"));
    }

    #[test]
    fn the_same_key_waits_for_its_work_to_end() {
        let f = Arc::new(InFlight::new());
        let running = f.quiet("a").begin();
        let got = Arc::new(AtomicBool::new(false));
        let (f2, got2) = (f.clone(), got.clone());
        let waiter = std::thread::spawn(move || {
            let _q = f2.quiet("a");
            got2.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!got.load(Ordering::SeqCst), "it waited for the push in flight");
        drop(running);
        waiter.join().unwrap();
        assert!(got.load(Ordering::SeqCst));
    }

    #[test]
    fn a_panicking_worker_still_ends_its_work() {
        let f = Arc::new(InFlight::new());
        let f2 = f.clone();
        let _ = std::thread::spawn(move || {
            let _r = f2.quiet("a").begin();
            panic!("boom");
        })
        .join();
        assert!(!f.busy("a"));
        drop(f.quiet("a"));
    }
}
