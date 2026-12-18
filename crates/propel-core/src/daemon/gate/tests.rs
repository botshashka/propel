use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// A pool of `n` units: admission takes one or fails for capacity.
struct Units(AtomicU32);

impl Units {
    fn new(n: u32) -> Arc<Units> {
        Arc::new(Units(AtomicU32::new(n)))
    }
    fn take(&self) -> Result<()> {
        self.0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
            .map(drop)
            .map_err(|_| short())
    }
    fn give(&self, gate: &Gate) {
        self.0.fetch_add(1, Ordering::SeqCst);
        gate.released();
    }
}

/// A refusal as an admission words it: 1024 pages short.
fn short() -> PropelError {
    PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: "2 MiB hugepages".into(),
        need: 1024,
        available: 300,
        retry_after_s: 2,
    }
}

fn soon(ms: u64) -> Option<Instant> {
    Some(Instant::now() + Duration::from_millis(ms))
}

fn code(r: &Result<()>) -> Option<propel_proto::ErrorCode> {
    r.as_ref().err().map(PropelError::code)
}

/// Waits until `cond` holds (a thread reached its wait).
fn until(cond: impl Fn() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(5), "timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn turns_admit_one_at_a_time_and_refusals_without_a_deadline_fail_at_once() {
    let g = Gate::new();
    let u = Units::new(1);
    g.turn(None, false).unwrap().admit(|| u.take()).unwrap();
    assert_eq!(g.waiters(), 0, "a finished turn leaves the queue");
    let t = Instant::now();
    let r = g.turn(None, false).unwrap().admit(|| u.take());
    assert_eq!(code(&r), Some(propel_proto::ErrorCode::CapacityExhausted));
    assert!(t.elapsed() < Duration::from_millis(100));
    // Other errors pass through, deadline or not.
    let r: Result<()> = g
        .turn(soon(1000), false)
        .unwrap()
        .admit(|| Err(PropelError::Internal("boom".into())));
    assert_eq!(code(&r), Some(propel_proto::ErrorCode::Internal));
    assert_eq!(g.waiters(), 0);
}

#[test]
fn a_blocked_head_retries_after_a_release_and_others_queue_or_fail_fast() {
    let g = Gate::new();
    let u = Units::new(0);
    let order = Arc::new(Mutex::new(Vec::new()));
    // The head: waits for capacity.
    let head = {
        let (g, u, order) = (g.clone(), u.clone(), order.clone());
        std::thread::spawn(move || {
            let r = g.turn(soon(5000), false).unwrap().admit(|| u.take());
            order.lock().unwrap().push("head");
            r
        })
    };
    until(|| g.lock().blocked == 1);
    // No deadline while the head is blocked: refused at once, without queueing.
    let e = g.turn(None, false).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("already queued"), "{e}");
    // With a deadline: queued behind the head.
    let second = {
        let (g, u, order) = (g.clone(), u.clone(), order.clone());
        std::thread::spawn(move || {
            let r = g.turn(soon(5000), false).unwrap().admit(|| u.take());
            order.lock().unwrap().push("second");
            r
        })
    };
    until(|| g.waiters() == 2);
    // One unit: the head (first in line) gets it, then the second still waits.
    u.give(&g);
    head.join().unwrap().unwrap();
    until(|| g.lock().blocked == 1 && g.waiters() == 1);
    u.give(&g);
    second.join().unwrap().unwrap();
    assert_eq!(*order.lock().unwrap(), ["head", "second"]);
    assert_eq!(g.waiters(), 0);
    assert!(g.lock().blocked == 0 && !g.lock().busy);
}

#[test]
fn a_priority_turn_admits_ahead_of_a_blocked_head() {
    let g = Gate::new();
    let u = Units::new(0);
    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(soon(5000), false).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    // A reset: its turn first; it frees a unit and takes it back under the same turn.
    let t = g.turn(None, true).unwrap();
    // The head is still waiting behind it: a request without a deadline fails fast rather
    // than queue behind both.
    let e = g.turn(None, false).unwrap_err();
    assert!(e.to_string().contains("already queued"), "{e}");
    u.give(&g);
    t.admit(|| u.take()).unwrap();
    // The head is still blocked: nothing was left for it.
    until(|| g.lock().blocked == 1 && !g.lock().busy);
    u.give(&g);
    head.join().unwrap().unwrap();
}

#[test]
fn deadlines_end_the_wait_whether_blocked_or_queued() {
    let g = Gate::new();
    let u = Units::new(0);
    let t = Instant::now();
    let r = g.turn(soon(60), false).unwrap().admit(|| u.take());
    assert_eq!(code(&r), Some(propel_proto::ErrorCode::CapacityExhausted));
    assert!(t.elapsed() >= Duration::from_millis(60));
    assert_eq!(g.waiters(), 0);
    assert_eq!(g.lock().blocked, 0);

    // Queued behind a busy turn past its deadline.
    let held = g.turn(None, false).unwrap();
    let e = g.turn(soon(30), false).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("still queued"), "{e}");
    drop(held);
    assert_eq!(g.waiters(), 0);
    // A release during the attempt is not missed: the retry is immediate.
    let u2 = Units::new(0);
    let tries = AtomicU32::new(0);
    g.turn(soon(5000), false)
        .unwrap()
        .admit(|| {
            if tries.fetch_add(1, Ordering::SeqCst) == 0 {
                u2.give(&g);
                return Err(short());
            }
            u2.take()
        })
        .unwrap();
}

#[test]
fn closing_fails_waiters_and_later_turns() {
    let g = Gate::new();
    let u = Units::new(0);
    let blocked = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(soon(10_000), false).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    let queued = {
        let g = g.clone();
        std::thread::spawn(move || g.turn(soon(10_000), false).map(drop))
    };
    until(|| g.waiters() == 2);
    g.close();
    for r in [blocked.join().unwrap(), queued.join().unwrap()] {
        assert_eq!(code(&r), Some(propel_proto::ErrorCode::DaemonUnreachable));
    }
    assert_eq!(
        g.turn(None, false).unwrap_err().code(),
        propel_proto::ErrorCode::DaemonUnreachable
    );
    assert_eq!(g.waiters(), 0);
}

#[test]
fn a_stopped_waiter_leaves_the_queue_either_way() {
    let gate = Gate::new();
    let units = Units::new(0);
    // Waiting for its turn (another holds it), then stopped.
    let held = gate.turn(None, false).unwrap();
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (g, f) = (gate.clone(), flag.clone());
    let t = std::thread::spawn(move || crate::boot::with_cancel(f, || g.turn(soon(5_000), false).map(drop)));
    until(|| gate.waiters() == 2);
    flag.store(true, Ordering::SeqCst);
    let e = t.join().unwrap().unwrap_err();
    assert!(e.to_string().contains("while queued for capacity"), "{e}");
    assert_eq!(gate.waiters(), 1);
    drop(held);
    // Blocked on capacity, then stopped.
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (g, f, u) = (gate.clone(), flag.clone(), units.clone());
    let t = std::thread::spawn(move || {
        crate::boot::with_cancel(f, || {
            g.turn(soon(5_000), false).and_then(|t| t.admit(|| u.take()))
        })
    });
    until(|| gate.lock().blocked == 1);
    flag.store(true, Ordering::SeqCst);
    let e = t.join().unwrap().unwrap_err();
    assert!(e.to_string().contains("while queued for capacity"), "{e}");
    assert_eq!(gate.waiters(), 0);
    assert_eq!(gate.lock().blocked, 0);
    gate.turn(None, false).unwrap().admit(|| Ok(())).unwrap();
}

/// A request that fails while queued (its deadline passed, or it had none) is told what the
/// blocked request ahead of it is short of, in that one's unit; with nobody blocked, that it never
/// got a turn. The shortfall goes with the last blocked turn.
#[test]
fn a_refusal_while_queued_names_the_shortfall_of_the_request_ahead() {
    let g = Gate::new();
    let u = Units::new(0);
    // Behind a turn that is only busy: no shortfall to name.
    let held = g.turn(None, false).unwrap();
    let e = g.turn(soon(20), false).unwrap_err();
    let PropelError::CapacityExhausted {
        unit,
        need,
        available,
        ..
    } = &e
    else {
        panic!("{e}")
    };
    assert_eq!((unit.as_str(), *need, *available), ("instances", 1, 0), "{e}");
    drop(held);

    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(soon(5000), false).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    for e in [
        g.turn(soon(30), false).unwrap_err(),
        g.turn(None, false).unwrap_err(),
    ] {
        let PropelError::CapacityExhausted {
            unit,
            need,
            available,
            resource,
            ..
        } = &e
        else {
            panic!("{e}")
        };
        assert_eq!((unit.as_str(), *need, *available), ("pages", 1024, 300), "{e}");
        assert!(resource.starts_with("2 MiB hugepages ("), "{e}");
        assert!(resource.contains("the request ahead of it waits for this"), "{e}");
        assert!(
            e.to_string().contains("still queued") || e.to_string().contains("already queued"),
            "{e}"
        );
    }
    // A priority turn blocked in front of it, short of something else: those queued behind
    // both are told of the first one in the queue's order.
    let other = PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: "checkpoint staging RAM".into(),
        need: 4096,
        available: 1000,
        retry_after_s: 2,
    };
    let ahead = {
        let (g, other) = (g.clone(), other.clone());
        std::thread::spawn(move || {
            g.turn(soon(150), true)
                .unwrap()
                .admit(|| Err::<(), _>(other.clone()))
        })
    };
    until(|| g.lock().blocked == 2);
    let e = g.turn(None, false).unwrap_err();
    assert!(
        e.to_string()
            .starts_with("capacity exhausted: checkpoint staging RAM ("),
        "{e}"
    );
    // It gives up: the spawn's shortfall is the first one again.
    assert_eq!(ahead.join().unwrap().unwrap_err(), other);
    let e = g.turn(None, false).unwrap_err();
    assert!(
        e.to_string().starts_with("capacity exhausted: 2 MiB hugepages ("),
        "{e}"
    );
    u.give(&g);
    head.join().unwrap().unwrap();
    assert!(g.lock().short.is_empty(), "gone with the blocked turns");
}
