use super::*;
use crate::mc::handshake::wire::login;
use crate::net::forward::testutil::*;
use crate::net::forward::{Forwarder, Gate};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::sync::Mutex;

const T: Duration = Duration::from_millis(150);

fn live_game() -> (Forwarder, FakePaper) {
    let paper = FakePaper::start();
    let f = Forwarder::bind_game(Ipv4Addr::LOCALHOST, &[0, 0]).unwrap();
    f.live(vec![Some(paper.addr)]);
    (f, paper)
}

fn eof(c: &mut TcpStream) -> bool {
    let mut buf = [0u8; 16];
    !matches!(c.read(&mut buf), Ok(n) if n > 0)
}

#[test]
fn no_transferable_player_takes_the_fast_path() {
    let (f, paper) = live_game();
    let mut sent = false;
    let t = Instant::now();
    assert!(drain(&f.handle(), |_| sent = true, T, HOLD).is_none());
    assert!(t.elapsed() < Duration::from_millis(20));
    // A pre-1.20.5 client is no reason to drain either.
    let _old = join(&f, &paper, 765, "localhost", "Oldie");
    assert!(drain(&f.handle(), |_| sent = true, T, HOLD).is_none());
    assert!(!sent);
    assert!(matches!(f.gate(), Gate::Live { .. }), "untouched");
}

#[test]
fn players_are_transferred_held_and_released_to_the_next_instance() {
    let (f, paper) = live_game();
    let port = f.addrs()[0].port();
    let steve = join(&f, &paper, 777, "localhost", "Steve");
    let alex = join(&f, &paper, 777, "mc.example.com.", "Alex");
    let clients = Mutex::new(vec![steve, alex]);
    let mut lines = Vec::new();
    let h = drain(
        &f.handle(),
        |l| {
            // The gate drains before any line goes out.
            assert!(matches!(f.gate(), Gate::Draining { .. }));
            lines = l.to_vec();
            // The clients follow their transfer: reconnect, then close the old session.
            for (name, host) in [("Steve", "localhost"), ("Alex", "mc.example.com.")] {
                let mut c = TcpStream::connect(f.addrs()[0]).unwrap();
                c.write_all(&login(777, host, port, 3, name)).unwrap();
                std::mem::forget(c);
            }
            clients.lock().unwrap().clear();
        },
        Duration::from_secs(5),
        HOLD,
    )
    .expect("players to transfer");
    assert_eq!(
        lines,
        [
            format!("minecraft:transfer localhost {port} Steve"),
            format!("minecraft:transfer mc.example.com {port} Alex"),
        ]
    );
    assert_eq!(h.drained.transferred, 2);
    assert_eq!(h.drained.cut, 0);
    assert!(h.drained.drain_ms < 1000.0, "{}", h.drained.drain_ms);
    assert!(f.handed_off() && matches!(f.gate(), Gate::Starting { .. }));
    // The old instance's teardown leaves them held.
    f.release();
    wait_until(|| f.sessions() == 2);
    // The new instance goes live; the reset is done.
    let next = FakePaper::start();
    f.live(vec![Some(next.addr)]);
    let mut got = vec![next.prefix(), next.prefix()];
    got.sort();
    let mut want = vec![
        login(777, "localhost", port, 2, "Steve"),
        login(777, "mc.example.com.", port, 2, "Alex"),
    ];
    want.sort();
    assert_eq!(got, want, "spliced in as plain logins");
    let d = h.done();
    assert_eq!(d.transferred, 2);
    assert!(matches!(f.gate(), Gate::Live { .. }), "done never idles");
    assert_eq!(f.players().len(), 2);
}

#[test]
fn a_failed_reset_idles_the_gate_and_an_ignored_transfer_is_cut() {
    let (f, paper) = live_game();
    let port = f.addrs()[0].port();
    let mut stuck = join(&f, &paper, 777, "localhost", "Stuck");
    let t = Instant::now();
    let h = drain(&f.handle(), |_| {}, T, HOLD).unwrap();
    assert!(t.elapsed() >= T);
    assert_eq!(h.drained.cut, 1);
    assert_eq!(h.drained.transferred, 1);
    assert!(h.drained.drain_ms >= 140.0);
    assert!(eof(&mut stuck));
    let mut held = TcpStream::connect(f.addrs()[0]).unwrap();
    held.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    held.write_all(&login(777, "localhost", port, 3, "Stuck"))
        .unwrap();
    wait_until(|| f.sessions() == 1);
    // The restore failed: dropping the hand-off closes the held client at once.
    let t = Instant::now();
    drop(h);
    assert!(eof(&mut held));
    assert!(t.elapsed() < Duration::from_millis(500));
    assert_eq!(f.gate(), Gate::Idle);
    assert!(!f.handed_off());
}
