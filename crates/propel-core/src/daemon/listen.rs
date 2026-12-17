//! The daemon's listeners and lifetime (spec §5.2, §3.2): the Unix socket (`root:propel 0660`,
//! each connection's peer credentials logged), the localhost TCP port behind a bearer token,
//! systemd socket activation (`LISTEN_FDS`), and the run loop that ends on SIGTERM/SIGINT or
//! idle exit and then shuts the backend down.
//!
//! The daemon runs on Linux (and the Unix socket parts build on any Unix); on Windows only the
//! TCP listener exists, which is what the CLI's tests serve their fake daemon on there.

use super::Backend;
use super::http::{Activity, ApiError, router};
use crate::{PropelError, Result};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// The first fd systemd passes (`SD_LISTEN_FDS_START`).
#[cfg(unix)]
pub const LISTEN_FDS_START: RawFd = 3;
/// The API token's file name (in `$PROPEL_HOME`).
pub const TOKEN_FILE: &str = "api-token";
/// How often idle exit checks.
const IDLE_CHECK: Duration = Duration::from_secs(1);

/// Why [`run_until`] returned, once every listener served and the backend shut down cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// SIGTERM/SIGINT (or the stop future a test passes).
    Signal,
    /// `--idle-exit` ran out with nothing running ([`Backend::busy`] false): the only exit
    /// after which `--idle-poweroff` powers the machine off.
    Idle,
}

/// Where and how the daemon listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenConfig {
    /// The Unix socket (unless systemd passed one).
    pub unix: PathBuf,
    /// The token-authenticated TCP listener (`None`: `--http off`).
    pub http: Option<SocketAddr>,
    /// The API token file (created on first start).
    pub token_path: PathBuf,
    /// The `propel` group: owns the socket and can read the token.
    pub group: Option<u32>,
    /// `--idle-exit`: exit after this long without requests or anything running.
    pub idle_exit: Option<Duration>,
    /// Take listeners systemd passes (`LISTEN_FDS`); a `--session` daemon binds its own.
    pub activation: bool,
}

/// The gid of `group` in an `/etc/group` text.
pub fn group_gid(etc_group: &str, group: &str) -> Option<u32> {
    etc_group.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next() == Some(group)).then(|| f.nth(1)?.parse().ok())?
    })
}

/// The `propel` group's gid on this host.
pub fn propel_gid() -> Option<u32> {
    group_gid(&std::fs::read_to_string("/etc/group").ok()?, crate::setup::GROUP)
}

fn chown(path: &Path, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
    crate::fsx::lchown(path, uid, gid).map_err(|e| PropelError::io("chown", path, e))
}

/// Makes the token file `0640`, owned `root:<gid>` (as root): an existing one too, so a token
/// copied in by hand never stays world-readable.
fn protect_token(path: &Path, gid: Option<u32>) -> Result<()> {
    crate::fsx::chmod(path, 0o640)?;
    if gid.is_some() && crate::is_root() {
        chown(path, Some(0), gid)?;
    }
    Ok(())
}

/// The API token at `path`: read, or generated (32 random bytes, hex) on first use; either way
/// the file is `0640` `root:<gid>`.
pub fn load_or_create_token(path: &Path, gid: Option<u32>) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(t) if !t.trim().is_empty() => {
            protect_token(path, gid)?;
            return Ok(t.trim().to_owned());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(PropelError::io("read", path, e)),
    }
    let token = hex::encode(crate::store::random_bytes::<32>());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    }
    crate::fsx::write_atomic(path, format!("{token}\n").as_bytes(), 0o640)?;
    protect_token(path, gid)?;
    Ok(token)
}

#[cfg(unix)]
/// The fds systemd passed this process (`LISTEN_PID` must be ours).
pub fn inherited_fds(listen_pid: Option<&str>, listen_fds: Option<&str>, pid: u32) -> Vec<RawFd> {
    if listen_pid.and_then(|p| p.trim().parse::<u32>().ok()) != Some(pid) {
        return Vec::new();
    }
    let n: RawFd = listen_fds.and_then(|n| n.trim().parse().ok()).unwrap_or(0);
    (LISTEN_FDS_START..LISTEN_FDS_START + n.clamp(0, 64)).collect()
}

#[cfg(unix)]
/// The address family of `fd` if it is a listening stream socket (`None` for anything else: a
/// datagram socket, a connected one, not a socket at all).
fn family(fd: RawFd) -> Option<libc::sa_family_t> {
    let int_opt = |opt: libc::c_int| {
        let mut v: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: getsockopt into an int of the size we pass.
        let ok =
            unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, opt, (&raw mut v).cast(), &raw mut len) == 0 };
        ok.then_some(v)
    };
    // macOS has no SO_ACCEPTCONN for getsockopt (ENOPROTOOPT): there, stream is the check.
    if int_opt(libc::SO_TYPE)? != libc::SOCK_STREAM || int_opt(libc::SO_ACCEPTCONN) == Some(0) {
        return None;
    }
    // SAFETY: getsockname into a zeroed sockaddr_storage of the size we pass.
    unsafe {
        let mut ss: libc::sockaddr_storage = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        (libc::getsockname(fd, (&raw mut ss).cast(), &raw mut len) == 0).then_some(ss.ss_family)
    }
}

#[cfg(unix)]
/// Listeners systemd passed: the Unix one and the TCP one, if any. Each is made close-on-exec
/// (systemd passes them inheritable; no Firecracker may hold the API socket).
fn systemd_listeners() -> (
    Option<std::os::unix::net::UnixListener>,
    Option<std::net::TcpListener>,
) {
    adopt(inherited_fds(
        std::env::var("LISTEN_PID").ok().as_deref(),
        std::env::var("LISTEN_FDS").ok().as_deref(),
        std::process::id(),
    ))
}

#[cfg(unix)]
/// Takes ownership of the listening sockets `fds`: the first Unix one and the first TCP one,
/// close-on-exec. Any other fd is left alone.
fn adopt(
    fds: Vec<RawFd>,
) -> (
    Option<std::os::unix::net::UnixListener>,
    Option<std::net::TcpListener>,
) {
    let (mut unix, mut tcp) = (None, None);
    for fd in fds {
        // SAFETY: fcntl on an fd systemd handed us.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        match family(fd).map(i32::from) {
            // SAFETY: systemd passed us this listening socket; we own it from here on.
            Some(libc::AF_UNIX) if unix.is_none() => {
                unix = Some(unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) });
            }
            // SAFETY: as above.
            Some(libc::AF_INET | libc::AF_INET6) if tcp.is_none() => {
                tcp = Some(unsafe { std::net::TcpListener::from_raw_fd(fd) });
            }
            _ => {}
        }
    }
    (unix, tcp)
}

#[cfg(unix)]
/// Binds the Unix socket at `path`: a stale file is replaced, a live daemon's is `in_use`. Mode
/// `0660`, owned `root:<gid>` (as root).
pub fn bind_unix(path: &Path, gid: Option<u32>) -> Result<std::os::unix::net::UnixListener> {
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return Err(PropelError::InUse {
            kind: "socket".into(),
            id: path.display().to_string(),
            dependents: vec!["another propel daemon".into()],
        });
    }
    let _ = std::fs::remove_file(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    }
    let l = std::os::unix::net::UnixListener::bind(path).map_err(|e| PropelError::io("bind", path, e))?;
    crate::fsx::chmod(path, 0o660)?;
    if gid.is_some() && crate::is_root() {
        chown(path, Some(0), gid)?;
    }
    Ok(l)
}

#[cfg(unix)]
/// A Unix listener that logs each connection's peer credentials.
struct PeerLogged(tokio::net::UnixListener);

#[cfg(unix)]
impl axum::serve::Listener for PeerLogged {
    type Io = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok((s, a)) => {
                    if let Ok(c) = s.peer_cred() {
                        crate::logln!(
                            "propel-engine serve: connection from pid {} uid {} gid {}",
                            c.pid().map_or_else(|| "?".to_owned(), |p| p.to_string()),
                            c.uid(),
                            c.gid()
                        );
                    }
                    return (s, a);
                }
                // EMFILE and friends: back off instead of spinning.
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// The most connections the TCP listener serves at once: past it, new ones wait in the kernel's
/// backlog, so a flood of idle clients can't exhaust the daemon's file descriptors (its unit
/// raises `LimitNOFILE` too).
pub const MAX_TCP_CONNECTIONS: usize = 256;

/// How long a TCP connection may go with no request being served and nothing written before it
/// is closed: a client that connects and sends nothing (or trickles a request's head, or keeps
/// asking without the token, which closes the connection anyway) can't hold one of the
/// [`MAX_TCP_CONNECTIONS`] for long. A request in flight, however long, or a stream's keepalives
/// keep it open.
pub const TCP_IDLE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(30)
};

/// What a connection's requests tell its idle timer ([`TCP_IDLE`]).
#[derive(Debug, Default)]
pub struct ConnState {
    /// Requests being served on it now.
    serving: AtomicUsize,
    /// Counts every start and end of a request and every write: progress.
    progress: AtomicU64,
}

/// A [`Capped`] connection's peer address and its [`ConnState`], the requests' `ConnectInfo`.
#[derive(Debug, Clone)]
pub struct Conn<A> {
    pub addr: A,
    state: Arc<ConnState>,
}

impl<L> axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, Capped<L>>> for Conn<L::Addr>
where
    L: axum::serve::Listener,
    L::Io: Unpin,
    L::Addr: Clone + Sync,
{
    fn connect_info(s: axum::serve::IncomingStream<'_, Capped<L>>) -> Self {
        s.remote_addr().clone()
    }
}

/// A request on a [`Conn`]: being served until dropped.
struct Serving(Arc<ConnState>);

impl Serving {
    fn new(state: Arc<ConnState>) -> Serving {
        state.serving.fetch_add(1, Ordering::SeqCst);
        state.progress.fetch_add(1, Ordering::SeqCst);
        Serving(state)
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.serving.fetch_sub(1, Ordering::SeqCst);
        self.0.progress.fetch_add(1, Ordering::SeqCst);
    }
}

/// The TCP router's outermost layer: a request in flight keeps its connection from idling out.
async fn track_serving(req: Request, next: Next) -> Response {
    let _serving = req
        .extensions()
        .get::<axum::extract::ConnectInfo<Conn<SocketAddr>>>()
        .map(|c| Serving::new(c.0.state.clone()));
    next.run(req).await
}

/// A listener that holds one of `permits` per open connection, accepting only while one is
/// free.
struct Capped<L> {
    inner: L,
    permits: Arc<tokio::sync::Semaphore>,
}

impl<L> Capped<L> {
    fn new(inner: L, max: usize) -> Capped<L> {
        Capped {
            inner,
            permits: Arc::new(tokio::sync::Semaphore::new(max)),
        }
    }
}

impl<L: axum::serve::Listener> axum::serve::Listener for Capped<L>
where
    L::Io: Unpin,
{
    type Io = Permitted<L::Io>;
    type Addr = Conn<L::Addr>;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        let (io, addr) = self.inner.accept().await;
        let state = Arc::new(ConnState::default());
        let io = Permitted {
            io,
            state: state.clone(),
            idle: Box::pin(tokio::time::sleep(TCP_IDLE)),
            seen: 0,
            _permit: permit,
        };
        (io, Conn { addr, state })
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(Conn {
            addr: self.inner.local_addr()?,
            state: Arc::default(),
        })
    }
}

/// A connection and its [`Capped`] permit, handed back when it closes — which it is, at its next
/// read, once it idled for [`TCP_IDLE`] (no request served, nothing written).
struct Permitted<S> {
    io: S,
    state: Arc<ConnState>,
    idle: std::pin::Pin<Box<tokio::time::Sleep>>,
    /// `state.progress` when the idle timer was last set.
    seen: u64,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Permitted<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.idle.as_mut().poll(cx).is_ready() {
            let p = this.state.progress.load(Ordering::SeqCst);
            if this.state.serving.load(Ordering::SeqCst) == 0 && p == this.seen {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "an idle API connection",
                )));
            }
            this.seen = p;
            this.idle.as_mut().reset(tokio::time::Instant::now() + TCP_IDLE);
            // Registers the new deadline's wakeup.
            let _ = this.idle.as_mut().poll(cx);
        }
        std::pin::Pin::new(&mut this.io).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Permitted<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let r = std::pin::Pin::new(&mut self.io).poll_write(cx, buf);
        if matches!(r, std::task::Poll::Ready(Ok(n)) if n > 0) {
            self.state.progress.fetch_add(1, Ordering::SeqCst);
        }
        r
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Constant-time equality (the token check must not leak a prefix).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The TCP listener's guard: `Authorization: Bearer <token>`, else 401 `unauthorized`.
pub async fn require_token(State(token): State<Arc<str>>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    if given.is_some_and(|t| ct_eq(t.as_bytes(), token.as_bytes())) {
        return next.run(req).await;
    }
    let message = if given.is_none() {
        "missing `Authorization: Bearer <token>`; the token is in /var/lib/propel/api-token (group propel)"
    } else {
        "wrong API token; use the one in /var/lib/propel/api-token (group propel)"
    };
    let mut r = ApiError(PropelError::Unauthorized {
        message: message.into(),
    })
    .into_response();
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    // Not kept open for another try: a client without the token holds no connection.
    r.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    r.headers_mut().insert(
        propel_proto::api::API_HEADER,
        HeaderValue::from(propel_proto::API_VERSION),
    );
    r
}

/// The router a TCP listener serves: every route behind the token.
pub fn tcp_router(backend: Arc<dyn Backend>, activity: Arc<Activity>, token: &str) -> axum::Router {
    let token: Arc<str> = Arc::from(token);
    router(backend, activity)
        .layer(axum::middleware::from_fn_with_state(token, require_token))
        .layer(axum::middleware::from_fn(track_serving))
}

/// Waits for Ctrl-C (Windows has no SIGTERM).
#[cfg(not(unix))]
async fn stop_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Waits for SIGTERM or SIGINT.
#[cfg(unix)]
async fn stop_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt()))
    else {
        // Without signal handlers the daemon can only be killed; wait forever.
        std::future::pending::<()>().await;
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// Runs the daemon until SIGTERM/SIGINT (or idle exit), then shuts `backend` down and returns
/// why. In order (spec §3.2): stop accepting, [`Backend::shutdown`], remove the socket it bound.
pub fn run(backend: Arc<dyn Backend>, cfg: &ListenConfig) -> Result<ExitReason> {
    ignore_sigpipe();
    run_until(backend, cfg, stop_signal(), |_| {})
}

/// The daemon ignores SIGPIPE: `propel-engine`'s `main` restores its default for the CLI
/// (`propel-engine … | head` ends quietly), but in the daemon one write to a Unix socket whose peer
/// is gone — a killed VM's vsock, an API client that hung up — would end it at once, unlogged, and
/// systemd counts death by SIGPIPE as a clean exit. Ignored, that write fails with `EPIPE` instead.
pub fn ignore_sigpipe() {
    // SAFETY: SIG_IGN is a valid disposition; changing one is async-signal-safe and process-wide.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// [`run`] until `stop` resolves; `ready` gets the TCP listener's address (if any) once every
/// listener is up. An error means the daemon never served (a listener that could not open) or
/// its shutdown did not finish (it panicked): never an [`ExitReason`].
pub fn run_until(
    backend: Arc<dyn Backend>,
    cfg: &ListenConfig,
    stop: impl Future<Output = ()>,
    ready: impl FnOnce(Option<SocketAddr>),
) -> Result<ExitReason> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("propel-api")
        .build()
        .map_err(|e| PropelError::Internal(format!("tokio runtime: {e}")))?;
    let activity = Arc::new(Activity::default());
    // This run bound the Unix socket (so it removes it), rather than systemd or a live daemon.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut bound = false;
    // Every listener served: from here on the backend is shut down in the run itself.
    let mut served = false;
    let result = rt.block_on(async {
        #[cfg(unix)]
        let (unix, sd_tcp, activated) = {
            let (sd_unix, sd_tcp) = if cfg.activation {
                systemd_listeners()
            } else {
                (None, None)
            };
            let activated = sd_unix.is_some();
            let unix = match sd_unix {
                Some(l) => l,
                None => {
                    let l = bind_unix(&cfg.unix, cfg.group)?;
                    bound = true;
                    l
                }
            };
            unix.set_nonblocking(true)
                .map_err(|e| PropelError::io("listen", &cfg.unix, e))?;
            let unix = tokio::net::UnixListener::from_std(unix)
                .map_err(|e| PropelError::io("listen", &cfg.unix, e))?;
            (unix, sd_tcp, activated)
        };
        #[cfg(not(unix))]
        let (sd_tcp, activated) = match cfg.http {
            Some(_) => (None::<std::net::TcpListener>, false),
            None => {
                return Err(PropelError::EnvUnsupported {
                    message: "on Windows the daemon listens on TCP only".into(),
                    remedy: Some("--http 127.0.0.1:7171".into()),
                });
            }
        };
        let tcp = match (sd_tcp, cfg.http) {
            (Some(l), _) => Some(l),
            (None, Some(addr)) => Some(std::net::TcpListener::bind(addr).map_err(|e| {
                PropelError::Internal(format!(
                    "bind --http {addr}: {e} (another daemon? `--http off` disables it)"
                ))
            })?),
            (None, None) => None,
        };
        // The token exists before either listener serves: a client that has its first answer on
        // the socket (setup-engine, after `/v1/health`) can read the token at once.
        let tcp = match tcp {
            Some(l) => {
                let addr = l.local_addr().ok();
                let token = load_or_create_token(&cfg.token_path, cfg.group)?;
                l.set_nonblocking(true)
                    .map_err(|e| PropelError::Internal(format!("listen {addr:?}: {e}")))?;
                let l = tokio::net::TcpListener::from_std(l)
                    .map_err(|e| PropelError::Internal(format!("listen {addr:?}: {e}")))?;
                Some((l, addr, token))
            }
            None => None,
        };
        let mut tasks = Vec::new();
        let mut tcp_addr = None;
        #[cfg(unix)]
        tasks.push(tokio::spawn(
            axum::serve(PeerLogged(unix), router(backend.clone(), activity.clone())).into_future(),
        ));
        if let Some((l, addr, token)) = tcp {
            tasks.push(tokio::spawn(
                axum::serve(
                    Capped::new(l, MAX_TCP_CONNECTIONS),
                    tcp_router(backend.clone(), activity.clone(), &token)
                        .into_make_service_with_connect_info::<Conn<SocketAddr>>(),
                )
                .into_future(),
            ));
            if let Some(a) = addr {
                crate::logln!(
                    "propel-engine serve: http://{a} (bearer token in {})",
                    cfg.token_path.display()
                );
            }
            tcp_addr = addr;
        }
        #[cfg(unix)]
        crate::logln!(
            "propel-engine serve: listening on {}{}",
            cfg.unix.display(),
            if activated { " (socket-activated)" } else { "" }
        );
        served = true;
        ready(tcp_addr);
        let idle = async {
            match cfg.idle_exit {
                None => std::future::pending::<()>().await,
                Some(d) => loop {
                    tokio::time::sleep(IDLE_CHECK).await;
                    if activity.idle_for(d) && !backend.busy() {
                        crate::logln!("propel-engine serve: idle for {} s; exiting", d.as_secs());
                        break;
                    }
                },
            }
        };
        let reason = tokio::select! {
            () = stop => {
                crate::logln!("propel-engine serve: stopping");
                ExitReason::Signal
            }
            () = idle => ExitReason::Idle,
        };
        // Stop accepting: the serve tasks own the listeners.
        for t in &tasks {
            t.abort();
        }
        let b = backend.clone();
        let shut = tokio::task::spawn_blocking(move || b.shutdown()).await;
        if !activated {
            let _ = std::fs::remove_file(&cfg.unix);
        }
        shut.map_err(|e| PropelError::Internal(format!("shutting the daemon down: {e}")))?;
        Ok(reason)
    });
    // Streams still open (a log follow) are cut, not waited for.
    rt.shutdown_timeout(Duration::from_millis(200));
    // A listener that could not open (`--http` taken, an unreadable token) ends the daemon
    // before it served anything: its backend (slots built, a reconcile done) goes back to
    // baseline all the same, and the socket it bound goes.
    if result.is_err() && !served {
        backend.shutdown();
        if bound {
            let _ = std::fs::remove_file(&cfg.unix);
        }
    }
    result
}

#[cfg(all(test, unix))]
mod tests;
