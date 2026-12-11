//! The control channel on vsock port 52, NDJSON v1 (spec §4.5). One connection serves many
//! requests in order; `logs.follow` turns the connection into a stream until the JVM is gone
//! and its log drained, or the host hangs up.

use crate::java::Java;
use crate::logstore::{LogStore, MAX_READ};
use crate::reaper::Reaper;
use propel_proto::control::{
    ConsoleResult, ControlErrorCode as Code, Event, ExecResult, GuestFrame, GuestMode, HealthResult,
    HelloResult, JavaState, LogsResult, MAX_LINE_BYTES, MemInfo, Op, PROTOCOL, PrepResult, REPLY_BUDGET,
    Reply, Request, ShutdownResult, encoded_len, truncate_encoded,
};
use propel_proto::guest::LaunchConfig;
use propel_proto::line::{Line, read_line};
use serde::Serialize;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// `exec` captures at most this much of each stream; the rest is dropped with a marker.
pub const EXEC_CAPTURE: usize = 256 << 10;
/// How long `exec` waits, once its command exited, for background processes that still hold its
/// output open. Their later output is dropped; they keep running.
pub const EXEC_DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How often an idle `logs.follow` checks that the host is still there.
pub const FOLLOW_POLL: Duration = Duration::from_millis(250);
/// `prep`'s `jcmd GC.run` limit.
pub const GC_TIMEOUT: Duration = propel_proto::control::PREP_GC_TIMEOUT;
const TRUNCATED: &str = "\n[propel: output truncated]\n";

/// Why an op failed, as its error reply carries it.
type Fail = (Code, String);

/// Files the ops read or write, injectable for tests.
#[derive(Debug, Clone)]
pub struct Paths {
    pub meminfo: PathBuf,
    pub ov_upper: PathBuf,
    pub drop_caches: PathBuf,
    pub jcmd: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            meminfo: "/proc/meminfo".into(),
            ov_upper: crate::mounts::OV_UPPER.into(),
            drop_caches: "/proc/sys/vm/drop_caches".into(),
            jcmd: propel_proto::guest::JCMD.into(),
        }
    }
}

/// `shutdown`'s handshake with PID 1's main loop: init must not power off before the reply has
/// been written.
#[derive(Debug, Default)]
pub struct Shutdown {
    requested: AtomicBool,
    replied: Mutex<bool>,
    cond: Condvar,
}

impl Shutdown {
    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    pub fn mark_replied(&self) {
        *self.replied.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cond.notify_all();
    }

    /// Waits until the shutdown reply went out (or `timeout`).
    pub fn wait_replied(&self, timeout: Duration) -> bool {
        let g = self.replied.lock().unwrap_or_else(|e| e.into_inner());
        let (g, _) = self
            .cond
            .wait_timeout_while(g, timeout, |r| !*r)
            .unwrap_or_else(|e| e.into_inner());
        *g
    }
}

/// Everything the ops act on.
#[derive(Debug)]
pub struct Guest {
    pub mode: GuestMode,
    /// `None` when `launch.json` was missing or invalid (the JVM never starts).
    pub launch: Option<LaunchConfig>,
    pub logs: Arc<LogStore>,
    pub java: Arc<Java>,
    pub reaper: &'static Reaper,
    pub started: Instant,
    pub paths: Paths,
    pub shutdown: Arc<Shutdown>,
}

/// `MemTotal`/`MemFree`/`MemAvailable` in bytes.
pub fn parse_meminfo(text: &str) -> MemInfo {
    let mut m = MemInfo {
        total: 0,
        free: 0,
        available: 0,
    };
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(kib) = v.parse::<u64>() else { continue };
        let bytes = kib * 1024;
        match k {
            "MemTotal:" => m.total = bytes,
            "MemFree:" => m.free = bytes,
            "MemAvailable:" => m.available = bytes,
            _ => {}
        }
    }
    m
}

/// Bytes of regular files under `dir` (the overlay upper layer: what runtime writes cost in RAM).
pub fn tree_bytes(dir: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => tree_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Collects up to `EXEC_CAPTURE + 1` bytes of `r` (then keeps draining it, so the writer never
/// blocks on a full pipe) and signals `done` at EOF.
fn capture(r: Option<impl Read + Send + 'static>, done: mpsc::Sender<()>) -> io::Result<Arc<Mutex<Vec<u8>>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let into = buf.clone();
    std::thread::Builder::new()
        .name("exec-capture".into())
        .spawn(move || {
            if let Some(mut r) = r {
                let mut chunk = [0u8; 8 << 10];
                loop {
                    match r.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut g = lock(&into);
                            let room = (EXEC_CAPTURE + 1).saturating_sub(g.len());
                            g.extend_from_slice(&chunk[..n.min(room)]);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
            let _ = done.send(());
        })?;
    Ok(buf)
}

/// A captured stream as reply text: at most [`EXEC_CAPTURE`] raw bytes, and at most `budget`
/// bytes once JSON-encoded, with a marker when anything was cut.
fn captured_text(buf: &Mutex<Vec<u8>>, budget: usize) -> String {
    let raw = lock(buf);
    let mut s = String::from_utf8_lossy(&raw[..raw.len().min(EXEC_CAPTURE)]).into_owned();
    let mut cut = raw.len() > EXEC_CAPTURE;
    drop(raw);
    cut |= truncate_encoded(&mut s, budget - encoded_len(TRUNCATED));
    if cut {
        s.push_str(TRUNCATED);
    }
    s
}

/// Runs `argv` in its own process group to completion (or `timeout`, which kills the whole
/// group), capturing both streams.
pub fn run_captured(reaper: &'static Reaper, argv: &[String], timeout: Duration) -> Result<ExecResult, Fail> {
    let (prog, args) = argv
        .split_first()
        .ok_or((Code::BadRequest, "empty argv".to_owned()))?;
    let mut cmd = Command::new(prog);
    let cwd = propel_proto::guest::SERVER_DIR;
    cmd.args(args)
        .current_dir(if std::path::Path::new(cwd).is_dir() {
            cwd
        } else {
            "/"
        })
        .env_clear()
        .envs(crate::java::ENV.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = reaper
        .spawn(&mut cmd)
        .map_err(|e| (Code::BadRequest, format!("spawn {prog}: {e}")))?;
    let pid = child.id() as i32;
    let kill_group = || {
        // SAFETY: signals the command's own process group (`process_group(0)` above).
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let _ = reaper.wait(pid, Duration::from_secs(5));
        reaper.forget(pid);
    };
    let (tx, rx) = mpsc::channel();
    let streams =
        capture(child.stdout.take(), tx.clone()).and_then(|o| Ok((o, capture(child.stderr.take(), tx)?)));
    let (out, errs) = match streams {
        Ok(s) => s,
        Err(e) => {
            kill_group();
            return Err((Code::Internal, format!("exec capture thread: {e}")));
        }
    };
    let Some(status) = reaper.wait(pid, timeout) else {
        kill_group();
        return Err((
            Code::Timeout,
            format!("{prog} still running after {} ms; killed", timeout.as_millis()),
        ));
    };
    reaper.forget(pid);
    let grace = Instant::now() + EXEC_DRAIN_GRACE;
    for _ in 0..2 {
        if rx
            .recv_timeout(grace.saturating_duration_since(Instant::now()))
            .is_err()
        {
            break;
        }
    }
    Ok(ExecResult {
        status,
        stdout: captured_text(&out, REPLY_BUDGET / 2),
        stderr: captured_text(&errs, REPLY_BUDGET / 2),
    })
}

fn reply<T: Serialize>(id: u64, r: Result<T, Fail>) -> Reply {
    match r {
        Ok(v) => Reply::ok(id, &v),
        Err((code, m)) => Reply::err(id, code, m),
    }
}

impl Guest {
    fn java_running(&self) -> Result<i32, Fail> {
        self.java.running_pid().ok_or_else(|| {
            (
                Code::JavaNotRunning,
                format!("the server JVM is {:?}", self.java.status().state),
            )
        })
    }

    fn console_write(&self, line: &str) -> Result<(), Fail> {
        self.java.console(line).map_err(|e| {
            let code = if e.kind() == io::ErrorKind::TimedOut {
                Code::Timeout
            } else {
                Code::JavaNotRunning
            };
            (code, format!("console write failed: {e}"))
        })
    }

    fn hello(&self, protocol: u32) -> Result<HelloResult, Fail> {
        if protocol != PROTOCOL {
            return Err((
                Code::ProtocolMismatch,
                format!("guest speaks protocol {PROTOCOL}, host sent {protocol}"),
            ));
        }
        Ok(HelloResult {
            protocol: PROTOCOL,
            init_version: env!("CARGO_PKG_VERSION").into(),
            mode: self.mode,
            java: self.java.status(),
        })
    }

    fn health(&self) -> HealthResult {
        let mem = std::fs::read_to_string(&self.paths.meminfo).unwrap_or_default();
        HealthResult {
            uptime_ms: self.started.elapsed().as_millis() as u64,
            java: self.java.status(),
            mem: parse_meminfo(&mem),
            ov_upper_bytes: tree_bytes(&self.paths.ov_upper),
        }
    }

    fn console(&self, line: &str) -> Result<ConsoleResult, Fail> {
        if line.chars().any(char::is_control) {
            return Err((
                Code::BadRequest,
                "a console line must not contain control characters".into(),
            ));
        }
        self.java_running()?;
        let log_offset = self.logs.end();
        self.console_write(line)?;
        Ok(ConsoleResult { log_offset })
    }

    fn logs(&self, from: u64, max_bytes: u64) -> Result<LogsResult, Fail> {
        let (lines, next) = self
            .logs
            .read(from, max_bytes)
            .map_err(|e| (Code::Internal, format!("read log: {e}")))?;
        Ok(LogsResult { lines, next })
    }

    fn prep(&self, gc: bool, drop_caches: bool) -> Result<PrepResult, Fail> {
        let mut res = PrepResult { gc_ms: 0, drop_ms: 0 };
        if gc {
            let pid = self.java_running()?;
            let t = Instant::now();
            let argv = [
                self.paths.jcmd.display().to_string(),
                pid.to_string(),
                "GC.run".into(),
            ];
            let r = run_captured(self.reaper, &argv, GC_TIMEOUT)?;
            if r.status != 0 {
                return Err((
                    Code::Internal,
                    format!("jcmd GC.run exited {}: {}{}", r.status, r.stdout, r.stderr),
                ));
            }
            res.gc_ms = t.elapsed().as_millis() as u64;
        }
        if drop_caches {
            let t = Instant::now();
            // SAFETY: sync has no preconditions.
            unsafe { libc::sync() };
            std::fs::write(&self.paths.drop_caches, "3\n")
                .map_err(|e| (Code::Internal, format!("drop_caches: {e}")))?;
            res.drop_ms = t.elapsed().as_millis() as u64;
        }
        Ok(res)
    }

    fn shutdown(&self, timeout_ms: u64) -> Result<ShutdownResult, Fail> {
        let status = self.java.status();
        if status.state == JavaState::Exited {
            self.shutdown.request();
            return Ok(ShutdownResult {
                exit_code: status.exit_code.unwrap_or(-1),
            });
        }
        self.java_running()?;
        self.shutdown.request();
        self.console_write("stop")?;
        let exit_code = self
            .java
            .wait_exit(Duration::from_millis(timeout_ms))
            .ok_or_else(|| {
                (
                    Code::Timeout,
                    format!("the JVM did not exit within {timeout_ms} ms of `stop`"),
                )
            })?;
        Ok(ShutdownResult { exit_code })
    }

    fn exec(&self, argv: &[String], timeout_ms: u64) -> Result<ExecResult, Fail> {
        if !self.launch.as_ref().is_some_and(|l| l.debug_exec) {
            return Err((
                Code::ExecDisabled,
                "this image was built with debug_exec = false".into(),
            ));
        }
        run_captured(self.reaper, argv, Duration::from_millis(timeout_ms))
    }

    /// Answers one non-streaming request.
    pub fn answer(&self, req: &Request) -> Reply {
        let id = req.id;
        match &req.op {
            Op::Hello { protocol } => reply(id, self.hello(*protocol)),
            Op::Health => Reply::ok(id, &self.health()),
            Op::Console { line } => reply(id, self.console(line)),
            Op::Logs { from, max_bytes } => reply(id, self.logs(*from, *max_bytes)),
            Op::Prep { gc, drop_caches } => reply(id, self.prep(*gc, *drop_caches)),
            Op::Shutdown { timeout_ms } => reply(id, self.shutdown(*timeout_ms)),
            Op::Exec { argv, timeout_ms } => reply(id, self.exec(argv, *timeout_ms)),
            Op::Flush => Reply::err(id, Code::Unsupported, "flush is reserved for v0.2"),
            Op::LogsFollow { .. } => Reply::err(id, Code::Internal, "logs.follow is a stream"),
        }
    }

    /// Streams log lines from `from` until the JVM is gone and the log drained (`end`), or the
    /// host goes away (`Ok` either way; an I/O error ends the stream silently).
    fn follow(&self, id: u64, from: u64, w: &mut UnixStream) -> io::Result<()> {
        let mut at = from;
        let mut batch = String::new();
        loop {
            let (lines, next) = self.logs.read(at, MAX_READ)?;
            batch.clear();
            let nexts: Vec<u64> = lines.iter().skip(1).map(|l| l.offset).chain([next]).collect();
            for (l, line_next) in lines.into_iter().zip(nexts) {
                let event = Event::Log {
                    offset: l.offset,
                    next: line_next,
                    text: l.text,
                };
                batch.push_str(&GuestFrame::Event { id, event }.encode());
            }
            let drained = next == at;
            at = next;
            if drained && self.logs.is_closed() {
                batch.push_str(
                    &GuestFrame::Event {
                        id,
                        event: Event::End,
                    }
                    .encode(),
                );
                w.write_all(batch.as_bytes())?;
                return w.flush();
            }
            if !batch.is_empty() {
                w.write_all(batch.as_bytes())?;
                w.flush()?;
            }
            if drained && !self.logs.wait_beyond(at, FOLLOW_POLL) && peer_closed(w) {
                return Ok(());
            }
        }
    }

    /// Serves one connection until the host closes it.
    pub fn serve(&self, stream: UnixStream) -> io::Result<()> {
        let mut w = stream.try_clone()?;
        let mut r = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            match read_line(&mut r, MAX_LINE_BYTES, &mut line)? {
                Line::Complete => {}
                Line::Eof => return Ok(()),
                Line::TooLong => {
                    let e = Reply::err(
                        0,
                        Code::BadRequest,
                        format!("frame exceeds {MAX_LINE_BYTES} bytes"),
                    );
                    w.write_all(e.encode().as_bytes())?;
                    return w.flush();
                }
            }
            let req = match Request::decode(&String::from_utf8_lossy(&line)) {
                Ok(r) => r,
                Err(e) => {
                    w.write_all(e.to_reply().encode().as_bytes())?;
                    w.flush()?;
                    continue;
                }
            };
            if let Op::LogsFollow { from } = req.op {
                self.follow(req.id, from, &mut w)?;
                continue;
            }
            let shutdown = matches!(req.op, Op::Shutdown { .. });
            let reply = self.answer(&req);
            let ok = matches!(reply, Reply::Ok { .. });
            w.write_all(reply.encode().as_bytes())?;
            w.flush()?;
            if shutdown && ok {
                self.shutdown.mark_replied();
            }
        }
    }
}

/// Whether the peer has closed its end: a non-blocking peek that reads EOF (or fails).
fn peer_closed(s: &UnixStream) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java::tests::FAKE_SERVER;
    use crate::testkit::{fake_java, wait_for_line};
    use propel_proto::control::ControlError;
    use std::io::BufRead;

    struct Fixture {
        _dir: tempfile::TempDir,
        guest: Arc<Guest>,
        dir: PathBuf,
    }

    /// Writes an executable script from a child process: written here, its open write fd would
    /// be inherited by whatever another test thread forks meanwhile, and running the script
    /// before that child execs fails with ETXTBSY ("Text file busy").
    fn write_exe(path: &std::path::Path, body: &str) {
        use std::io::Write as _;
        let mut c = std::process::Command::new("sh")
            .args([
                "-c",
                "cat > \"$1.tmp\" && chmod 755 \"$1.tmp\" && mv \"$1.tmp\" \"$1\"",
                "sh",
            ])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        assert!(c.wait().unwrap().success());
    }

    fn fixture(debug_exec: bool, start_java: bool) -> Fixture {
        let (d, logs, java) = fake_java();
        let dir = d.path().to_path_buf();
        let java = Arc::new(java);
        if start_java {
            let argv: Vec<String> = ["sh", "-c", FAKE_SERVER].map(String::from).to_vec();
            java.start(&argv, &dir, logs.clone()).unwrap();
            wait_for_line(&logs, "Done (");
        }
        std::fs::write(
            dir.join("meminfo"),
            "MemTotal:        2014764 kB\nMemFree:         1200000 kB\nMemAvailable:    1500000 kB\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("upper/plugins")).unwrap();
        std::fs::write(dir.join("upper/plugins/a"), [0u8; 100]).unwrap();
        std::fs::write(dir.join("upper/b"), [0u8; 23]).unwrap();
        let jcmd = dir.join("jcmd");
        write_exe(
            &jcmd,
            "#!/bin/sh\n[ \"$2\" = GC.run ] && echo \"$1:\" && echo Command executed successfully\n",
        );
        let guest = crate::testkit::guest(&dir, logs, java, debug_exec, jcmd);
        Fixture {
            _dir: d,
            guest: Arc::new(guest),
            dir,
        }
    }

    /// A host-side connection to `serve`.
    struct Host {
        w: UnixStream,
        r: BufReader<UnixStream>,
        _t: std::thread::JoinHandle<io::Result<()>>,
    }

    impl Host {
        fn connect(g: &Arc<Guest>) -> Host {
            let (h, gs) = UnixStream::pair().unwrap();
            let g = g.clone();
            let t = std::thread::spawn(move || g.serve(gs));
            Host {
                r: BufReader::new(h.try_clone().unwrap()),
                w: h,
                _t: t,
            }
        }
        fn send(&mut self, line: &str) {
            self.w.write_all(line.as_bytes()).unwrap();
            self.w.write_all(b"\n").unwrap();
        }
        fn frame(&mut self) -> GuestFrame {
            let mut l = String::new();
            self.r.read_line(&mut l).unwrap();
            GuestFrame::decode(&l).unwrap_or_else(|e| panic!("{l:?}: {e}"))
        }
        fn call(&mut self, op: Op) -> Reply {
            self.send(Request { id: 9, op }.encode().trim_end());
            match self.frame() {
                GuestFrame::Reply(r) => {
                    assert_eq!(r.id(), 9);
                    r
                }
                f => panic!("{f:?}"),
            }
        }
        fn ok<T: serde::de::DeserializeOwned>(&mut self, op: Op) -> T {
            self.call(op).into_result().unwrap()
        }
        fn fail(&mut self, op: Op) -> ControlError {
            self.call(op).into_result::<serde_json::Value>().unwrap_err()
        }
    }

    #[test]
    fn hello_and_health_report_the_guest() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let hello: HelloResult = h.ok(Op::Hello { protocol: 1 });
        assert_eq!(hello.protocol, 1);
        assert_eq!(hello.mode, GuestMode::Run);
        assert_eq!(hello.init_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(hello.java.state, JavaState::Running);
        assert_eq!(h.fail(Op::Hello { protocol: 2 }).code, Code::ProtocolMismatch);
        let health: HealthResult = h.ok(Op::Health);
        assert_eq!(
            health.mem,
            MemInfo {
                total: 2014764 * 1024,
                free: 1200000 * 1024,
                available: 1500000 * 1024
            }
        );
        assert_eq!(health.ov_upper_bytes, 123);
        assert_eq!(health.java.state, JavaState::Running);
    }

    #[test]
    fn console_returns_the_offset_before_the_write_and_logs_page() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let c: ConsoleResult = h.ok(Op::Console {
            line: "lp creategroup x".into(),
        });
        wait_for_line(&f.guest.logs, "> lp creategroup x");
        let page: LogsResult = h.ok(Op::Logs {
            from: c.log_offset,
            max_bytes: 4096,
        });
        assert_eq!(page.lines[0].text, "> lp creategroup x");
        assert_eq!(page.lines[0].offset, c.log_offset);
        assert_eq!(page.next, f.guest.logs.end());
        assert_eq!(h.fail(Op::Console { line: "a\rb".into() }).code, Code::BadRequest);
    }

    #[test]
    fn follow_streams_from_an_offset_and_ends_when_the_jvm_is_gone() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let c: ConsoleResult = h.ok(Op::Console { line: "first".into() });
        h.send(
            Request {
                id: 4,
                op: Op::LogsFollow { from: c.log_offset },
            }
            .encode()
            .trim_end(),
        );
        let GuestFrame::Event {
            id: 4,
            event: Event::Log { text, offset, next },
        } = h.frame()
        else {
            panic!()
        };
        assert_eq!((text.as_str(), offset), ("> first", c.log_offset));
        assert_eq!(next, offset + "> first\n".len() as u64);
        // A second connection drives the JVM while the first one streams.
        let mut h2 = Host::connect(&f.guest);
        let _: ConsoleResult = h2.ok(Op::Console { line: "stop".into() });
        let GuestFrame::Event {
            event: Event::Log { text, .. },
            ..
        } = h.frame()
        else {
            panic!()
        };
        assert_eq!(text, "> stop");
        assert_eq!(
            h.frame(),
            GuestFrame::Event {
                id: 4,
                event: Event::End
            }
        );
        // The stream ends at the log pipe's EOF, which can come before the reaper has collected
        // the exit status: wait for that, then the connection serves requests again.
        assert_eq!(f.guest.java.wait_exit(Duration::from_secs(10)), Some(3));
        let health: HealthResult = h.ok(Op::Health);
        assert_eq!(health.java.state, JavaState::Exited);
        assert_eq!(health.java.exit_code, Some(3));
    }

    #[test]
    fn follow_notices_a_host_that_hung_up() {
        let f = fixture(true, true);
        let (h, gs) = UnixStream::pair().unwrap();
        let g = f.guest.clone();
        let t = std::thread::spawn(move || g.serve(gs));
        let mut hw = h.try_clone().unwrap();
        hw.write_all(
            Request {
                id: 1,
                op: Op::LogsFollow { from: 0 },
            }
            .encode()
            .as_bytes(),
        )
        .unwrap();
        let mut r = BufReader::new(h);
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        assert!(l.contains("Done ("), "{l}");
        drop(r);
        drop(hw);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !t.is_finished() {
            assert!(Instant::now() < deadline, "follow kept a dead connection");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = t.join().unwrap();
        assert!(peer_closed(
            &UnixStream::pair()
                .map(|(a, b)| {
                    drop(b);
                    a
                })
                .unwrap()
        ));
    }

    #[test]
    fn exec_runs_argv_and_is_gated_on_debug_exec() {
        let f = fixture(true, false);
        let mut h = Host::connect(&f.guest);
        let r: ExecResult = h.ok(Op::Exec {
            argv: ["sh", "-c", "echo out; echo err >&2; exit 4"]
                .map(String::from)
                .to_vec(),
            timeout_ms: 10_000,
        });
        assert_eq!(
            r,
            ExecResult {
                status: 4,
                stdout: "out\n".into(),
                stderr: "err\n".into()
            }
        );
        let e = h.fail(Op::Exec {
            argv: vec!["sleep".into(), "30".into()],
            timeout_ms: 50,
        });
        assert_eq!(e.code, Code::Timeout);
        assert!(e.message.contains("killed"), "{}", e.message);
        assert_eq!(
            h.fail(Op::Exec {
                argv: vec![],
                timeout_ms: 50
            })
            .code,
            Code::BadRequest
        );
        assert_eq!(
            h.fail(Op::Exec {
                argv: vec!["/nonexistent/x".into()],
                timeout_ms: 50
            })
            .code,
            Code::BadRequest
        );
        let big: ExecResult = h.ok(Op::Exec {
            argv: ["sh", "-c", "head -c 300000 /dev/zero | tr '\\0' a"]
                .map(String::from)
                .to_vec(),
            timeout_ms: 10_000,
        });
        assert!(big.stdout.ends_with(TRUNCATED));
        assert_eq!(big.stdout.len(), EXEC_CAPTURE + TRUNCATED.len());
        // NULs cost six JSON bytes each: both streams full of them still fit one frame.
        let req = Request {
            id: 9,
            op: Op::Exec {
                argv: [
                    "sh",
                    "-c",
                    "head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2",
                ]
                .map(String::from)
                .to_vec(),
                timeout_ms: 10_000,
            },
        };
        let reply = f.guest.answer(&req);
        assert!(reply.encode().len() <= MAX_LINE_BYTES, "{}", reply.encode().len());
        let zeros: ExecResult = reply.into_result().unwrap();
        assert!(zeros.stdout.starts_with('\0') && zeros.stdout.ends_with(TRUNCATED));
        assert!(zeros.stderr.ends_with(TRUNCATED));

        let f = fixture(false, false);
        let mut h = Host::connect(&f.guest);
        assert_eq!(
            h.fail(Op::Exec {
                argv: vec!["true".into()],
                timeout_ms: 50
            })
            .code,
            Code::ExecDisabled
        );
    }

    #[test]
    fn exec_returns_once_its_command_exits_even_if_a_background_job_holds_the_output() {
        let f = fixture(true, false);
        let t = Instant::now();
        let r = run_captured(
            f.guest.reaper,
            &["sh", "-c", "sleep 5 & echo hi"].map(String::from),
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!((r.status, r.stdout.as_str()), (0, "hi\n"));
        assert!(
            t.elapsed() < EXEC_DRAIN_GRACE + Duration::from_secs(2),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn an_exec_timeout_kills_the_whole_process_group() {
        let f = fixture(true, false);
        let pidfile = f.dir.join("bg.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let e = run_captured(
            f.guest.reaper,
            &["sh".into(), "-c".into(), script],
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert_eq!(e.0, Code::Timeout);
        let bg: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: probes (signal 0) the background job's pid.
        while unsafe { libc::kill(bg, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "the background job survived the timeout"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn prep_runs_jcmd_and_drops_caches() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let _: PrepResult = h.ok(Op::Prep {
            gc: true,
            drop_caches: true,
        });
        assert_eq!(std::fs::read_to_string(f.dir.join("drop_caches")).unwrap(), "3\n");
        let _: PrepResult = h.ok(Op::Prep {
            gc: false,
            drop_caches: false,
        });
        // jcmd failing is an error with its output.
        write_exe(&f.dir.join("jcmd"), "#!/bin/sh\necho boom; exit 1\n");
        let e = h.fail(Op::Prep {
            gc: true,
            drop_caches: false,
        });
        assert_eq!(e.code, Code::Internal);
        assert!(e.message.contains("exited 1: boom"), "{}", e.message);
        std::fs::remove_file(f.dir.join("jcmd")).unwrap();
        assert_eq!(
            h.fail(Op::Prep {
                gc: true,
                drop_caches: false
            })
            .code,
            Code::BadRequest
        );
        // An unwritable drop_caches path.
        std::fs::create_dir(f.dir.join("drop_caches.d")).unwrap();
        let mut g2 = fixture(true, false);
        Arc::get_mut(&mut g2.guest).unwrap().paths.drop_caches = f.dir.join("drop_caches.d");
        let mut h2 = Host::connect(&g2.guest);
        assert!(
            h2.fail(Op::Prep {
                gc: false,
                drop_caches: true
            })
            .message
            .contains("drop_caches")
        );
        assert_eq!(
            h2.fail(Op::Prep {
                gc: true,
                drop_caches: false
            })
            .code,
            Code::JavaNotRunning
        );
    }

    #[test]
    fn shutdown_stops_the_jvm_and_signals_init_after_the_reply() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        assert!(!f.guest.shutdown.is_requested());
        let r: ShutdownResult = h.ok(Op::Shutdown { timeout_ms: 10_000 });
        assert_eq!(r.exit_code, 3);
        assert!(f.guest.shutdown.is_requested());
        assert!(f.guest.shutdown.wait_replied(Duration::from_secs(5)));
        // Again, after the JVM is gone: the recorded exit code.
        let r: ShutdownResult = h.ok(Op::Shutdown { timeout_ms: 10 });
        assert_eq!(r.exit_code, 3);
        // Console and prep now report the JVM as gone.
        assert_eq!(
            h.fail(Op::Console { line: "x".into() }).code,
            Code::JavaNotRunning
        );
    }

    #[test]
    fn shutdown_times_out_and_needs_a_jvm() {
        let f = fixture(true, false);
        let mut h = Host::connect(&f.guest);
        assert_eq!(h.fail(Op::Shutdown { timeout_ms: 10 }).code, Code::JavaNotRunning);
        assert!(!f.guest.shutdown.wait_replied(Duration::from_millis(10)));
        // A JVM that ignores `stop`.
        let argv: Vec<String> = ["sh", "-c", "trap '' TERM; while read -r l; do :; done; sleep 30"]
            .map(String::from)
            .to_vec();
        f.guest.java.start(&argv, &f.dir, f.guest.logs.clone()).unwrap();
        let e = h.fail(Op::Shutdown { timeout_ms: 50 });
        assert_eq!(e.code, Code::Timeout);
        // SAFETY: kills the stand-in we started.
        unsafe { libc::kill(f.guest.java.pid().unwrap(), libc::SIGKILL) };
    }

    #[test]
    fn protocol_errors_keep_the_connection_open() {
        let f = fixture(true, false);
        let mut h = Host::connect(&f.guest);
        h.send("not json");
        let GuestFrame::Reply(r) = h.frame() else { panic!() };
        assert_eq!(r.id(), 0);
        assert_eq!(
            r.into_result::<serde_json::Value>().unwrap_err().code,
            Code::BadRequest
        );
        h.send(r#"{"id":5,"op":"hibernate"}"#);
        let GuestFrame::Reply(r) = h.frame() else { panic!() };
        assert_eq!(
            (r.id(), r.into_result::<()>().unwrap_err().code),
            (5, Code::Unsupported)
        );
        assert_eq!(h.fail(Op::Flush).code, Code::Unsupported);
        assert_eq!(
            h.fail(Op::Console { line: "x".into() }).code,
            Code::JavaNotRunning
        );
        // answer() never handles streams itself.
        let r = f.guest.answer(&Request {
            id: 1,
            op: Op::LogsFollow { from: 0 },
        });
        assert_eq!(r.into_result::<()>().unwrap_err().code, Code::Internal);
        // An over-long frame is refused and the connection closed.
        let huge = format!(
            "{{\"id\":1,\"op\":\"console\",\"line\":\"{}\"}}",
            "x".repeat(MAX_LINE_BYTES)
        );
        h.w.write_all(huge.as_bytes()).unwrap();
        let GuestFrame::Reply(r) = h.frame() else { panic!() };
        assert!(r.into_result::<()>().unwrap_err().message.contains("exceeds"));
        let mut rest = String::new();
        h.r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "");
    }

    #[test]
    fn meminfo_and_tree_helpers() {
        assert_eq!(
            parse_meminfo("garbage\nMemTotal: x kB\nMemFree: 1 kB\n"),
            MemInfo {
                total: 0,
                free: 1024,
                available: 0
            }
        );
        assert_eq!(tree_bytes(std::path::Path::new("/nonexistent/propel")), 0);
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.path().join("l")).unwrap();
        assert_eq!(tree_bytes(d.path()), 0, "symlinks are not followed");
    }
}
