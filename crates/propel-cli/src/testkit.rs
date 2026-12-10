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
    thread: Option<std::thread::JoinHandle<propel_core::Result<()>>>,
}

impl Daemon {
    pub fn start() -> Daemon {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeBackend::new();
        let ctx = Ctx::for_tests(dir.path());
        let cfg = ListenConfig {
            unix: ctx.run_dir.join("propel.sock"),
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
