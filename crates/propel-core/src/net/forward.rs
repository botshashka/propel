//! The `host` address forwarder (spec §4.3): every slot's port block is bound on `127.0.0.1`
//! before any instance exists, and a [`Gate`] decides what a connection gets.
//!
//! - **Idle** (no instance): the connection is closed at once.
//! - **Starting**: it is held until the slot goes live or the deadline passes, so no client
//!   traffic can reach a guest before its clock step.
//! - **Live**: it is proxied to the guest's `direct` address; [`Forwarder::idle`] shuts every
//!   proxied connection down, so a reset slot never carries a previous guest's sessions.
//!
//! Threads, not async: one accept thread per forwarder, one per live session direction. A dev
//! box holds a handful of connections per slot; [`MAX_SESSIONS`] bounds the threads a local
//! client can make it spawn.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Sessions (held or proxied) per forwarder; beyond it a connection is closed at once.
pub const MAX_SESSIONS: usize = 256;
/// Back-off after a failed `accept` (e.g. `EMFILE`), which would otherwise spin: the pending
/// connection keeps the listener readable.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Idle,
    Starting {
        until: Instant,
    },
    /// Listener `i` forwards to `targets[i]`; `None` closes the connection (unused port).
    Live {
        targets: Vec<Option<SocketAddr>>,
    },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub accepted: u64,
    pub proxied: u64,
    pub refused: u64,
}

/// Both ends of one proxied session, so a gate change can end it from either side.
struct Session {
    generation: u64,
    client: TcpStream,
    upstream: TcpStream,
}

impl Session {
    fn end(&self) {
        let _ = self.client.shutdown(Shutdown::Both);
        let _ = self.upstream.shutdown(Shutdown::Both);
    }
}

struct State {
    gate: Gate,
    /// Bumped on every gate change; proxies remember theirs.
    generation: u64,
    conns: HashMap<u64, Session>,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    stop: AtomicBool,
    next_id: AtomicU64,
    accepted: AtomicU64,
    proxied: AtomicU64,
    refused: AtomicU64,
    sessions: AtomicUsize,
}

pub struct Forwarder {
    shared: Arc<Shared>,
    addrs: Vec<SocketAddr>,
    /// Written on drop to wake the accept thread's `poll`.
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Forwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forwarder")
            .field("addrs", &self.addrs)
            .field("gate", &self.gate())
            .finish()
    }
}

impl Forwarder {
    /// Binds every port on `ip` (port 0 picks a free one) and starts accepting, idle.
    pub fn bind(ip: Ipv4Addr, ports: &[u16]) -> io::Result<Forwarder> {
        let mut listeners = Vec::new();
        for &p in ports {
            let l = TcpListener::bind(SocketAddrV4::new(ip, p))
                .map_err(|e| io::Error::new(e.kind(), format!("bind {ip}:{p}: {e}")))?;
            l.set_nonblocking(true)?;
            listeners.push(l);
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                gate: Gate::Idle,
                generation: 0,
                conns: HashMap::new(),
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            next_id: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
            proxied: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            sessions: AtomicUsize::new(0),
        });
        let addrs = listeners
            .iter()
            .map(|l| l.local_addr())
            .collect::<io::Result<Vec<_>>>()?;
        let (wake, woken) = UnixStream::pair()?;
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name(format!("fwd-{}", addrs.first().map_or(0, SocketAddr::port)))
            .spawn(move || accept_loop(&sh, &listeners, &woken))?;
        Ok(Forwarder {
            shared,
            addrs,
            wake,
            thread: Some(thread),
        })
    }

    pub fn addrs(&self) -> &[SocketAddr] {
        &self.addrs
    }

    pub fn gate(&self) -> Gate {
        self.shared.state.lock().unwrap().gate.clone()
    }

    pub fn stats(&self) -> Stats {
        Stats {
            accepted: self.shared.accepted.load(Ordering::SeqCst),
            proxied: self.shared.proxied.load(Ordering::SeqCst),
            refused: self.shared.refused.load(Ordering::SeqCst),
        }
    }

    fn set(&self, gate: Gate) {
        let mut st = self.shared.state.lock().unwrap();
        st.gate = gate;
        st.generation += 1;
        let current = st.generation;
        // A live gate's sessions belong to it alone: any change ends them, both ends, so
        // neither pipe direction is left blocked on a half-open socket.
        st.conns.retain(|_, s| {
            let keep = s.generation == current;
            if !keep {
                s.end();
            }
            keep
        });
        drop(st);
        self.shared.changed.notify_all();
    }

    /// Holds new connections until [`Forwarder::live`] or `until`, whichever is first.
    pub fn starting(&self, until: Instant) {
        self.set(Gate::Starting { until });
    }

    /// `targets[i]` serves listener `i`; missing entries close their connections.
    pub fn live(&self, mut targets: Vec<Option<SocketAddr>>) {
        targets.resize(self.addrs.len(), None);
        self.set(Gate::Live { targets });
    }

    pub fn idle(&self) {
        self.set(Gate::Idle);
    }

    /// Connections being proxied right now.
    pub fn active(&self) -> usize {
        self.shared.state.lock().unwrap().conns.len()
    }

    /// Connections being served right now: held by a `Starting` gate, connecting, or proxied.
    pub fn sessions(&self) -> usize {
        self.shared.sessions.load(Ordering::SeqCst)
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.idle();
        let _ = (&self.wake).write_all(b"x");
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn pollfd(fd: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

/// Polls every listener plus the wake socket; no timeout, so a dropped forwarder's ports stop
/// listening the moment it is dropped, and a wake socket leaves no TIME_WAIT behind.
fn accept_loop(sh: &Arc<Shared>, listeners: &[TcpListener], woken: &UnixStream) {
    let mut fds: Vec<libc::pollfd> = listeners.iter().map(pollfd).collect();
    fds.push(pollfd(woken));
    let nfds = libc::nfds_t::try_from(fds.len()).expect("a few dozen fds");
    while !sh.stop.load(Ordering::SeqCst) {
        for p in &mut fds {
            p.revents = 0;
        }
        // SAFETY: `fds` is a valid array of `nfds` pollfds that outlives the call.
        if unsafe { libc::poll(fds.as_mut_ptr(), nfds, -1) } < 0 {
            // EINTR; anything else (EFAULT, EINVAL) can't happen with this array.
            continue;
        }
        for (i, l) in listeners.iter().enumerate() {
            if fds[i].revents == 0 {
                continue;
            }
            match l.accept() {
                Ok((conn, _)) => admit_conn(sh, i, conn),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => std::thread::sleep(ACCEPT_BACKOFF),
            }
        }
    }
}

/// Counts a session for as long as it lives.
struct SessionSlot(Arc<Shared>);

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.0.sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

fn admit_conn(sh: &Arc<Shared>, i: usize, conn: TcpStream) {
    sh.accepted.fetch_add(1, Ordering::SeqCst);
    if sh.sessions.fetch_add(1, Ordering::SeqCst) >= MAX_SESSIONS {
        sh.sessions.fetch_sub(1, Ordering::SeqCst);
        sh.refused.fetch_add(1, Ordering::SeqCst);
        return;
    }
    let slot = SessionSlot(sh.clone());
    let _ = conn.set_nonblocking(false);
    let worker = sh.clone();
    let spawned = std::thread::Builder::new()
        .name("fwd-conn".into())
        .spawn(move || {
            let _slot = slot;
            serve(&worker, i, conn);
        });
    if spawned.is_err() {
        // The closure — the session slot and the connection with it — is already dropped.
        sh.refused.fetch_add(1, Ordering::SeqCst);
    }
}

/// Waits out a `Starting` gate; returns the target and the generation it belongs to.
fn admit(sh: &Shared, i: usize) -> Option<(SocketAddr, u64)> {
    let mut st = sh.state.lock().unwrap();
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            return None;
        }
        match &st.gate {
            Gate::Idle => return None,
            Gate::Live { targets } => return targets.get(i).copied().flatten().map(|t| (t, st.generation)),
            Gate::Starting { until } => {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                st = sh.changed.wait_timeout(st, left).unwrap().0;
            }
        }
    }
}

fn serve(sh: &Arc<Shared>, i: usize, client: TcpStream) {
    let refuse = || {
        sh.refused.fetch_add(1, Ordering::SeqCst);
    };
    let Some((target, generation)) = admit(sh, i) else {
        return refuse();
    };
    let Ok(upstream) = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT) else {
        return refuse();
    };
    let (Ok(c_session), Ok(u_session), Ok(c2), Ok(u2)) = (
        client.try_clone(),
        upstream.try_clone(),
        client.try_clone(),
        upstream.try_clone(),
    ) else {
        return refuse();
    };
    let id = sh.next_id.fetch_add(1, Ordering::SeqCst);
    {
        let mut st = sh.state.lock().unwrap();
        if st.generation != generation {
            // The gate moved while we connected.
            return refuse();
        }
        st.conns.insert(
            id,
            Session {
                generation,
                client: c_session,
                upstream: u_session,
            },
        );
    }
    sh.proxied.fetch_add(1, Ordering::SeqCst);
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    if let Ok(up) = std::thread::Builder::new()
        .name("fwd-up".into())
        .spawn(move || pipe(c2, u2))
    {
        pipe(upstream, client);
        let _ = up.join();
    }
    if let Some(s) = sh.state.lock().unwrap().conns.remove(&id) {
        s.end();
    }
}

/// Copies until EOF or error, then half-closes the writer (the peer sees EOF). A failed write
/// also shuts the reader down, so its peer stops sending into a dead session.
fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 16 << 10];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    let _ = from.shutdown(Shutdown::Both);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests;
