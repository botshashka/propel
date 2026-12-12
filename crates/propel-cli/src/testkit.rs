//! A fake daemon for the CLI's tests: the real listeners (Unix socket and token-authenticated
//! TCP) in front of [`FakeBackend`], under a temp dir whose [`Ctx::for_tests`] context finds
//! it on the default socket.

use crate::Ctx;
use propel_core::daemon::fake::FakeBackend;
use propel_core::daemon::listen::{ListenConfig, TOKEN_FILE, run_until};
use propel_proto::ErrorBody;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub struct Run {
    pub code: u8,
    pub out: String,
    pub err: String,
}

impl Run {
    pub fn json(&self) -> Value {
        json(&self.out)
    }

    /// The `--json` error body: stderr's last line (progress may come before it).
    pub fn error(&self) -> ErrorBody {
        serde_json::from_str(self.err.trim().lines().last().unwrap_or_default())
            .unwrap_or_else(|e| panic!("stderr is not an error body ({e}): {}", self.err))
    }
}

/// Colour on both streams, nothing redrawn (what a test can capture).
pub const COLOR: crate::ui::Term = crate::ui::Term {
    color_out: true,
    color_err: true,
    live_err: false,
    width: 80,
};

pub fn json(s: &str) -> Value {
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {s}"))
}

/// `propel ARGS` with context `ctx`.
pub fn run_ctx(ctx: impl FnOnce() -> propel_core::Result<Ctx>, args: &[&str]) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::run_with(
        std::iter::once("propel").chain(args.iter().copied()),
        ctx,
        &mut out,
        &mut err,
    );
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

pub struct Daemon {
    pub dir: tempfile::TempDir,
    pub fake: Arc<FakeBackend>,
    /// The token-authenticated TCP listener.
    pub http: SocketAddr,
    pub token: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<propel_core::Result<propel_core::daemon::listen::ExitReason>>>,
}

impl Daemon {
    pub fn start() -> Daemon {
        Daemon::serve(FakeBackend::new(), None)
    }

    /// A daemon over `fake`, listening on `unix` (a Lima VM's forwarded socket).
    pub fn start_on(unix: &Path, fake: Arc<FakeBackend>) -> Daemon {
        Daemon::serve(fake, Some(unix))
    }

    fn serve(fake: Arc<FakeBackend>, unix: Option<&Path>) -> Daemon {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_tests(dir.path());
        let cfg = ListenConfig {
            unix: unix.map_or_else(|| ctx.run_dir.join("propel.sock"), Path::to_path_buf),
            http: Some("127.0.0.1:0".parse().unwrap()),
            token_path: ctx.propel_home.join(TOKEN_FILE),
            group: None,
            idle_exit: None,
            activation: false,
        };
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (backend, c) = (fake.clone(), cfg.clone());
        let thread = std::thread::spawn(move || {
            run_until(
                backend,
                &c,
                async move {
                    let _ = stop_rx.await;
                },
                move |a| ready_tx.send(a).unwrap(),
            )
        });
        let http = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the fake daemon listens")
            .expect("with a TCP listener");
        Daemon {
            token: std::fs::read_to_string(&cfg.token_path)
                .unwrap()
                .trim()
                .to_owned(),
            dir,
            fake,
            http,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn ctx(&self) -> Ctx {
        Ctx::for_tests(self.dir.path())
    }

    /// `propel ARGS` against this daemon (on its default socket).
    pub fn run(&self, args: &[&str]) -> Run {
        run_ctx(|| Ok(self.ctx()), args)
    }

    /// `propel ARGS` on a terminal that shows `term` (colour without a live spinner, say).
    pub fn run_term(&self, args: &[&str], term: crate::ui::Term) -> Run {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::run_term(
            std::iter::once("propel").chain(args.iter().copied()),
            term,
            || Ok(self.ctx()),
            &mut out,
            &mut err,
        );
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    /// `propel ARGS` with stdout going to `out`.
    pub fn run_into(&self, args: &[&str], out: &mut dyn std::io::Write) -> (u8, String) {
        let mut err = Vec::new();
        let code = crate::run_with(
            std::iter::once("propel").chain(args.iter().copied()),
            || Ok(self.ctx()),
            out,
            &mut err,
        );
        (code, String::from_utf8(err).unwrap())
    }

    /// The calls the daemon received, in order.
    pub fn calls(&self) -> Vec<String> {
        self.fake.state().calls.clone()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The contents of a fake `limactl`'s world.
#[derive(Debug, Default)]
pub struct LimaState {
    pub exists: bool,
    pub running: bool,
    /// `limactl ARGS` per call, in order.
    pub calls: Vec<String>,
    /// A call containing the key fails with the error.
    pub fail: Vec<(&'static str, propel_core::PropelError)>,
    /// What `list` reports instead of `Running`/`Stopped`.
    pub status: Option<&'static str>,
    /// The build id the daemon reports once the install script ran.
    pub installs_build: Option<String>,
    /// How many more `start`s leave the daemon down (a VM whose daemon doesn't answer).
    pub dead_starts: u32,
    /// What `attach` (`vm shell`) exits with.
    pub attach_status: i32,
    /// The guest's API token.
    pub token: String,
    /// `propel.service` crash-looped into `start-limit-hit` ([`FakeLima::crash`]): the daemon is
    /// down, systemd reports both units failed (with `journal`), and a start of the VM brings
    /// it back no more, until the install script resets the units and restarts it.
    pub crashed: bool,
    /// What `journalctl -u propel.service` shows.
    pub journal: Vec<String>,
}

/// A scripted `limactl` whose VM "runs" a fake daemon on the bridge's socket: `start` serves it,
/// `stop`/`delete` end it, the install script sets its build id. `list` answers with the real
/// captured `limactl list --json` line (status adjusted).
pub struct FakeLima {
    pub state: std::sync::Mutex<LimaState>,
    pub fake: Arc<FakeBackend>,
    pub socket: std::path::PathBuf,
    daemon: std::sync::Mutex<Option<Daemon>>,
}

pub const LIMA_LIST: &str = include_str!("../tests/golden/limactl-list-2.3.1.ndjson");

impl FakeLima {
    pub fn new(socket: &Path) -> Arc<FakeLima> {
        Arc::new(FakeLima {
            state: std::sync::Mutex::new(LimaState {
                token: "guest-token".into(),
                ..LimaState::default()
            }),
            fake: FakeBackend::new(),
            socket: socket.to_path_buf(),
            daemon: std::sync::Mutex::new(None),
        })
    }

    /// A VM that exists and runs this daemon (`build`).
    pub fn running(socket: &Path, build: &str) -> Arc<FakeLima> {
        let l = FakeLima::new(socket);
        l.fake.state().build_id = Some(build.into());
        {
            let mut s = l.st();
            s.exists = true;
            s.running = true;
        }
        l.serve();
        l
    }

    pub fn st(&self) -> std::sync::MutexGuard<'_, LimaState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn calls(&self) -> Vec<String> {
        self.st().calls.clone()
    }

    /// Calls that open an SSH session (`copy`, `shell`).
    pub fn ssh_calls(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.starts_with("copy ") || c.starts_with("shell "))
            .count()
    }

    pub fn serve(&self) {
        std::fs::create_dir_all(self.socket.parent().unwrap()).unwrap();
        let mut d = self.daemon.lock().unwrap();
        if d.is_none() {
            *d = Some(Daemon::start_on(&self.socket, self.fake.clone()));
        }
    }

    pub fn halt(&self) {
        self.daemon.lock().unwrap().take();
    }

    /// The daemon exits at start (exit 8) until systemd gives up on it ([`LimaState::crashed`]).
    pub fn crash(&self, journal: &[&str]) {
        {
            let mut s = self.st();
            s.crashed = true;
            s.journal = journal.iter().map(|l| (*l).to_owned()).collect();
        }
        self.halt();
    }

    /// What [`crate::lima::DIAGNOSE_SCRIPT`] prints in this VM.
    fn diagnosis(s: &LimaState) -> String {
        let (svc, sock) = if s.crashed {
            (
                ("failed", "start-limit-hit"),
                ("failed", "service-start-limit-hit"),
            )
        } else {
            (("activating", "success"), ("active", "success"))
        };
        let mut out = format!(
            "Id=propel.service\nActiveState={}\nResult={}\n\nId=propel.socket\nActiveState={}\nResult={}\n{}\n",
            svc.0,
            svc.1,
            sock.0,
            sock.1,
            crate::lima::JOURNAL_MARK
        );
        for l in &s.journal {
            out.push_str(l);
            out.push('\n');
        }
        out
    }
}

impl std::fmt::Debug for FakeLima {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeLima")
            .field("socket", &self.socket)
            .finish_non_exhaustive()
    }
}

impl crate::lima::Limactl for FakeLima {
    fn run(&self, args: &[&str]) -> propel_core::Result<String> {
        let line = args.join(" ");
        let (start, stop) = {
            let mut s = self.st();
            s.calls.push(line.clone());
            if let Some((_, e)) = s.fail.iter().find(|(k, _)| line.contains(k)) {
                return Err(e.clone());
            }
            match args[0] {
                "list" => {
                    if !s.exists {
                        return Ok(String::new());
                    }
                    let status = s.status.unwrap_or(if s.running { "Running" } else { "Stopped" });
                    return Ok(
                        LIMA_LIST.replace("\"status\":\"Stopped\"", &format!("\"status\":\"{status}\""))
                    );
                }
                "create" => s.exists = true,
                "start" => s.running = true,
                "stop" => s.running = false,
                "delete" => {
                    s.exists = false;
                    s.running = false;
                }
                "shell" if line.contains("sudo cat") => return Ok(format!("{}\n", s.token)),
                "shell" if line.contains(crate::lima::DIAGNOSE_SCRIPT) => {
                    if !s.running {
                        return Err(propel_core::PropelError::Internal(format!(
                            "`limactl {line}` failed: instance is not running"
                        )));
                    }
                    return Ok(FakeLima::diagnosis(&s));
                }
                "shell" if line.contains(crate::lima::INSTALL_SCRIPT) => {
                    if let Some(b) = s.installs_build.clone() {
                        self.fake.state().build_id = Some(b);
                    }
                    // `systemctl reset-failed …; systemctl restart propel.service`.
                    if std::mem::take(&mut s.crashed) {
                        s.journal.clear();
                        drop(s);
                        self.serve();
                        return Ok(String::new());
                    }
                }
                _ => {}
            }
            let start = args[0] == "start" && s.dead_starts == 0 && !s.crashed;
            if args[0] == "start" {
                s.dead_starts = s.dead_starts.saturating_sub(1);
            }
            (start, matches!(args[0], "stop" | "delete"))
        };
        if start {
            self.serve();
        }
        if stop {
            self.halt();
        }
        Ok(String::new())
    }

    fn attach(&self, args: &[&str]) -> propel_core::Result<i32> {
        let mut s = self.st();
        s.calls.push(args.join(" "));
        Ok(s.attach_status)
    }
}

/// A bridge to `lima`'s VM under `home`, for build `build`, polling fast.
pub fn bridge(home: &Path, lima: Arc<FakeLima>, build: &str) -> crate::lima::Bridge {
    let mut b = crate::lima::Bridge::new(home, lima.clone(), PAYLOAD, build);
    b.socket = lima.socket.clone();
    b.timing = crate::lima::Timing {
        poll: Duration::from_millis(5),
        probe: Duration::from_secs(5),
        ready: Duration::from_secs(5),
        diagnose: Duration::from_millis(500),
    };
    b
}

/// A non-stub payload.
pub const PAYLOAD: crate::lima::Payload = crate::lima::Payload {
    bytes: b"\x7fELF fake linux-aarch64 propel",
    sha256: Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
};

/// The bridge socket under a temp `home`: `home/lima/propel-vm/sock/propel.sock`.
pub fn lima_socket(home: &Path) -> std::path::PathBuf {
    home.join("lima")
        .join(crate::lima::VM)
        .join("sock")
        .join("propel.sock")
}
