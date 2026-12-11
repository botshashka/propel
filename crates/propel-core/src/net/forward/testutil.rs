//! Test fixtures for forwarders on a game port (here and the daemon's hand-off tests).

use super::*;
use crate::mc::handshake::wire::login;

pub fn wait_until(mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(5), "condition never held");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A stand-in Paper: it reads each client's prefix (sent on `prefixes`), answers `welcome`, and
/// — as Paper does after a client leaves — keeps its own half open until it is dropped.
pub struct FakePaper {
    pub addr: SocketAddr,
    pub prefixes: std::sync::mpsc::Receiver<Vec<u8>>,
    pub half_open: Arc<Mutex<Vec<TcpStream>>>,
}

impl FakePaper {
    pub fn start() -> FakePaper {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, prefixes) = std::sync::mpsc::channel();
        let half_open = Arc::new(Mutex::new(Vec::new()));
        let kept = half_open.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (tx, kept) = (tx.clone(), kept.clone());
                std::thread::spawn(move || {
                    let mut c = c;
                    let Ok(p) = handshake_sniff(&mut c) else { return };
                    let _ = tx.send(p);
                    let _ = c.write_all(b"welcome");
                    let mut buf = [0u8; 256];
                    while matches!(c.read(&mut buf), Ok(n) if n > 0) {}
                    kept.lock().unwrap().push(c);
                });
            }
        });
        FakePaper {
            addr,
            prefixes,
            half_open,
        }
    }

    pub fn prefix(&self) -> Vec<u8> {
        self.prefixes
            .recv_timeout(Duration::from_secs(5))
            .expect("a prefix")
    }
}

pub fn handshake_sniff(c: &mut TcpStream) -> Result<Vec<u8>, crate::mc::handshake::SniffError> {
    crate::mc::handshake::sniff(c, Duration::from_secs(5)).map(|p| p.bytes)
}

pub fn game(ports: usize) -> Forwarder {
    Forwarder::bind_game(Ipv4Addr::LOCALHOST, &vec![0; ports]).unwrap()
}

/// A client that sends `bytes` and doesn't wait for anything.
pub fn connect_with(addr: SocketAddr, bytes: &[u8]) -> TcpStream {
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(bytes).unwrap();
    c
}

/// A player joined through the forwarder (its prefix reached the guest, the guest answered).
pub fn join(f: &Forwarder, paper: &FakePaper, protocol: i32, host: &str, name: &str) -> TcpStream {
    let a = f.addrs()[0];
    let bytes = login(protocol, host, a.port(), 2, name);
    let mut c = connect_with(a, &bytes);
    assert_eq!(paper.prefix(), bytes, "replayed verbatim");
    expect_welcome(&mut c);
    c
}

pub fn expect_welcome(c: &mut TcpStream) {
    let mut buf = [0u8; 7];
    c.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"welcome");
}

pub fn eof(c: &mut TcpStream) -> bool {
    let mut buf = [0u8; 16];
    !matches!(c.read(&mut buf), Ok(n) if n > 0)
}
