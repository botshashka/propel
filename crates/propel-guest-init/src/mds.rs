//! The metadata service's guest side ([`propel_proto::mds`]): the state the host pushes with
//! control `mds_set` ([`Mds`]), and the read-only HTTP/1.1 server on `127.0.0.1:7172` that the
//! guest's plugins read it from ([`Server`]).
//!
//! Plain std: one accept thread, one thread per connection, at most
//! [`MAX_CONNECTIONS`] of them (one more is answered `503` on the accept thread and closed). A
//! connection sends one request head of at most [`MAX_REQUEST_BYTES`] within [`READ_TIMEOUT`],
//! gets one response (always `Connection: close`) and is closed; a response that the client does
//! not read within [`WRITE_TIMEOUT`] is abandoned. A long poll ends early when its client hangs
//! up, so a departed client never keeps its slot for the whole wait.

use propel_proto::mds::{
    InstanceView, MAX_CONNECTIONS, MAX_REQUEST_BYTES, MAX_WAIT_MS, MdsInstance, READ_TIMEOUT, VERSION_HEADER,
    metadata_problem,
};
use serde::Serialize;
use serde_json::Value;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a response may wait for its client to read it.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the accept thread spends writing a `503` to a connection over the limit.
pub const REJECT_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
/// How often a long poll checks that its client is still there.
pub const PEER_POLL: Duration = Duration::from_millis(250);
/// How long a connection, answered, may still send before it is closed (see `send`).
pub const DRAIN_LINGER: Duration = Duration::from_millis(250);
/// How much of that is read.
const DRAIN_MAX: usize = 64 << 10;
/// The longest pause between failing accepts (`EMFILE` and the like persist).
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

fn log(msg: &str) {
    // Never `eprintln!`: a failed console write must not panic PID 1.
    let _ = writeln!(io::stderr(), "propel-guest-init: mds: {msg}");
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the guest serves: the last state the host pushed.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// 0 until the first `mds_set`.
    pub version: u64,
    /// `None` until the first `mds_set`.
    pub instance: Option<MdsInstance>,
    /// `{}` until the first `mds_set`.
    pub metadata: Arc<Value>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            version: 0,
            instance: None,
            metadata: Arc::new(Value::Object(Default::default())),
        }
    }
}

/// The shared state: written by control `mds_set`, read by every HTTP connection.
#[derive(Debug)]
pub struct Mds {
    state: Mutex<Snapshot>,
    changed: Condvar,
    /// Held across a whole `set`, so the state file is written in the order the states were.
    writer: Mutex<()>,
    state_file: Option<PathBuf>,
}

impl Mds {
    /// An empty state (version 0); every `set` also writes it to `state_file` when given
    /// ([`propel_proto::mds::STATE_FILE`] in the guest).
    pub fn new(state_file: Option<PathBuf>) -> Mds {
        Mds {
            state: Mutex::new(Snapshot::default()),
            changed: Condvar::new(),
            writer: Mutex::new(()),
            state_file,
        }
    }

    /// Stores a new state and wakes every long poll; the version now served. `metadata` over
    /// [`propel_proto::mds::MAX_METADATA_BYTES`] or version 0 (which means "never set") is
    /// refused, the state unchanged. The state file is best effort: a failed write is logged,
    /// and the state in memory is what the service serves.
    pub fn set(&self, version: u64, instance: MdsInstance, metadata: Value) -> Result<u64, String> {
        if version == 0 {
            return Err("version 0 means never set; versions start at 1".into());
        }
        if let Some(p) = metadata_problem(&metadata) {
            return Err(p);
        }
        let _order = lock(&self.writer);
        let snap = Snapshot {
            version,
            instance: Some(instance),
            metadata: Arc::new(metadata),
        };
        *lock(&self.state) = snap.clone();
        self.changed.notify_all();
        if let Some(path) = &self.state_file
            && let Err(e) = write_state(path, &snap)
        {
            log(&format!("write {}: {e}", path.display()));
        }
        Ok(version)
    }

    /// The current state.
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.state).clone()
    }

    /// The state once its version differs from `seen`, or the unchanged state after `timeout`.
    pub fn wait_change(&self, seen: u64, timeout: Duration) -> Snapshot {
        self.wait_change_unless(seen, timeout, PEER_POLL, || false)
            .unwrap_or_default()
    }

    /// [`Mds::wait_change`], checking `gone` every `poll` while it waits: `None` once it says
    /// the client left.
    fn wait_change_unless(
        &self,
        seen: u64,
        timeout: Duration,
        poll: Duration,
        mut gone: impl FnMut() -> bool,
    ) -> Option<Snapshot> {
        let deadline = Instant::now() + timeout;
        let mut g = lock(&self.state);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if g.version != seen || left.is_zero() {
                return Some(g.clone());
            }
            g = self
                .changed
                .wait_timeout(g, left.min(poll))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if g.version == seen {
                drop(g);
                if gone() {
                    return None;
                }
                g = lock(&self.state);
            }
        }
    }
}

/// `path`'s temp sibling: `<name>.tmp` in the same directory, so the rename is atomic.
fn tmp_sibling(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Writes `{"version":…,"instance":{…},"metadata":…}` to `path` through a temp sibling and a
/// rename, so a reader never sees half of it.
#[allow(clippy::disallowed_methods, reason = "the guest init has no propel_core::fsx")]
fn write_state(path: &Path, s: &Snapshot) -> io::Result<()> {
    #[derive(Serialize)]
    struct StateFile<'a> {
        version: u64,
        instance: &'a Option<MdsInstance>,
        metadata: &'a Value,
    }
    let body = serde_json::to_vec(&StateFile {
        version: s.version,
        instance: &s.instance,
        metadata: &s.metadata,
    })
    .map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = tmp_sibling(path);
    let r = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(&body)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// One response, always JSON.
#[derive(Debug, Clone, PartialEq)]
struct Response {
    status: u16,
    /// The state's version, sent as [`VERSION_HEADER`].
    version: Option<u64>,
    body: Vec<u8>,
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        431 => "Request Header Fields Too Large",
        _ => "Service Unavailable",
    }
}

impl Response {
    fn json<T: Serialize + ?Sized>(status: u16, version: Option<u64>, v: &T) -> Response {
        Response {
            status,
            version,
            body: serde_json::to_vec(v).expect("JSON values always serialise"),
        }
    }

    fn error(status: u16, msg: impl Into<String>) -> Response {
        Response::json(status, None, &serde_json::json!({ "error": msg.into() }))
    }

    /// The bytes on the wire; `head_only` (a `HEAD`) leaves the body out.
    fn encode(&self, head_only: bool) -> Vec<u8> {
        let mut h = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            self.status,
            reason(self.status),
            self.body.len()
        );
        if let Some(v) = self.version {
            h.push_str(&format!("{VERSION_HEADER}: {v}\r\n"));
        }
        if self.status == 405 {
            h.push_str("Allow: GET, HEAD\r\n");
        }
        h.push_str("Cache-Control: no-store\r\nConnection: close\r\n\r\n");
        let mut out = h.into_bytes();
        if !head_only {
            out.extend_from_slice(&self.body);
        }
        out
    }
}

/// A request line that parsed: `GET` or `HEAD`, the path and the raw query.
#[derive(Debug, PartialEq, Eq)]
struct Request<'a> {
    head_only: bool,
    path: &'a str,
    query: &'a str,
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The request line of `head` (headers are read and ignored).
fn parse_head(head: &[u8]) -> Result<Request<'_>, Response> {
    let bad = |why: &str| Response::error(400, format!("malformed request: {why}"));
    let text = std::str::from_utf8(head).map_err(|_| bad("not UTF-8"))?;
    let line = text.lines().next().unwrap_or_default();
    let parts: Vec<&str> = line.split(' ').collect();
    let [method, target, version] = parts[..] else {
        return Err(bad("the request line is not `METHOD TARGET HTTP/1.x`"));
    };
    if !is_token(method) || !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(bad("the request line is not `METHOD /path HTTP/1.x`"));
    }
    let head_only = match method {
        "GET" => false,
        "HEAD" => true,
        m => {
            return Err(Response::error(
                405,
                format!("{m} is not allowed; only GET and HEAD are"),
            ));
        }
    };
    let target = target.split_once('#').map_or(target, |(t, _)| t);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    Ok(Request {
        head_only,
        path,
        query,
    })
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// `s` with its `%XX` escapes decoded; it must decode to UTF-8.
fn percent_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let byte = match (
                b.get(i + 1).copied().and_then(hex),
                b.get(i + 2).copied().and_then(hex),
            ) {
                (Some(h), Some(l)) => h << 4 | l,
                _ => return Err(format!("bad percent-encoding in {s:?}")),
            };
            out.push(byte);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| format!("{s:?} does not percent-decode to UTF-8"))
}

/// One JSON-pointer reference token, its `~1` (`/`) and `~0` (`~`) unescaped (RFC 6901).
fn unescape_token(t: &str) -> Result<String, String> {
    let mut out = String::with_capacity(t.len());
    let mut it = t.chars();
    while let Some(c) = it.next() {
        if c != '~' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('0') => out.push('~'),
            Some('1') => out.push('/'),
            _ => return Err(format!("{t:?}: `~` must be followed by 0 or 1")),
        }
    }
    Ok(out)
}

/// The reference tokens of `pointer` (a path's part after `/v1/metadata`, so `""` or
/// `/a/b`), each percent-decoded, then unescaped.
pub fn pointer_tokens(pointer: &str) -> Result<Vec<String>, String> {
    let Some(rest) = pointer.strip_prefix('/') else {
        return Ok(Vec::new());
    };
    rest.split('/')
        .map(|seg| unescape_token(&percent_decode(seg)?))
        .collect()
}

/// The value `tokens` point at in `v`: an object's member, or an array's element at a
/// decimal index without leading zeros (RFC 6901; `-` points nowhere).
pub fn lookup<'a>(v: &'a Value, tokens: &[String]) -> Option<&'a Value> {
    tokens.iter().try_fold(v, |v, t| match v {
        Value::Object(m) => m.get(t),
        Value::Array(a) => {
            let canonical = t == "0" || (!t.starts_with('0') && t.bytes().all(|b| b.is_ascii_digit()));
            if canonical {
                a.get(t.parse::<usize>().ok()?)
            } else {
                None
            }
        }
        _ => None,
    })
}

/// A metadata route's long poll: `Some((wait, timeout))` when the query has `wait`, the
/// timeout `timeout_ms` (default and at most [`MAX_WAIT_MS`]). Other keys are ignored.
pub fn poll_params(query: &str) -> Result<Option<(u64, Duration)>, String> {
    let (mut wait, mut timeout_ms) = (None, None);
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let slot = match k {
            "wait" => &mut wait,
            "timeout_ms" => &mut timeout_ms,
            _ => continue,
        };
        let n = v
            .parse::<u64>()
            .map_err(|_| format!("{k} must be a non-negative integer, not {v:?}"))?;
        *slot = Some(n);
    }
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(MAX_WAIT_MS).min(MAX_WAIT_MS));
    Ok(wait.map(|w| (w, timeout)))
}

/// The response to `req`; `None` when the client left during a long poll.
fn route(mds: &Mds, req: &Request<'_>, poll: Duration, gone: impl FnMut() -> bool) -> Option<Response> {
    if req.path == "/v1/instance" {
        let s = mds.snapshot();
        return Some(match s.instance {
            Some(instance) if s.version > 0 => Response::json(
                200,
                Some(s.version),
                &InstanceView {
                    instance,
                    version: s.version,
                },
            ),
            _ => Response::error(503, "the instance is not set yet: the host has not pushed it"),
        });
    }
    let Some(pointer) = req.path.strip_prefix("/v1/metadata") else {
        return Some(Response::error(404, format!("no such route: {}", req.path)));
    };
    if !(pointer.is_empty() || pointer.starts_with('/')) {
        return Some(Response::error(404, format!("no such route: {}", req.path)));
    }
    let tokens = match pointer_tokens(pointer) {
        Ok(t) => t,
        Err(e) => return Some(Response::error(400, e)),
    };
    let snap = match poll_params(req.query) {
        Err(e) => return Some(Response::error(400, e)),
        Ok(None) => mds.snapshot(),
        Ok(Some((seen, timeout))) => mds.wait_change_unless(seen, timeout, poll, gone)?,
    };
    Some(match lookup(&snap.metadata, &tokens) {
        Some(v) => Response::json(200, Some(snap.version), v),
        None => Response {
            version: Some(snap.version),
            ..Response::error(404, format!("{pointer} is not in the metadata"))
        },
    })
}

/// Why no request head was read.
#[derive(Debug, PartialEq, Eq)]
enum HeadError {
    /// The client closed (or the socket failed) first: nothing to answer.
    Closed,
    TooLarge,
    TimedOut,
}

/// The request head (request line and headers, up to and including the blank line), read
/// within `timeout` in all.
fn read_head(s: &TcpStream, timeout: Duration) -> Result<Vec<u8>, HeadError> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let end = [&b"\r\n\r\n"[..], b"\n\n"]
            .iter()
            .filter_map(|t| buf.windows(t.len()).position(|w| w == *t).map(|p| p + t.len()))
            .min();
        // At most MAX_REQUEST_BYTES are ever read, so a head that ends is within the cap.
        if let Some(n) = end {
            buf.truncate(n);
            return Ok(buf);
        }
        if buf.len() >= MAX_REQUEST_BYTES {
            return Err(HeadError::TooLarge);
        }
        // Past the deadline the read waits 1 ms and times out (a zero timeout is refused).
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        s.set_read_timeout(Some(left)).map_err(|_| HeadError::Closed)?;
        let room = (MAX_REQUEST_BYTES - buf.len()).min(chunk.len());
        match (&*s).read(&mut chunk[..room]) {
            Ok(0) => return Err(HeadError::Closed),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err(HeadError::TimedOut);
            }
            Err(_) => return Err(HeadError::Closed),
        }
    }
}

/// Whether the client has closed its end: a non-blocking peek that reads EOF (or fails).
fn peer_closed(s: &TcpStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut b = [0u8; 1];
    // SAFETY: peeks at most one byte into `b` on our own socket.
    let n = unsafe {
        libc::recv(
            s.as_raw_fd(),
            b.as_mut_ptr().cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0 || (n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock)
}

/// Writes `bytes` (bounded by the stream's write timeout) and closes our side, then reads and
/// drops what the client still sends (an oversized head, a body), for at most `linger` and
/// [`DRAIN_MAX`] bytes: closing with unread input resets the connection, and the reset can
/// destroy the response before the client has read it.
fn send(s: &TcpStream, bytes: &[u8], linger: Duration) {
    let _ = (&*s).write_all(bytes);
    let _ = s.shutdown(Shutdown::Write);
    let deadline = Instant::now() + linger;
    let mut sink = [0u8; 4096];
    let mut budget = DRAIN_MAX;
    while budget > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
            return;
        }
        match (&*s).read(&mut sink) {
            Ok(0) | Err(_) => return,
            Ok(n) => budget = budget.saturating_sub(n),
        }
    }
}

/// Serves one connection: one request, one response.
fn handle(s: &TcpStream, mds: &Mds, limits: &Limits) {
    let _ = s.set_write_timeout(Some(limits.write_timeout));
    let (resp, head_only) = match read_head(s, limits.read_timeout) {
        Err(HeadError::Closed) => return,
        Err(HeadError::TooLarge) => (
            Response::error(431, format!("the request head exceeds {MAX_REQUEST_BYTES} bytes")),
            false,
        ),
        Err(HeadError::TimedOut) => (
            Response::error(
                408,
                format!(
                    "no complete request within {} ms",
                    limits.read_timeout.as_millis()
                ),
            ),
            false,
        ),
        Ok(head) => match parse_head(&head) {
            Err(r) => (r, false),
            Ok(req) => match route(mds, &req, limits.peer_poll, || peer_closed(s)) {
                Some(r) => (r, req.head_only),
                None => return,
            },
        },
    };
    send(s, &resp.encode(head_only), DRAIN_LINGER);
}

/// The server's bounds; [`Limits::default`] is the contract's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_connections: usize,
    /// For the whole request head.
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    /// How often a long poll checks that its client is still there.
    pub peer_poll: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONNECTIONS,
            read_timeout: READ_TIMEOUT,
            write_timeout: WRITE_TIMEOUT,
            peer_poll: PEER_POLL,
        }
    }
}

/// A connection's claim on one of the [`Limits::max_connections`] slots, released on drop.
#[derive(Debug)]
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The HTTP server over one [`Mds`].
#[derive(Debug)]
pub struct Server {
    mds: Arc<Mds>,
    limits: Limits,
    active: Arc<AtomicUsize>,
}

impl Server {
    pub fn new(mds: Arc<Mds>, limits: Limits) -> Server {
        Server {
            mds,
            limits,
            active: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Connections being served right now.
    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Accepts connections forever. Accept errors back off exponentially (to
    /// `ACCEPT_BACKOFF_MAX`) and are logged once per distinct error.
    pub fn run(&self, listener: TcpListener) -> ! {
        let mut backoff = Duration::from_millis(1);
        let mut last_err = None;
        loop {
            match listener.accept() {
                Ok((s, _)) => {
                    backoff = Duration::from_millis(1);
                    last_err = None;
                    self.dispatch(s);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let msg = e.to_string();
                    if last_err.as_ref() != Some(&msg) {
                        log(&format!("accept: {msg}"));
                        last_err = Some(msg);
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
                }
            }
        }
    }

    /// Hands `s` to a thread of its own, or answers `503` here when every slot is taken.
    fn dispatch(&self, s: TcpStream) {
        if self.active.fetch_add(1, Ordering::SeqCst) >= self.limits.max_connections {
            self.active.fetch_sub(1, Ordering::SeqCst);
            let _ = s.set_write_timeout(Some(REJECT_WRITE_TIMEOUT));
            let msg = format!("too many connections (at most {})", self.limits.max_connections);
            // No linger: the accept thread never waits on a client.
            return send(&s, &Response::error(503, msg).encode(false), Duration::ZERO);
        }
        let slot = Slot(self.active.clone());
        let (mds, limits) = (self.mds.clone(), self.limits);
        let spawned = std::thread::Builder::new()
            .name("mds-conn".into())
            .spawn(move || {
                let _slot = slot;
                handle(&s, &mds, &limits);
            });
        if let Err(e) = spawned {
            // The closure, its slot and the connection are dropped with the error.
            log(&format!("connection thread: {e}"));
        }
    }
}

/// Serves `mds` on `listener` with the contract's limits, forever.
pub fn serve(listener: TcpListener, mds: Arc<Mds>) -> ! {
    Server::new(mds, Limits::default()).run(listener)
}

/// Binds `addr` (`127.0.0.1:`[`propel_proto::mds::PORT`] in the guest) and serves `mds` on a
/// thread named `mds`; the bound address.
pub fn start(addr: SocketAddr, mds: Arc<Mds>) -> io::Result<SocketAddr> {
    let l = TcpListener::bind(addr)?;
    let bound = l.local_addr()?;
    std::thread::Builder::new()
        .name("mds".into())
        .spawn(move || serve(l, mds))?;
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::Ipv4Addr;

    fn instance(id: &str) -> MdsInstance {
        MdsInstance {
            id: id.into(),
            name: Some("lobby-1".into()),
            snapshot: "snp_1".into(),
            snapshot_name: Some("lobby".into()),
            slot: Some(2),
            created_at: "2026-12-12T00:00:00Z".into(),
        }
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn set_stores_the_state_and_refuses_version_0_and_oversized_metadata() {
        let m = Mds::new(None);
        assert_eq!(m.snapshot(), Snapshot::default());
        assert_eq!(*m.snapshot().metadata, json!({}));
        assert_eq!(m.set(1, instance("ins_1"), json!({"a": 1})), Ok(1));
        let s = m.snapshot();
        assert_eq!(
            (s.version, s.instance, &*s.metadata),
            (1, Some(instance("ins_1")), &json!({"a": 1}))
        );

        let e = m.set(0, instance("ins_2"), json!({})).unwrap_err();
        assert!(e.contains("version 0"), "{e}");
        let big = json!("x".repeat(propel_proto::mds::MAX_METADATA_BYTES));
        let e = m.set(2, instance("ins_2"), big).unwrap_err();
        assert!(e.contains("at most 65536"), "{e}");
        assert_eq!(m.snapshot().version, 1, "a refused set changes nothing");

        // A reset into another instance may go back to version 1.
        assert_eq!(m.set(1, instance("ins_9"), json!(null)), Ok(1));
        assert_eq!(m.snapshot().instance.unwrap().id, "ins_9");
    }

    #[test]
    fn wait_change_answers_at_once_wakes_on_set_and_times_out() {
        let m = Arc::new(Mds::new(None));
        // A different version: at once.
        let t = Instant::now();
        assert_eq!(m.wait_change(7, Duration::from_secs(30)).version, 0);
        assert!(t.elapsed() < Duration::from_secs(1));
        // The same version: the unchanged state at the timeout.
        let t = Instant::now();
        assert_eq!(m.wait_change(0, Duration::from_millis(60)).version, 0);
        assert!(t.elapsed() >= Duration::from_millis(60));
        // A waiter wakes within a few ms of `set`.
        let m2 = m.clone();
        let w = std::thread::spawn(move || {
            let s = m2.wait_change(0, Duration::from_secs(30));
            (s.version, Instant::now())
        });
        std::thread::sleep(Duration::from_millis(100));
        let set_at = Instant::now();
        m.set(1, instance("ins_1"), json!({})).unwrap();
        let (v, woke) = w.join().unwrap();
        assert_eq!(v, 1);
        assert!(woke.duration_since(set_at) < Duration::from_millis(50));
    }

    #[test]
    fn a_waiter_whose_client_left_gives_up_at_the_next_poll() {
        let m = Mds::new(None);
        let t = Instant::now();
        let mut polls = 0;
        let r = m.wait_change_unless(0, Duration::from_secs(30), Duration::from_millis(10), || {
            polls += 1;
            polls == 3
        });
        assert_eq!(r, None);
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_state_file_is_written_atomically_and_a_failed_write_is_tolerated() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("propel/metadata.json");
        let m = Mds::new(Some(path.clone()));
        m.set(3, instance("ins_1"), json!({"k": [1, 2]})).unwrap();
        let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            file,
            json!({"version": 3, "metadata": {"k": [1, 2]},
                   "instance": {"id":"ins_1","name":"lobby-1","snapshot":"snp_1","snapshot_name":"lobby",
                                "slot":2,"created_at":"2026-12-12T00:00:00Z"}})
        );
        m.set(4, instance("ins_1"), json!({})).unwrap();
        let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(file["version"], 4);
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["metadata.json"], "no temp file is left behind");

        // The parent is a file: the write fails, the state in memory still moves on.
        std::fs::write(d.path().join("file"), "").unwrap();
        let m = Mds::new(Some(d.path().join("file/metadata.json")));
        assert_eq!(m.set(1, instance("ins_1"), json!({"a": 1})), Ok(1));
        assert_eq!(*m.snapshot().metadata, json!({"a": 1}));

        // The rename fails (the target is a non-empty directory): the temp file goes.
        let target = d.path().join("dir");
        std::fs::create_dir_all(target.join("x")).unwrap();
        let snap = Snapshot::default();
        assert!(write_state(&target, &snap).is_err());
        assert!(!tmp_sibling(&target).exists());
        assert_eq!(tmp_sibling(&target), d.path().join("dir.tmp"));
    }

    #[test]
    fn pointer_tokens_percent_decode_then_unescape() {
        assert_eq!(pointer_tokens(""), Ok(vec![]));
        assert_eq!(pointer_tokens("/"), Ok(vec!["".to_string()]));
        assert_eq!(pointer_tokens("/a/b"), Ok(vec!["a".to_string(), "b".into()]));
        assert_eq!(
            pointer_tokens("/a~1b/m~0n/~01"),
            Ok(vec!["a/b".to_string(), "m~n".into(), "~1".into()])
        );
        assert_eq!(
            pointer_tokens("/a%20b/%2F/%7e1/%C3%A9"),
            Ok(vec!["a b".to_string(), "/".into(), "/".into(), "é".into()])
        );
        assert!(pointer_tokens("/a~2").unwrap_err().contains("followed by 0 or 1"));
        assert!(pointer_tokens("/a~").is_err());
        assert!(pointer_tokens("/%zz").unwrap_err().contains("percent-encoding"));
        assert!(pointer_tokens("/%4").is_err());
        assert!(pointer_tokens("/%+1").is_err());
        assert!(pointer_tokens("/%FF").unwrap_err().contains("UTF-8"));
    }

    #[test]
    fn lookup_follows_rfc_6901() {
        let v = json!({"a": {"b": [10, 20, {"c": true}]}, "": 1, "x": 5});
        let t = |p: &str| pointer_tokens(p).unwrap();
        assert_eq!(lookup(&v, &t("")), Some(&v));
        assert_eq!(lookup(&v, &t("/a/b/1")), Some(&json!(20)));
        assert_eq!(lookup(&v, &t("/a/b/2/c")), Some(&json!(true)));
        assert_eq!(lookup(&v, &t("/a/b/0")), Some(&json!(10)));
        assert_eq!(lookup(&v, &t("/")), Some(&json!(1)));
        for miss in [
            "/nope",
            "/a/b/3",
            "/a/b/01",
            "/a/b/-",
            "/a/b/+1",
            "/a/b/",
            "/x/y",
            "/a/b/99999999999999999999999",
        ] {
            assert_eq!(lookup(&v, &t(miss)), None, "{miss}");
        }
    }

    #[test]
    fn poll_params_parse_clamp_and_ignore_other_keys() {
        assert_eq!(poll_params(""), Ok(None));
        assert_eq!(poll_params("timeout_ms=5&x=y"), Ok(None));
        assert_eq!(
            poll_params("wait=3"),
            Ok(Some((3, Duration::from_millis(MAX_WAIT_MS))))
        );
        assert_eq!(
            poll_params("wait=3&timeout_ms=100&foo&&bar=baz"),
            Ok(Some((3, Duration::from_millis(100))))
        );
        assert_eq!(
            poll_params("timeout_ms=99999999&wait=0"),
            Ok(Some((0, Duration::from_millis(30_000))))
        );
        assert!(poll_params("wait=x").unwrap_err().contains("wait must be"));
        assert!(poll_params("wait=").is_err());
        assert!(
            poll_params("wait=1&timeout_ms=-1")
                .unwrap_err()
                .contains("timeout_ms must be")
        );
    }

    #[test]
    fn parse_head_reads_the_request_line() {
        fn ok(h: &str) -> Request<'_> {
            parse_head(h.as_bytes()).unwrap()
        }
        assert_eq!(
            ok("GET /v1/metadata?wait=1#frag HTTP/1.1\r\nHost: x\r\n\r\n"),
            Request {
                head_only: false,
                path: "/v1/metadata",
                query: "wait=1"
            }
        );
        assert!(ok("HEAD /v1/instance HTTP/1.0\n\n").head_only);
        assert_eq!(ok("HEAD /v1/instance HTTP/1.0\n\n").query, "");
        let status = |h: &[u8]| parse_head(h).unwrap_err().status;
        for bad in [
            &b"GARBAGE\r\n\r\n"[..],
            b"GET /v1/metadata\r\n\r\n",
            b"GET  /v1/metadata HTTP/1.1\r\n\r\n",
            b"GET v1/metadata HTTP/1.1\r\n\r\n",
            b"GET http://x/v1/metadata HTTP/1.1\r\n\r\n",
            b"GET / HTTP/2.0\r\n\r\n",
            b"G(T / HTTP/1.1\r\n\r\n",
            b"GET /\xff HTTP/1.1\r\n\r\n",
            b"\r\n\r\n",
        ] {
            assert_eq!(status(bad), 400, "{}", String::from_utf8_lossy(bad));
        }
        assert_eq!(status(b"POST /v1/metadata HTTP/1.1\r\n\r\n"), 405);
        assert_eq!(status(b"DELETE / HTTP/1.1\r\n\r\n"), 405);
    }

    #[test]
    fn responses_carry_their_headers_and_reasons() {
        for (s, r) in [
            (200, "OK"),
            (400, "Bad Request"),
            (404, "Not Found"),
            (405, "Method Not Allowed"),
            (408, "Request Timeout"),
            (431, "Request Header Fields Too Large"),
            (503, "Service Unavailable"),
        ] {
            assert_eq!(reason(s), r);
        }
        let r = Response::json(200, Some(4), &json!({"a": 1}));
        let wire = String::from_utf8(r.encode(false)).unwrap();
        assert_eq!(
            wire,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\
             Propel-Metadata-Version: 4\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{\"a\":1}"
        );
        assert!(String::from_utf8(r.encode(true)).unwrap().ends_with("\r\n\r\n"));
        let e = String::from_utf8(Response::error(405, "no").encode(false)).unwrap();
        assert!(
            e.contains("Allow: GET, HEAD\r\n") && e.ends_with("{\"error\":\"no\"}"),
            "{e}"
        );
        assert!(!e.contains(VERSION_HEADER));
    }

    // --- over real sockets ---

    /// A parsed response: status, headers (names lowercased) and body.
    #[derive(Debug)]
    struct Got {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Got {
        fn header(&self, name: &str) -> Option<&str> {
            let name = name.to_ascii_lowercase();
            self.headers
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.as_str())
        }
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {:?}", self.body))
        }
        fn version(&self) -> Option<u64> {
            self.header(VERSION_HEADER).map(|v| v.parse().unwrap())
        }
    }

    fn read_response(mut s: TcpStream) -> Got {
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("a complete head")
            + 4;
        let head = std::str::from_utf8(&raw[..end]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
        let headers = lines
            .filter(|l| !l.is_empty())
            .map(|l| {
                let (k, v) = l.split_once(": ").unwrap();
                (k.to_ascii_lowercase(), v.to_string())
            })
            .collect();
        let got = Got {
            status,
            headers,
            body: raw[end..].to_vec(),
        };
        assert_eq!(got.header("connection"), Some("close"));
        assert_eq!(got.header("content-type"), Some("application/json"));
        got
    }

    fn raw(addr: SocketAddr, req: &[u8]) -> Got {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(req).unwrap();
        read_response(s)
    }

    fn get(addr: SocketAddr, target: &str) -> Got {
        let got = raw(
            addr,
            format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes(),
        );
        assert_eq!(
            got.header("content-length"),
            Some(got.body.len().to_string().as_str())
        );
        got
    }

    fn server(limits: Limits) -> (Arc<Mds>, Arc<Server>, SocketAddr) {
        let mds = Arc::new(Mds::new(None));
        let srv = Arc::new(Server::new(mds.clone(), limits));
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let s = srv.clone();
        std::thread::spawn(move || s.run(l));
        (mds, srv, addr)
    }

    fn fast() -> Limits {
        Limits {
            read_timeout: Duration::from_millis(300),
            peer_poll: Duration::from_millis(10),
            ..Limits::default()
        }
    }

    #[test]
    fn the_routes_serve_the_state() {
        let (mds, _srv, a) = server(fast());
        // Before the first set.
        let r = get(a, "/v1/instance");
        assert_eq!(r.status, 503);
        assert!(r.json()["error"].as_str().unwrap().contains("not set"));
        assert_eq!(r.version(), None);
        let r = get(a, "/v1/metadata");
        assert_eq!((r.status, r.version(), r.json()), (200, Some(0), json!({})));

        let md = json!({"match": {"id": 7, "teams": ["red", "blue"]}, "a/b": 1, "m~n": 2, "sp ace": 3});
        mds.set(2, instance("ins_1"), md.clone()).unwrap();
        let r = get(a, "/v1/instance");
        assert_eq!((r.status, r.version()), (200, Some(2)));
        assert_eq!(
            r.json(),
            json!({"id":"ins_1","name":"lobby-1","snapshot":"snp_1","snapshot_name":"lobby","slot":2,
                   "created_at":"2026-12-12T00:00:00Z","version":2})
        );
        assert_eq!(
            get(a, "/v1/instance?wait=2").status,
            200,
            "the instance route ignores queries"
        );
        let r = get(a, "/v1/metadata");
        assert_eq!((r.status, r.version(), r.json()), (200, Some(2), md));
        assert_eq!(r.header("cache-control"), Some("no-store"));

        for (p, want) in [
            ("/v1/metadata/match/id", json!(7)),
            ("/v1/metadata/match/teams/1", json!("blue")),
            ("/v1/metadata/a~1b", json!(1)),
            ("/v1/metadata/a%2Fb", json!(1)),
            ("/v1/metadata/m~0n", json!(2)),
            ("/v1/metadata/sp%20ace?unknown=1", json!(3)),
        ] {
            let r = get(a, p);
            assert_eq!((r.status, r.version(), r.json()), (200, Some(2), want), "{p}");
        }
        for p in [
            "/v1/metadata/nope",
            "/v1/metadata/match/teams/2",
            "/v1/metadata/match/teams/01",
        ] {
            let r = get(a, p);
            assert_eq!((r.status, r.version()), (404, Some(2)), "{p}");
            assert!(
                r.json()["error"]
                    .as_str()
                    .unwrap()
                    .contains("not in the metadata"),
                "{p}"
            );
        }
        for p in [
            "/v1/metadata/%zz",
            "/v1/metadata/a~2",
            "/v1/metadata?wait=x",
            "/v1/metadata/a?timeout_ms=1.5&wait=1",
        ] {
            let r = get(a, p);
            assert_eq!((r.status, r.version()), (400, None), "{p}");
        }
        for p in ["/", "/v1", "/v1/metadatax", "/v1/instances", "/v2/metadata"] {
            let r = get(a, p);
            assert_eq!(r.status, 404, "{p}");
            assert_eq!(r.json()["error"], format!("no such route: {p}"));
        }
    }

    #[test]
    fn head_post_malformed_and_oversized_requests() {
        let (mds, _srv, a) = server(fast());
        mds.set(1, instance("ins_1"), json!({"a": 1})).unwrap();
        let r = raw(a, b"HEAD /v1/metadata HTTP/1.1\r\n\r\n");
        assert_eq!(
            (r.status, r.version(), r.header("content-length")),
            (200, Some(1), Some("7"))
        );
        assert!(r.body.is_empty());

        let r = raw(a, b"POST /v1/metadata HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
        assert_eq!((r.status, r.header("allow")), (405, Some("GET, HEAD")));
        assert!(r.json()["error"].as_str().unwrap().contains("POST"));

        let r = raw(a, b"GET /v1/metadata\r\n\r\n");
        assert_eq!(r.status, 400);
        assert!(
            r.json()["error"]
                .as_str()
                .unwrap()
                .starts_with("malformed request")
        );

        // Bare LF line endings are accepted.
        assert_eq!(raw(a, b"GET /v1/metadata/a HTTP/1.0\n\n").json(), json!(1));

        // A head over 4 KiB, with or without its end: 431.
        let mut big = b"GET /v1/metadata HTTP/1.1\r\nX: ".to_vec();
        big.extend(std::iter::repeat_n(b'x', MAX_REQUEST_BYTES));
        assert_eq!(raw(a, &big).status, 431);
        big.extend_from_slice(b"\r\n\r\n");
        assert_eq!(raw(a, &big).status, 431);
        // The terminator just past the cap is still too large; just inside it is fine.
        let line = b"GET /v1/metadata HTTP/1.1\r\nX: ";
        let mut edge = line.to_vec();
        edge.extend(std::iter::repeat_n(b'x', MAX_REQUEST_BYTES - line.len() - 4));
        edge.extend_from_slice(b"\r\n\r\n");
        assert_eq!(edge.len(), MAX_REQUEST_BYTES);
        assert_eq!(raw(a, &edge).status, 200);
        edge.insert(line.len(), b'x');
        assert_eq!(raw(a, &edge).status, 431);
    }

    #[test]
    fn long_polls_answer_at_once_wake_on_set_and_time_out() {
        let (mds, srv, a) = server(fast());
        mds.set(1, instance("ins_1"), json!({"n": 1})).unwrap();
        // Another version than the current one: at once.
        let t = Instant::now();
        let r = get(a, "/v1/metadata?wait=0");
        assert_eq!((r.version(), r.json()), (Some(1), json!({"n": 1})));
        assert!(t.elapsed() < Duration::from_secs(5));
        // The current version and a short timeout: the unchanged state, then.
        let t = Instant::now();
        let r = get(a, "/v1/metadata/n?wait=1&timeout_ms=150");
        assert!(t.elapsed() >= Duration::from_millis(150));
        assert_eq!((r.status, r.version(), r.json()), (200, Some(1), json!(1)));
        // Woken by `set`, within 50 ms.
        let poll = std::thread::spawn(move || {
            let r = get(a, "/v1/metadata?wait=1&timeout_ms=99999999");
            (r, Instant::now())
        });
        wait_until("the long poll to be waiting", || srv.active() == 1);
        std::thread::sleep(Duration::from_millis(50));
        let set_at = Instant::now();
        mds.set(2, instance("ins_1"), json!({"n": 2})).unwrap();
        let (r, done) = poll.join().unwrap();
        assert_eq!((r.status, r.version(), r.json()), (200, Some(2), json!({"n": 2})));
        let took = done.duration_since(set_at);
        assert!(took < Duration::from_millis(50), "{took:?}");
    }

    #[test]
    fn a_long_poll_whose_client_hangs_up_frees_its_slot() {
        let (_mds, srv, a) = server(fast());
        let mut s = TcpStream::connect(a).unwrap();
        s.write_all(b"GET /v1/metadata?wait=0 HTTP/1.1\r\n\r\n").unwrap();
        wait_until("the long poll to be waiting", || srv.active() == 1);
        drop(s);
        wait_until("the slot to be freed", || srv.active() == 0);
    }

    #[test]
    fn a_slow_client_is_cut_at_the_read_timeout() {
        let (_mds, srv, a) = server(fast());
        let mut s = TcpStream::connect(a).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let t = Instant::now();
        s.write_all(b"GET /v1/meta").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        s.write_all(b"data HTTP/1.1\r\n").unwrap(); // still no end of the head
        let r = read_response(s);
        assert_eq!(r.status, 408);
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_secs(5),
            "{took:?}"
        );
        wait_until("the slot to be freed", || srv.active() == 0);
        // A client that connects and leaves gets nothing and frees its slot.
        drop(TcpStream::connect(a).unwrap());
        wait_until("the slot to be freed", || srv.active() == 0);
    }

    #[test]
    fn a_client_that_resets_mid_head_gets_nothing_and_frees_its_slot() {
        use std::os::fd::AsRawFd;
        let (_mds, srv, a) = server(Limits {
            read_timeout: Duration::from_secs(30),
            ..Limits::default()
        });
        let mut s = TcpStream::connect(a).unwrap();
        s.write_all(b"GET /v1/meta").unwrap();
        wait_until("the connection to be served", || srv.active() == 1);
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: SO_LINGER with a valid struct of the stated size on our own socket; with a
        // zero linger the close below sends a reset.
        let r = unsafe {
            libc::setsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&linger as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(r, 0);
        drop(s);
        wait_until("the slot to be freed", || srv.active() == 0);
    }

    #[test]
    fn the_seventeenth_connection_gets_503() {
        let (mds, srv, a) = server(Limits {
            read_timeout: Duration::from_secs(30),
            ..Limits::default()
        });
        mds.set(1, instance("ins_1"), json!({})).unwrap();
        let held: Vec<TcpStream> = (0..MAX_CONNECTIONS)
            .map(|_| TcpStream::connect(a).unwrap())
            .collect();
        wait_until("16 connections", || srv.active() == MAX_CONNECTIONS);
        let s = TcpStream::connect(a).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let r = read_response(s);
        assert_eq!(r.status, 503);
        assert_eq!(r.json(), json!({"error": "too many connections (at most 16)"}));
        assert_eq!(srv.active(), MAX_CONNECTIONS);
        // One held connection finishes its request; the next one is served again.
        let mut first = held.into_iter();
        let mut one = first.next().unwrap();
        one.write_all(b"GET /v1/metadata HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(read_response(one).status, 200);
        wait_until("a free slot", || srv.active() < MAX_CONNECTIONS);
        let rest: Vec<_> = first.collect();
        assert_eq!(get(a, "/v1/metadata").status, 200);
        drop(rest);
        wait_until("every slot to be freed", || srv.active() == 0);
    }

    #[test]
    fn start_binds_and_serves_and_reports_a_bind_failure() {
        let mds = Arc::new(Mds::new(None));
        mds.set(5, instance("ins_1"), json!({"x": true})).unwrap();
        let addr = start((Ipv4Addr::LOCALHOST, 0).into(), mds.clone()).unwrap();
        let r = get(addr, "/v1/metadata/x");
        assert_eq!((r.status, r.version(), r.json()), (200, Some(5), json!(true)));
        assert!(start(addr, mds).is_err(), "the port is taken");
    }

    #[test]
    fn limits_default_to_the_contract() {
        assert_eq!(
            Limits::default(),
            Limits {
                max_connections: 16,
                read_timeout: Duration::from_secs(5),
                write_timeout: WRITE_TIMEOUT,
                peer_poll: PEER_POLL,
            }
        );
    }
}
