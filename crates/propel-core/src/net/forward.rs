//! The `host` address forwarder (spec §4.3): every slot's port block is bound on `127.0.0.1`
//! before any instance exists, and a [`Gate`] decides what a connection gets.
//!
//! - **Idle** (no instance): the connection is closed at once.
//! - **Starting**: it is held until the slot goes live or the deadline passes, so no client
//!   traffic can reach a guest before its clock step.
//! - **Live**: it is proxied to the guest's `direct` address; [`Forwarder::idle`] shuts every
//!   proxied connection down, so a reset slot never carries a previous guest's sessions.
//!
//! Threads, not async: a dev box holds a handful of connections per slot.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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

struct State {
    gate: Gate,
    /// Bumped on every gate change; proxies remember theirs.
    generation: u64,
    conns: HashMap<u64, (u64, TcpStream)>,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    stop: AtomicBool,
    next_id: AtomicU64,
    accepted: AtomicU64,
    proxied: AtomicU64,
    refused: AtomicU64,
}

pub struct Forwarder {
    shared: Arc<Shared>,
    addrs: Vec<SocketAddr>,
    threads: Vec<JoinHandle<()>>,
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
    /// Binds every port on `ip` (port 0 picks a free one) and starts their accept loops, idle.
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
        });
        let addrs = listeners
            .iter()
            .map(|l| l.local_addr())
            .collect::<io::Result<Vec<_>>>()?;
        let threads = listeners
            .into_iter()
            .enumerate()
            .map(|(i, l)| {
                let sh = shared.clone();
                std::thread::Builder::new()
                    .name(format!("fwd-{}", addrs[i].port()))
                    .spawn(move || accept_loop(&sh, i, &l))
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Forwarder {
            shared,
            addrs,
            threads,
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
        // A live gate's sessions belong to it alone: any change ends them.
        st.conns.retain(|_, (g, s)| {
            let keep = *g == current;
            if !keep {
                let _ = s.shutdown(Shutdown::Both);
            }
            keep
        });
        drop(st);
        self.shared.changed.notify_all();
    }

    pub fn starting(&self, hold: Duration) {
        self.set(Gate::Starting {
            until: Instant::now() + hold,
        });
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
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.idle();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// How often an accept loop checks for shutdown. Polling (rather than a wake-up connection)
/// leaves no TIME_WAIT behind, so the ports rebind at once.
const ACCEPT_POLL_MS: i32 = 100;

fn readable(l: &TcpListener) -> bool {
    let mut p = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(l),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&raw mut p, 1, ACCEPT_POLL_MS) > 0 }
}

fn accept_loop(sh: &Arc<Shared>, i: usize, l: &TcpListener) {
    while !sh.stop.load(Ordering::SeqCst) {
        if !readable(l) {
            continue;
        }
        let Ok((conn, _)) = l.accept() else { continue };
        let _ = conn.set_nonblocking(false);
        sh.accepted.fetch_add(1, Ordering::SeqCst);
        let sh = sh.clone();
        let _ = std::thread::Builder::new()
            .name("fwd-conn".into())
            .spawn(move || serve(&sh, i, conn));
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
    let Some((target, generation)) = admit(sh, i) else {
        sh.refused.fetch_add(1, Ordering::SeqCst);
        return;
    };
    let Ok(upstream) = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT) else {
        sh.refused.fetch_add(1, Ordering::SeqCst);
        return;
    };
    let id = sh.next_id.fetch_add(1, Ordering::SeqCst);
    {
        let mut st = sh.state.lock().unwrap();
        if st.generation != generation {
            // The gate moved while we connected.
            sh.refused.fetch_add(1, Ordering::SeqCst);
            return;
        }
        if let Ok(c) = client.try_clone() {
            st.conns.insert(id, (generation, c));
        }
    }
    sh.proxied.fetch_add(1, Ordering::SeqCst);
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let (Ok(c2), Ok(u2)) = (client.try_clone(), upstream.try_clone()) else {
        sh.state.lock().unwrap().conns.remove(&id);
        return;
    };
    let up = std::thread::spawn(move || pipe(c2, u2));
    pipe(upstream, client);
    let _ = up.join();
    sh.state.lock().unwrap().conns.remove(&id);
}

/// Copies until EOF or error, then half-closes the writer and fully closes the reader side.
fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 16 << 10];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    let _ = from.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests;
