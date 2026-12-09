use super::*;

/// An echo server that prefixes every reply with its tag.
fn echo(tag: &'static str) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut c = c;
                let mut buf = [0u8; 1024];
                while let Ok(n) = c.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut out = tag.as_bytes().to_vec();
                    out.extend_from_slice(&buf[..n]);
                    if c.write_all(&out).is_err() {
                        break;
                    }
                }
            });
        }
    });
    a
}

fn roundtrip(addr: SocketAddr, msg: &str) -> io::Result<String> {
    let mut c = TcpStream::connect(addr)?;
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    c.write_all(msg.as_bytes())?;
    let mut buf = vec![0u8; 256];
    let n = c.read(&mut buf)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
    }
    Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// The client sees a close (EOF or reset) without any data.
fn closed(addr: SocketAddr) -> bool {
    roundtrip(addr, "x").is_err()
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(5), "condition never held");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn idle_closes_live_proxies_and_unused_ports_close() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0, 0]).unwrap();
    let [a0, a1] = [f.addrs()[0], f.addrs()[1]];
    assert_ne!(a0.port(), 0);
    assert_eq!(f.gate(), Gate::Idle);
    assert!(format!("{f:?}").contains("Idle"));
    assert!(closed(a0));
    f.live(vec![Some(echo("A:"))]);
    assert_eq!(roundtrip(a0, "hi").unwrap(), "A:hi");
    assert!(closed(a1), "a port without a target closes");
    wait_until(|| f.stats().refused == 2 && f.stats().proxied == 1);
    assert_eq!(f.stats().accepted, 3);
    assert!(matches!(f.gate(), Gate::Live { targets } if targets.len() == 2));
}

#[test]
fn starting_holds_connections_until_live() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let a = f.addrs()[0];
    f.starting(Instant::now() + Duration::from_secs(10));
    let t = std::thread::spawn(move || roundtrip(a, "early"));
    wait_until(|| f.stats().accepted == 1);
    std::thread::sleep(Duration::from_millis(50));
    assert!(!t.is_finished(), "held while starting");
    f.live(vec![Some(echo("B:"))]);
    assert_eq!(t.join().unwrap().unwrap(), "B:early");
}

#[test]
fn starting_gives_up_at_its_deadline_and_on_idle() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let a = f.addrs()[0];
    f.starting(Instant::now() + Duration::from_millis(100));
    let t0 = Instant::now();
    assert!(closed(a));
    assert!(t0.elapsed() >= Duration::from_millis(90));

    f.starting(Instant::now() + Duration::from_secs(10));
    let t = std::thread::spawn(move || closed(a));
    wait_until(|| f.stats().accepted == 2);
    f.idle();
    assert!(t.join().unwrap());
}

#[test]
fn a_gate_change_ends_every_proxied_session() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    f.live(vec![Some(echo("C:"))]);
    let mut c = TcpStream::connect(f.addrs()[0]).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(b"1").unwrap();
    let mut buf = [0u8; 16];
    assert_eq!(c.read(&mut buf).unwrap(), 3);
    assert_eq!(f.active(), 1);
    f.live(vec![Some(echo("D:"))]);
    // EOF or reset: either way no more data.
    assert!(!matches!(c.read(&mut buf), Ok(n) if n > 0));
    wait_until(|| f.active() == 0);
    assert_eq!(roundtrip(f.addrs()[0], "2").unwrap(), "D:2");
}

#[test]
fn an_unreachable_target_is_refused_and_eof_propagates() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    f.live(vec![Some(dead)]);
    assert!(closed(f.addrs()[0]));
    wait_until(|| f.stats().refused == 1);

    // Client half-close reaches the server, whose close reaches the client.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let up = l.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut all = String::new();
        s.read_to_string(&mut all).unwrap();
        s.write_all(format!("got {all}").as_bytes()).unwrap();
    });
    f.live(vec![Some(up)]);
    let mut c = TcpStream::connect(f.addrs()[0]).unwrap();
    c.write_all(b"abc").unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let mut reply = String::new();
    c.read_to_string(&mut reply).unwrap();
    assert_eq!(reply, "got abc");
    server.join().unwrap();
}

#[test]
fn binding_a_taken_port_names_it_and_drop_stops_listening() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let port = f.addrs()[0].port();
    let e = Forwarder::bind(Ipv4Addr::LOCALHOST, &[port]).err().unwrap();
    assert!(e.to_string().contains(&format!("bind 127.0.0.1:{port}")), "{e}");
    let addr = f.addrs()[0];
    // Drop wakes the accept thread at once rather than at its next poll tick.
    let t = Instant::now();
    drop(f);
    assert!(t.elapsed() < Duration::from_millis(50), "{:?}", t.elapsed());
    // Nothing listens any more. (Rebinding the port would race other tests' ephemeral sockets.)
    assert_eq!(
        TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .unwrap_err()
            .kind(),
        io::ErrorKind::ConnectionRefused
    );
}

/// A gate change shuts the upstream too: a guest that never sends again must not pin the
/// session's threads (the client side closing only half-closes the upstream).
#[test]
fn a_gate_change_releases_a_silent_upstream() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let up = l.local_addr().unwrap();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // Accept and hold the connection open without ever writing or closing it.
        let (s, _) = l.accept().unwrap();
        held_tx.send(s).unwrap();
    });
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    f.live(vec![Some(up)]);
    let _c = TcpStream::connect(f.addrs()[0]).unwrap();
    let _server_end = held_rx.recv().unwrap();
    wait_until(|| f.active() == 1 && f.sessions() == 1);
    f.idle();
    wait_until(|| f.active() == 0 && f.sessions() == 0);
}

#[test]
fn sessions_beyond_the_cap_are_refused_at_once() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    f.starting(Instant::now() + Duration::from_secs(30));
    let held: Vec<TcpStream> = (0..MAX_SESSIONS)
        .map(|_| TcpStream::connect(f.addrs()[0]).unwrap())
        .collect();
    wait_until(|| f.sessions() == MAX_SESSIONS);
    let t = Instant::now();
    assert!(closed(f.addrs()[0]), "over the cap: closed, not held");
    assert!(t.elapsed() < Duration::from_secs(5));
    wait_until(|| f.stats().refused == 1);
    assert_eq!(f.sessions(), MAX_SESSIONS);
    f.idle();
    wait_until(|| f.sessions() == 0);
    drop(held);
}
