use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Records every command line; `ip netns add/del` create and remove the netns marker file, and
/// a line containing any of `fail` (or starting with one marked `^`) fails.
#[derive(Debug, Default)]
struct Fake {
    netns: PathBuf,
    log: Mutex<Vec<String>>,
    fail: Mutex<Vec<String>>,
}

impl Runner for Fake {
    fn run(&self, argv: &[&str]) -> Result<()> {
        let line = argv.join(" ");
        self.log.lock().unwrap().push(line.clone());
        let hit = |f: &String| match f.strip_prefix('^') {
            Some(p) => line.starts_with(p),
            None => line.contains(f.as_str()),
        };
        if self.fail.lock().unwrap().iter().any(hit) {
            return Err(PropelError::Internal(format!("{line} failed")));
        }
        match argv {
            ["ip", "netns", "add", ns] => std::fs::write(self.netns.join(ns), "").unwrap(),
            ["ip", "netns", "del", ns] => {
                let _ = std::fs::remove_file(self.netns.join(ns));
            }
            _ => {}
        }
        Ok(())
    }
}

impl Fake {
    fn count(&self, needle: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }

    fn starting(&self, prefix: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with(prefix))
            .count()
    }

    fn clear(&self) {
        self.log.lock().unwrap().clear();
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    lock_dir: PathBuf,
    runner: Arc<Fake>,
    released: Arc<AtomicUsize>,
    net: SlotNet,
}

/// Fixtures per test binary: [`port_base_of`] fails past it rather than reuse a live range.
const FIXTURES: u16 = 15;

/// Fixture `k`'s port base in a process with id `pid`: 400 ports (20 slots) each, all in
/// 20000–31999, below Linux's ephemeral range (32768–60999). A fixture port in that range could
/// already be some other test's `bind(:0)` or outgoing connection, and the pool would open
/// without that slot. Two halves of [`FIXTURES`], picked by pid, for binaries side by side.
fn port_base_of(pid: u32, k: u16) -> u16 {
    assert!(
        k < FIXTURES,
        "more than {FIXTURES} pool fixtures: give port_base_of more room"
    );
    20_000 + (pid % 2) as u16 * 6_000 + k * 400
}

/// The next fixture's port base.
fn port_base() -> u16 {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    port_base_of(std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst) as u16)
}

#[test]
fn fixture_ports_stay_below_the_ephemeral_range_and_apart() {
    let mut bases: Vec<u16> = (0..2)
        .flat_map(|pid| (0..FIXTURES).map(move |k| port_base_of(pid, k)))
        .collect();
    for b in &bases {
        assert!((20_000..=32_000 - 400).contains(b), "{b}");
    }
    bases.sort_unstable();
    assert!(bases.windows(2).all(|w| w[1] - w[0] >= 400), "{bases:?}");
    assert!(std::panic::catch_unwind(|| port_base_of(1, FIXTURES)).is_err());
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let netns = dir.path().join("netns");
        std::fs::create_dir_all(&netns).unwrap();
        Fx {
            lock_dir: dir.path().join("slots"),
            runner: Arc::new(Fake {
                netns,
                ..Fake::default()
            }),
            released: Arc::new(AtomicUsize::new(0)),
            net: SlotNet {
                port_base: port_base(),
                ..SlotNet::default()
            },
            _dir: dir,
        }
    }

    fn open(&self, size: usize) -> Arc<SlotPool> {
        let released = self.released.clone();
        SlotPool::open(
            PoolConfig {
                net: self.net,
                size,
                lock_dir: self.lock_dir.clone(),
                netns_dir: self.runner.netns.clone(),
                bind: Ipv4Addr::LOCALHOST,
                runner: self.runner.clone(),
            },
            Box::new(move || {
                released.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap()
    }

    fn netns(&self, n: u16) -> bool {
        self.runner.netns.join(format!("propel-s{n}")).exists()
    }
}

fn req(id: &str) -> LeaseRequest<'_> {
    LeaseRequest {
        want: None,
        id,
        egress: LaunchEgress::None,
    }
}

#[test]
fn the_pool_skips_slots_held_elsewhere_and_binds_the_rest() {
    let fx = Fx::new();
    // Slot 0 is a build's; slot 1's first host port is someone else's.
    let s0 = fx.net.slot(0).unwrap().lock(&fx.lock_dir).unwrap();
    let s1 = fx.net.slot(1).unwrap();
    let busy = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, s1.host_port(0))).unwrap();
    let pool = fx.open(2);
    assert_eq!(pool.slots(), vec![2, 3]);
    assert_eq!((pool.size(), pool.free()), (2, 2));
    // Its ports are bound (refused while idle) and its slots locked against builds.
    assert!(
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, fx.net.slot(2).unwrap().host_port(0))).is_err()
    );
    assert!(matches!(
        fx.net.slot(3).unwrap().lock(&fx.lock_dir),
        Err(PropelError::InUse { .. })
    ));
    drop((s0, busy));
    assert!(format!("{pool:?}").contains("SlotPool"));
}

#[test]
fn warming_builds_every_slot_and_a_lease_reuses_it() {
    let fx = Fx::new();
    let pool = fx.open(2);
    pool.warm();
    assert!(fx.netns(0) && fx.netns(1));
    assert_eq!(fx.runner.count("netns add"), 2);
    fx.runner.clear();

    let a = pool.lease(&req("ins_a")).unwrap();
    assert_eq!(a.slot.n, 0);
    assert_eq!(fx.runner.count("netns add"), 0, "built already");
    assert_eq!(fx.runner.count("route"), 0, "egress none is how a slot is built");
    assert_eq!(pool.free(), 1);
    assert!(format!("{a:?}").contains("slot: 0"));
    let (slot, f, release) = a.into_parts();
    assert_eq!(slot.n, 0);
    f.starting(std::time::Instant::now() + Duration::from_secs(1));
    release(Some(f));
    assert_eq!(fx.runner.count("conntrack -F"), 1, "the next guest starts clean");
    assert_eq!(fx.released.load(Ordering::SeqCst), 1);
    assert_eq!(pool.free(), 2);
    // A lease dropped unused goes back too, quietly: its admission is the one that failed.
    drop(pool.lease(&req("ins_b")).unwrap());
    assert_eq!(fx.released.load(Ordering::SeqCst), 1);
    assert_eq!(pool.free(), 2);
}

#[test]
fn a_cold_or_vanished_slot_is_built_on_lease_and_egress_switches_only_on_change() {
    let fx = Fx::new();
    let pool = fx.open(1);
    let nat = LeaseRequest {
        egress: LaunchEgress::Nat,
        ..req("ins_a")
    };
    let a = pool.lease(&nat).unwrap();
    assert!(fx.netns(0), "built on the spot");
    assert_eq!(fx.runner.starting("sysctl"), 1, "host nat once");
    assert_eq!(fx.runner.count("route replace default"), 1);
    drop(a);
    fx.runner.clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(fx.runner.count("route"), 0, "unchanged");
    std::fs::remove_file(fx.runner.netns.join("propel-s0")).unwrap();
    fx.runner.clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(fx.runner.count("netns add"), 1, "vanished: rebuilt");
    assert_eq!(fx.runner.starting("sysctl"), 0, "host nat is in place");
    assert_eq!(fx.runner.count("route replace default"), 1);
    fx.runner.clear();
    drop(pool.lease(&req("ins_c")).unwrap());
    assert_eq!(fx.runner.count("route flush"), 1);
}

#[test]
fn a_failed_build_or_egress_switch_leaves_the_slot_free_and_unknown() {
    let fx = Fx::new();
    let pool = fx.open(1);
    fx.runner.fail.lock().unwrap().push("netns add".into());
    pool.warm();
    assert!(!fx.netns(0));
    let e = pool.lease(&req("ins_a")).unwrap_err();
    assert!(e.to_string().contains("netns add"), "{e}");
    assert_eq!(pool.free(), 1);
    fx.runner.fail.lock().unwrap().clear();
    fx.runner.fail.lock().unwrap().push("route replace".into());
    let nat = LeaseRequest {
        egress: LaunchEgress::Nat,
        ..req("ins_a")
    };
    assert!(pool.lease(&nat).is_err());
    assert_eq!(pool.free(), 1);
    fx.runner.fail.lock().unwrap().clear();
    fx.runner.clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(
        fx.runner.count("route replace default"),
        1,
        "retried: the route was unknown"
    );
    // Host nat that fails is retried by the next nat lease.
    let fx = Fx::new();
    let pool = fx.open(1);
    fx.runner.fail.lock().unwrap().push("^sysctl".into());
    assert!(pool.lease(&nat).is_err());
    fx.runner.fail.lock().unwrap().clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(fx.runner.starting("sysctl"), 2);
}

#[test]
fn a_full_pool_is_capacity_exhausted() {
    let fx = Fx::new();
    let pool = fx.open(1);
    let _a = pool.lease(&req("ins_a")).unwrap();
    let e = pool.lease(&req("ins_b")).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("all 1 of this daemon's slots"), "{e}");
}

#[test]
fn a_reset_keeps_its_slot_against_everyone_else() {
    let fx = Fx::new();
    let pool = fx.open(2);
    pool.warm();
    let old = pool.lease(&req("ins_old")).unwrap();
    let r = pool.reserve(0, "ins_new", "ins_old").unwrap();
    assert_eq!(r.slot, 0);
    assert!(matches!(
        pool.reserve(0, "ins_x", "ins_old"),
        Err(PropelError::InUse { .. })
    ));
    assert!(matches!(
        pool.reserve(9, "ins_x", "ins_old"),
        Err(PropelError::InvalidArgument(_))
    ));
    drop(old);
    assert_eq!(pool.free(), 1, "reserved, not free");
    // Others get the other slot, or nothing.
    let other = pool.lease(&req("ins_x")).unwrap();
    assert_eq!(other.slot.n, 1);
    assert_eq!(
        pool.lease(&req("ins_y")).unwrap_err().code(),
        propel_proto::ErrorCode::CapacityExhausted
    );
    let want0 = |id| LeaseRequest {
        want: Some(0),
        ..req(id)
    };
    assert!(matches!(
        pool.lease(&want0("ins_y")),
        Err(PropelError::InUse { .. })
    ));
    let new = pool.lease(&want0("ins_new")).unwrap();
    assert_eq!(new.slot.n, 0);
    drop(r);
    assert!(matches!(
        pool.lease(&want0("ins_y")),
        Err(PropelError::InUse { .. })
    ));
    drop(new);
    assert_eq!(pool.lease(&want0("ins_y")).unwrap().slot.n, 0);
    let bad = LeaseRequest {
        want: Some(7),
        ..req("ins_y")
    };
    assert!(matches!(pool.lease(&bad), Err(PropelError::InvalidArgument(_))));
}

#[test]
fn a_lapsed_reservation_frees_the_slot() {
    let fx = Fx::new();
    let pool = fx.open(1);
    let r = pool.reserve(0, "ins_new", "ins_a").unwrap();
    assert_eq!(pool.free(), 0);
    let before = fx.released.load(Ordering::SeqCst);
    drop(r);
    assert_eq!(pool.free(), 1);
    assert_eq!(fx.released.load(Ordering::SeqCst), before + 1, "waiters retry");
}

#[test]
fn a_lease_waits_for_a_slot_being_built_and_for_its_reserved_slot() {
    let fx = Fx::new();
    let pool = fx.open(1);
    // Mark the slot as being built, then finish "building" it from another thread.
    pool.lock().entries[0].built = Built::Warming;
    let p = pool.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        p.set(0, Built::Yes, Some(LaunchEgress::None));
        p.cv.notify_all();
    });
    let a = pool.lease(&req("ins_a")).unwrap();
    t.join().unwrap();
    // A reset's lease of its own reserved slot waits for the old instance to let go.
    let r = pool.reserve(0, "ins_new", "ins_a").unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(a);
    });
    let new = pool
        .lease(&LeaseRequest {
            want: Some(0),
            ..req("ins_new")
        })
        .unwrap();
    t.join().unwrap();
    drop((new, r));
}

#[test]
fn closing_fails_waiters_and_teardown_removes_free_slots() {
    let fx = Fx::new();
    let pool = fx.open(2);
    pool.warm();
    pool.lock().entries[1].built = Built::Warming;
    let a = pool.lease(&req("ins_a")).unwrap();
    let p = pool.clone();
    let waiter = std::thread::spawn(move || p.lease(&req("ins_b")).map(|_| ()));
    std::thread::sleep(Duration::from_millis(50));
    pool.close();
    let e = waiter.join().unwrap().unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::DaemonUnreachable);
    assert!(pool.lease(&req("ins_c")).is_err());
    pool.lock().entries[1].built = Built::Yes;
    drop(a);
    pool.teardown();
    assert!(!fx.netns(0) && !fx.netns(1));
    assert_eq!(pool.free(), 0, "nothing to lease after teardown");
    // The ports are unbound (once a child another test forks meanwhile has exec'd, closing its
    // inherited copy of the listener).
    let port = fx.net.slot(0).unwrap().host_port(0);
    crate::net::forward::testutil::wait_until(|| {
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
    });
}

#[test]
fn a_slot_range_that_runs_out_gives_a_smaller_pool() {
    let fx = Fx::new();
    let net = SlotNet {
        port_base: u16::MAX - 2 * crate::net::slots::PORTS_PER_SLOT + 1,
        ..SlotNet::default()
    };
    let pool = SlotPool::open(
        PoolConfig {
            net,
            size: 8,
            lock_dir: fx.lock_dir.clone(),
            netns_dir: fx.runner.netns.clone(),
            bind: Ipv4Addr::LOCALHOST,
            runner: fx.runner.clone(),
        },
        Box::new(|| {}),
    )
    .unwrap();
    assert!(pool.size() <= 2);
}

#[test]
fn a_stopped_lease_stops_waiting() {
    let fx = Fx::new();
    let pool = fx.open(1);
    pool.lock().entries[0].built = Built::Warming;
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (p, f) = (pool.clone(), flag.clone());
    let t = std::thread::spawn(move || crate::boot::with_cancel(f, || p.lease(&req("ins_a")).map(|_| ())));
    std::thread::sleep(Duration::from_millis(80));
    flag.store(true, Ordering::SeqCst);
    let e = t.join().unwrap().unwrap_err();
    assert!(e.to_string().contains("while waiting for a network slot"), "{e}");
}

#[test]
fn a_reservation_survives_its_instances_retry() {
    let fx = Fx::new();
    let pool = fx.open(2);
    let r = pool.reserve(1, "ins_new", "ins_old").unwrap();
    let want1 = LeaseRequest {
        want: Some(1),
        ..req("ins_new")
    };
    drop(pool.lease(&want1).unwrap());
    // Still its: a retry leases it again, and no one else can.
    assert_eq!(pool.free(), 1);
    let again = pool.lease(&want1).unwrap();
    assert_eq!(again.slot.n, 1);
    drop((again, r));
    assert_eq!(pool.free(), 2);
}

/// What `Held::drop` does with a pooled slot: release the gate, then hand the slot back.
fn tear_down(lease: Lease) {
    let (_, f, release) = lease.into_parts();
    f.release();
    release(Some(f));
}

#[test]
fn a_zero_kick_reset_keeps_the_slots_gate_for_the_next_instance_and_a_kill_idles_it() {
    use crate::daemon::handoff;
    use crate::mc::handshake::wire::login;
    use crate::net::forward::Gate;
    use crate::net::forward::testutil::{FakePaper, connect_with, eof, expect_welcome, join, wait_until};
    use std::time::Instant;

    let fx = Fx::new();
    let pool = fx.open(1);
    pool.warm();
    let want0 = |id| LeaseRequest {
        want: Some(0),
        ..req(id)
    };
    let hold = || Instant::now() + Duration::from_secs(10);
    let port = fx.net.slot(0).unwrap().host_port(0);
    let addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));

    // A normal kill: the old instance's teardown idles the gate.
    let a = pool.lease(&want0("ins_a")).unwrap();
    let gate = pool.reserve(0, "ins_probe", "ins_a").unwrap().gate.clone();
    gate.starting(Instant::now() + Duration::from_secs(30));
    tear_down(a);
    assert_eq!(gate.gate(), Gate::Idle);

    // Reset with a player connected (happy path).
    let paper_a = FakePaper::start();
    let a = pool.lease(&want0("ins_a")).unwrap();
    let (_, f, release) = a.into_parts();
    f.live(vec![Some(paper_a.addr)]);
    let mut steve = Some(join(&f, &paper_a, 777, "localhost", "Steve"));
    let reserved = pool.reserve(0, "ins_b", "ins_a").unwrap();
    let mut back = None;
    let h = handoff::drain(
        &reserved.gate,
        |lines| {
            assert_eq!(lines, [format!("minecraft:transfer localhost {port} Steve")]);
            back = Some(connect_with(addr, &login(777, "localhost", port, 3, "Steve")));
            steve = None;
            lines.len()
        },
        Duration::from_secs(5),
        hold(),
    )
    .unwrap();
    // Kill A: its teardown keeps the reconnect held, and the slot goes to B alone.
    f.release();
    release(Some(f));
    assert!(matches!(gate.gate(), Gate::Starting { .. }) && gate.handed_off());
    wait_until(|| gate.sessions() == 1);
    assert!(pool.lease(&want0("ins_x")).is_err());
    let b = pool.lease(&want0("ins_b")).unwrap();
    let (_, fb, release_b) = b.into_parts();
    fb.starting(Instant::now() + Duration::from_secs(30));
    let paper_b = FakePaper::start();
    fb.live(vec![Some(paper_b.addr)]);
    // B is live: its reservation has done its job and lapses without touching the gate.
    drop(reserved);
    assert!(matches!(gate.gate(), Gate::Live { .. }));
    assert_eq!(paper_b.prefix(), login(777, "localhost", port, 2, "Steve"));
    let mut back = back.unwrap();
    expect_welcome(&mut back);
    assert_eq!(h.done().transferred, 1);
    assert_eq!(gate.players().len(), 1);

    // A stale reset of A (B holds the slot now) is refused before it touches B's gate.
    let e = pool.reserve(0, "ins_stale", "ins_a").unwrap_err();
    assert!(
        matches!(e, PropelError::InUse { ref dependents, .. } if dependents == &["ins_b"]),
        "{e:?}"
    );
    assert!(matches!(gate.gate(), Gate::Live { .. }));

    // Reset again, and the new instance's restore fails: everything held is closed.
    let _steve2 = back;
    let reserved = pool.reserve(0, "ins_c", "ins_b").unwrap();
    let mut held = None;
    let h = handoff::drain(
        &reserved.gate,
        |lines| {
            held = Some(connect_with(addr, &login(777, "localhost", port, 3, "Steve")));
            lines.len()
        },
        Duration::from_millis(100),
        hold(),
    )
    .unwrap();
    fb.release();
    release_b(Some(fb));
    let c = pool.lease(&want0("ins_c")).unwrap();
    drop(c); // the failed admission/restore hands the slot back, still handed off
    assert!(gate.handed_off());
    let mut held = held.unwrap();
    wait_until(|| gate.sessions() == 1);
    drop(h);
    drop(reserved);
    assert!(eof(&mut held));
    assert_eq!(gate.gate(), Gate::Idle);
    wait_until(|| gate.sessions() == 0);
}

/// The reset's thread may not have dropped its `Handoff` yet when the new instance's thread
/// lets the reservation lapse: the lapse itself idles the hand-off, before any other spawn can
/// lease the slot and be handed the held clients.
#[test]
fn a_lapsed_reservation_idles_a_hand_off_nobody_took() {
    use crate::mc::handshake::wire::login;
    use crate::net::forward::Gate;
    use crate::net::forward::testutil::{connect_with, eof, wait_until};
    use std::time::Instant;

    let fx = Fx::new();
    let pool = fx.open(1);
    pool.warm();
    let port = fx.net.slot(0).unwrap().host_port(0);
    let a = pool.lease(&req("ins_a")).unwrap();
    let reserved = pool.reserve(0, "ins_b", "ins_a").unwrap();
    let gate = reserved.gate.clone();
    gate.hand_off(Instant::now() + Duration::from_secs(30));
    let mut held = connect_with(
        std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        &login(777, "localhost", port, 3, "Steve"),
    );
    wait_until(|| gate.sessions() == 1);
    tear_down(a);
    assert!(gate.handed_off());
    drop(reserved);
    assert!(!gate.handed_off() && gate.gate() == Gate::Idle);
    assert!(eof(&mut held));
    let x = pool.lease(&req("ins_x")).unwrap();
    assert!(!gate.handed_off(), "nothing handed to an unrelated spawn");
    drop(x);
}
