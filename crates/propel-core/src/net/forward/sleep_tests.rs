//! The wake-on-join gateway: a forwarder's `Sleeping` gate.

use super::testutil::*;
use super::*;
use crate::mc::handshake::wire::{frame, handshake, login};
use crate::mc::slp::{decode_status, read_packet};
use propel_proto::api::{DEFAULT_COLD_BOOT_MESSAGE, NOT_KNOWN_MESSAGE};
use std::sync::atomic::AtomicUsize;

/// The real status a Paper 26.3 build 273 answered (see `mc::slp`'s tests).
const REAL_STATUS: &[u8] = include_bytes!("../../../tests/golden/mc/slp-status-paper-26.3-b273.bin");

fn real_status() -> Value {
    let (_, payload) = read_packet(&mut &REAL_STATUS[..]).unwrap();
    decode_status(&payload).unwrap()
}

/// A wake hook that counts its calls (and the names that made them) and answers `decision`.
struct Hook {
    calls: Arc<AtomicUsize>,
    names: Arc<Mutex<Vec<String>>>,
    hook: WakeHook,
}

fn hook(decision: WakeDecision) -> Hook {
    let calls = Arc::new(AtomicUsize::new(0));
    let names = Arc::new(Mutex::new(Vec::new()));
    let (c, n) = (calls.clone(), names.clone());
    Hook {
        calls,
        names,
        hook: Arc::new(move |name: &str| {
            c.fetch_add(1, Ordering::SeqCst);
            n.lock().unwrap().push(name.to_owned());
            decision.clone()
        }),
    }
}

fn policy(hold_ms: u64) -> WakePolicy {
    WakePolicy {
        hold_ms,
        ..WakePolicy::default()
    }
}

fn sleep_with(p: &WakePolicy, h: &Hook) -> Arc<Sleep> {
    Arc::new(Sleep::new(&real_status(), p, h.hook.clone()))
}

/// A Server List Ping through `a`: the status JSON and how long the whole exchange took.
fn status_ping(a: SocketAddr) -> (Value, Duration) {
    let t = Instant::now();
    let mut bytes = handshake(777, b"localhost", a.port(), 1);
    bytes.extend(frame(0, &[]));
    let mut c = connect_with(a, &bytes);
    let (id, payload) = read_packet(&mut c).unwrap();
    assert_eq!(id, 0);
    let status = decode_status(&payload).unwrap();
    c.write_all(&frame(1, &7i64.to_be_bytes())).unwrap();
    let (id, pong) = read_packet(&mut c).unwrap();
    assert_eq!((id, pong), (1, 7i64.to_be_bytes().to_vec()));
    let took = t.elapsed();
    assert!(eof(&mut c), "closed after the pong");
    (status, took)
}

fn motd(status: &Value) -> String {
    crate::mc::slp::flatten_text(&status["description"])
}

/// A login through `a` as `name` (intent `next`), not waiting for anything.
fn start_login(a: SocketAddr, name: &str, next: i32) -> (TcpStream, Vec<u8>) {
    let bytes = login(777, "localhost", a.port(), next, name);
    let c = connect_with(a, &bytes);
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    (c, bytes)
}

/// The Login `Disconnect` reason a client got, as text, and that the connection closed after.
fn disconnect_reason(c: &mut TcpStream) -> String {
    let (id, payload) = read_packet(c).unwrap();
    assert_eq!(id, 0, "Login Disconnect");
    let v = decode_status(&payload).unwrap();
    assert!(eof(c));
    v["text"].as_str().unwrap().to_owned()
}

#[test]
fn asleep_pings_are_answered_from_the_cache_and_wake_nothing() {
    let h = hook(WakeDecision::Waking);
    let f = game(2);
    let s = sleep_with(&policy(25_000), &h);
    f.sleep(s.clone());
    assert_eq!(f.gate(), Gate::Sleeping(s));
    let a = f.addrs()[0];
    let mut took = Vec::new();
    for _ in 0..30 {
        let (status, t) = status_ping(a);
        assert_eq!(status["version"]["name"], "Paper 26.3");
        assert_eq!(status["players"]["online"], 0);
        assert_eq!(motd(&status), "A Minecraft Server");
        took.push(t);
    }
    took.sort();
    // Generous for a loaded CI box; the KVM IT measures the real p99.
    assert!(
        took[took.len() * 99 / 100] < Duration::from_millis(250),
        "{took:?}"
    );
    // A legacy ping gets the 1.6 kick-format answer.
    let mut c = connect_with(a, &[0xFE, 0x01, 0xFA]);
    let mut out = Vec::new();
    c.read_to_end(&mut out).unwrap();
    assert_eq!(out, crate::mc::handshake::legacy_status(&real_status()));
    // Extra ports have nothing to answer.
    let mut c = connect_with(f.addrs()[1], b"x");
    assert!(eof(&mut c));
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    wait_until(|| f.sessions() == 0);
    let st = f.stats();
    assert_eq!((st.answered, st.proxied, st.refused), (31, 0, 1));
    assert!(matches!(f.gate(), Gate::Sleeping(_)));
    assert!(!f.waking());
    assert_eq!(f.wake_stats(), WakeStats::default());
}

#[test]
fn garbage_and_slowloris_clients_are_dropped_without_a_wake_or_a_leak() {
    let h = hook(WakeDecision::Waking);
    let f = Forwarder::bind_with(
        Ipv4Addr::LOCALHOST,
        &[0],
        Options {
            sniff_timeout: Duration::from_millis(150),
            ..Options::GAME
        },
    )
    .unwrap();
    f.sleep(sleep_with(&policy(25_000), &h));
    let a = f.addrs()[0];
    // Garbage: at once.
    let mut c = connect_with(a, &[0x00]);
    assert!(eof(&mut c));
    // Silent, and a handshake trickled too slowly: at the sniff deadline.
    let mut silent = TcpStream::connect(a).unwrap();
    silent.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut slow = connect_with(a, &handshake(777, b"localhost", a.port(), 2)[..3]);
    assert!(eof(&mut silent));
    assert!(eof(&mut slow));
    // A status ping that stops after its handshake: at the answer deadline (it may be a port
    // probe that left, which is fine too).
    let mut half = connect_with(a, &[handshake(777, b"localhost", a.port(), 1), vec![1]].concat());
    assert!(eof(&mut half));
    // Malformed status traffic gets no answer.
    let mut bad = connect_with(
        a,
        &[handshake(777, b"localhost", a.port(), 1), frame(5, &[])].concat(),
    );
    assert!(eof(&mut bad));
    wait_until(|| f.sessions() == 0);
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.wake_stats().count, 0);
    assert!(matches!(f.gate(), Gate::Sleeping(_)));
}

#[test]
fn concurrent_logins_share_one_wake_and_reach_the_woken_guest() {
    let paper = FakePaper::start();
    let h = hook(WakeDecision::Waking);
    let f = game(1);
    f.sleep(sleep_with(&policy(25_000), &h));
    let a = f.addrs()[0];
    // A transfer's intent too: replayed as a login.
    let logins: Vec<_> = ["Alice", "Bob", "Carol", "Dave"]
        .iter()
        .enumerate()
        .map(|(n, name)| start_login(a, name, if n == 3 { 3 } else { 2 }))
        .collect();
    wait_until(|| f.wake_stats().coalesced == 3);
    assert_eq!(h.calls.load(Ordering::SeqCst), 1, "one wake");
    assert!(f.waking());
    assert!(matches!(f.gate(), Gate::Starting { .. }));
    // Pings meanwhile say it is starting.
    let (status, _) = status_ping(a);
    assert_eq!(motd(&status), "Starting… A Minecraft Server");
    // The woken guest goes live (its restore took the gate as `starting` first).
    f.starting(Instant::now() + Duration::from_secs(30));
    assert!(f.waking(), "a restore's `starting` keeps the wake");
    f.live(vec![Some(paper.addr)]);
    let mut prefixes = Vec::new();
    for (mut c, _) in logins {
        expect_welcome(&mut c);
        prefixes.push(paper.prefix());
    }
    // Every login arrived, a transfer's rewritten to a login (intent 2), before any guest bytes.
    let mut want: Vec<Vec<u8>> = ["Alice", "Bob", "Carol", "Dave"]
        .iter()
        .map(|n| login(777, "localhost", a.port(), 2, n))
        .collect();
    want.sort();
    prefixes.sort();
    assert_eq!(prefixes, want);
    let w = f.wake_stats();
    assert_eq!((w.count, w.coalesced, w.held_max), (1, 3, 4));
    assert!(w.last_ms.is_some_and(|ms| ms >= 0.0));
    assert!(!f.waking());
    assert_eq!(h.names.lock().unwrap().len(), 1);
    // A new keeper starts from zero.
    f.reset_wake_stats();
    assert_eq!(f.wake_stats(), WakeStats::default());
}

#[test]
fn only_known_players_wake_it() {
    let h = hook(WakeDecision::Waking);
    let f = game(1);
    let p = WakePolicy {
        known_players: Some(vec!["Alice".into()]),
        ..policy(25_000)
    };
    let s = sleep_with(&p, &h);
    assert!(s.admits("alice") && !s.admits("Bob") && !s.admits("bad name"));
    assert_eq!(s.policy(), &p);
    f.sleep(s);
    let a = f.addrs()[0];
    let (mut c, _) = start_login(a, "Mallory", 2);
    assert_eq!(disconnect_reason(&mut c), NOT_KNOWN_MESSAGE);
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    assert!(matches!(f.gate(), Gate::Sleeping(_)), "still asleep");
    let (_c, _) = start_login(a, "ALICE", 2);
    wait_until(|| h.calls.load(Ordering::SeqCst) == 1);
    assert_eq!(*h.names.lock().unwrap(), ["ALICE"]);
    // While it wakes, an unknown name just waits like anyone else: the server decides.
    assert_eq!(f.wake_stats().count, 1);
}

#[test]
fn a_hold_that_runs_out_gets_the_cold_boot_message() {
    let h = hook(WakeDecision::Waking);
    let f = game(1);
    f.sleep(sleep_with(&policy(200), &h));
    let a = f.addrs()[0];
    let t = Instant::now();
    let (mut c, _) = start_login(a, "Alice", 2);
    assert_eq!(disconnect_reason(&mut c), DEFAULT_COLD_BOOT_MESSAGE);
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(190) && e < Duration::from_secs(5),
        "{e:?}"
    );
    // A custom message, and a restore deadline shorter than the hold, which ends it first.
    let custom = WakePolicy {
        cold_boot_message: Some("brb".into()),
        ..policy(10_000)
    };
    let f = game(1);
    f.sleep(sleep_with(&custom, &h));
    let (mut c, _) = start_login(f.addrs()[0], "Alice", 2);
    wait_until(|| f.waking());
    f.starting(Instant::now() + Duration::from_millis(100));
    assert_eq!(disconnect_reason(&mut c), "brb");
    wait_until(|| f.sessions() == 0);
}

#[test]
fn a_refused_wake_disconnects_with_its_reason_and_sleeps_again() {
    let h = hook(WakeDecision::Refuse("shutting down".into()));
    let f = game(1);
    let s = sleep_with(&policy(25_000), &h);
    f.sleep(s.clone());
    let (mut c, _) = start_login(f.addrs()[0], "Alice", 2);
    assert_eq!(disconnect_reason(&mut c), "shutting down");
    assert_eq!(f.gate(), Gate::Sleeping(s));
    assert_eq!(f.wake_stats().count, 1);
    assert!(!f.waking());
}

#[test]
fn a_wake_that_fails_tells_its_held_logins_and_the_next_login_wakes_again() {
    let h = hook(WakeDecision::Waking);
    let f = game(1);
    let p = policy(25_000);
    f.sleep(sleep_with(&p, &h));
    let a = f.addrs()[0];
    let (mut c, _) = start_login(a, "Alice", 2);
    wait_until(|| f.waking());
    // The VM never came up: the instance sleeps again.
    f.sleep(sleep_with(&p, &h));
    assert_eq!(disconnect_reason(&mut c), DEFAULT_COLD_BOOT_MESSAGE);
    let (_c2, _) = start_login(a, "Bob", 2);
    wait_until(|| h.calls.load(Ordering::SeqCst) == 2);
    // Killed while waking: idle; its held login gets the cold-boot message too.
    let (mut c3, _) = start_login(a, "Carol", 2);
    wait_until(|| f.wake_stats().coalesced == 1);
    f.idle();
    assert_eq!(disconnect_reason(&mut c3), DEFAULT_COLD_BOOT_MESSAGE);
}

#[test]
fn clients_held_across_a_hibernate_wake_it_or_get_its_status() {
    let paper = FakePaper::start();
    let h = hook(WakeDecision::Waking);
    let f = game(1);
    f.live(vec![Some(paper.addr)]);
    // The hibernate holds new connections from its pause on.
    f.starting(Instant::now() + Duration::from_secs(30));
    let a = f.addrs()[0];
    let (mut c, _) = start_login(a, "Alice", 2);
    let mut ping = handshake(777, b"localhost", a.port(), 1);
    ping.extend(frame(0, &[]));
    let mut p = connect_with(a, &ping);
    wait_until(|| f.sessions() == 2);
    assert!(!f.waking());
    // Its VM ended: the gate stays as it is for the gateway…
    f.release_kept();
    assert!(matches!(f.gate(), Gate::Starting { .. }));
    // …which comes up: the held ping is answered, the held login wakes it.
    f.sleep(sleep_with(&policy(25_000), &h));
    let (id, payload) = read_packet(&mut p).unwrap();
    assert_eq!(id, 0);
    assert_eq!(decode_status(&payload).unwrap()["players"]["online"], 0);
    wait_until(|| h.calls.load(Ordering::SeqCst) == 1);
    f.live(vec![Some(paper.addr)]);
    expect_welcome(&mut c);
    // A kept slot whose VM ends while live goes idle; a sleeping one stays asleep.
    f.release_kept();
    assert_eq!(f.gate(), Gate::Idle);
    f.sleep(sleep_with(&policy(25_000), &h));
    f.release_kept();
    assert!(matches!(f.gate(), Gate::Sleeping(_)));
}

#[test]
fn a_dropped_forwarder_lets_its_held_logins_go() {
    let h = hook(WakeDecision::Waking);
    let f = game(1);
    f.sleep(sleep_with(&policy(25_000), &h));
    let (mut c, _) = start_login(f.addrs()[0], "Alice", 2);
    wait_until(|| f.waking());
    drop(f);
    assert!(eof(&mut c));
}

/// A guest that records the first `n` bytes of each connection.
fn recorder(n: usize) -> (SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut c = c;
                let mut buf = vec![0; n];
                if c.read_exact(&mut buf).is_ok() {
                    let _ = tx.send(buf);
                }
            });
        }
    });
    (addr, rx)
}

#[test]
fn proxy_protocol_prefixes_game_connections_with_the_clients_address() {
    let f = game(2);
    assert!(!f.proxy_protocol());
    f.set_proxy_protocol(true);
    assert!(f.proxy_protocol());
    let a = f.addrs()[0];
    let bytes = login(777, "localhost", a.port(), 2, "Alice");
    let (g, rx) = recorder(28 + bytes.len());
    let (raw, raw_rx) = recorder(5);
    f.live(vec![Some(g), Some(raw)]);
    let c = connect_with(a, &bytes);
    let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let header = crate::net::proxy::v2_header(c.local_addr().unwrap(), a);
    assert_eq!(
        &got[..28],
        &header[..],
        "the header first, with the client's address"
    );
    assert_eq!(&got[28..], &bytes[..], "then the prefix");
    // Extra ports carry none.
    let _c = connect_with(f.addrs()[1], b"hello");
    assert_eq!(raw_rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"hello");
    // Off again: no header.
    f.set_proxy_protocol(false);
    let (g, rx) = recorder(bytes.len());
    f.live(vec![Some(g)]);
    let _c = connect_with(a, &bytes);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), bytes);
}

#[test]
fn sleeps_compare_by_what_they_serve() {
    let h = hook(WakeDecision::Waking);
    let a = sleep_with(&policy(25_000), &h);
    let b = sleep_with(&policy(25_000), &h);
    assert_eq!(*a, *b);
    assert_ne!(*a, *sleep_with(&policy(5_000), &h));
    assert!(format!("{a:?}").contains("hold"));
    assert_eq!(a.hold, Duration::from_secs(25));
    let starting: Value = serde_json::from_str(&a.starting).unwrap();
    assert_eq!(motd(&starting), "Starting… A Minecraft Server");
    let custom = WakePolicy {
        starting_motd: Some("Booting ".into()),
        ..policy(25_000)
    };
    let c = sleep_with(&custom, &h);
    let starting: Value = serde_json::from_str(&c.starting).unwrap();
    assert_eq!(motd(&starting), "Booting A Minecraft Server");
}
