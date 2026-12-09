//! The host end of the two guest channels, over Firecracker's hybrid vsock (`<instance>/v.sock`):
//! STEP on port 53 (spec §4.4) and the NDJSON control channel on port 52 (§4.5).
//!
//! Connecting is `CONNECT <port>\n` → `OK <host_port>\n`. Firecracker closes the connection when
//! no guest listener exists yet, so [`connect`] retries every 2 ms until its deadline (the guest
//! may still be booting, or faulting its pages back in after a restore).

use crate::console::strip_ansi;
use crate::{PropelError, Result};
use propel_proto::control::{
    ConsoleResult, ControlError, ControlErrorCode, Event, ExecResult, GuestFrame, HelloResult, LogLine,
    LogsResult, Op, PROTOCOL, Reply, Request,
};
use propel_proto::step::{StepReady, StepRequest, StepResponse};
use propel_proto::vsock::{CONTROL_PORT, STEP_PORT, decode_connect_reply, encode_connect};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Spec §4.4: connect is retried every 2 ms for up to 10 s.
pub const CONNECT_RETRY: Duration = Duration::from_millis(2);
pub const STEP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Two-phase correction threshold (§4.4): a second STEP if the guest is off by more.
pub const STEP_TOLERANCE_NS: i64 = 50_000_000;

fn timeout_err(what: impl Into<String>, after: Duration) -> PropelError {
    PropelError::Timeout {
        what: what.into(),
        after_ms: after.as_millis() as u64,
    }
}

/// One attempt: connect and complete the handshake, or say why not.
fn try_connect(uds: &Path, port: u32, io_timeout: Duration) -> io::Result<UnixStream> {
    let mut s = UnixStream::connect(uds)?;
    s.set_read_timeout(Some(io_timeout))?;
    s.set_write_timeout(Some(io_timeout))?;
    s.write_all(encode_connect(port).as_bytes())?;
    // Byte by byte: everything after the newline belongs to the guest protocol.
    let mut line = Vec::with_capacity(16);
    let mut b = [0u8; 1];
    while line.last() != Some(&b'\n') {
        if line.len() > 64 || s.read(&mut b)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "no guest listener yet",
            ));
        }
        line.push(b[0]);
    }
    decode_connect_reply(&String::from_utf8_lossy(&line))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    s.set_read_timeout(None)?;
    s.set_write_timeout(None)?;
    Ok(s)
}

/// Opens a stream to guest `port`, retrying until `timeout`.
pub fn connect(uds: &Path, port: u32, timeout: Duration) -> Result<UnixStream> {
    let t0 = Instant::now();
    loop {
        let left = timeout.saturating_sub(t0.elapsed());
        let why = match try_connect(
            uds,
            port,
            left.clamp(Duration::from_millis(50), Duration::from_secs(2)),
        ) {
            Ok(s) => return Ok(s),
            Err(e) => e,
        };
        if t0.elapsed() >= timeout {
            return Err(timeout_err(
                format!("guest vsock port {port} via {} ({why})", uds.display()),
                timeout,
            ));
        }
        std::thread::sleep(CONNECT_RETRY);
    }
}

// ---- STEP (port 53) --------------------------------------------------------------------------

/// Sends one STEP on `s` and reads the reply.
pub fn step_on(s: &mut UnixStream, req: &StepRequest, timeout: Duration) -> Result<StepReady> {
    let fail = |m: String| PropelError::StepFailed { message: m };
    s.set_read_timeout(Some(timeout))
        .map_err(|e| fail(e.to_string()))?;
    s.write_all(req.encode().as_bytes())
        .map_err(|e| fail(format!("send: {e}")))?;
    let mut line = Vec::new();
    BufReader::new(&mut *s)
        .take(propel_proto::step::MAX_LINE_BYTES as u64)
        .read_until(b'\n', &mut line)
        .map_err(|e| fail(format!("read reply: {e}")))?;
    match StepResponse::decode(&String::from_utf8_lossy(&line)) {
        Ok(StepResponse::Ready(r)) if r.rc == 0 => Ok(r),
        Ok(StepResponse::Ready(r)) => Err(fail(format!("clock_settime failed with errno {}", r.rc))),
        Ok(StepResponse::Err(e)) => Err(fail(format!("guest answered ERR {e}"))),
        Err(e) => Err(fail(format!("{e} in {:?}", String::from_utf8_lossy(&line)))),
    }
}

/// The outcome of a (possibly two-phase) clock step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockStep {
    pub steps: u32,
    pub target_ns: i64,
    /// Guest `CLOCK_REALTIME` after the last step minus the host's wall clock + offset then.
    pub guest_wall_delta_ns: i64,
    pub rng_injected: u32,
    pub first: StepReady,
    pub last: StepReady,
}

/// Whether the guest needs a second step: off by more than the tolerance at `host_now`.
pub fn needs_second_step(r: &StepReady, host_target_now: i64) -> bool {
    (host_target_now - r.rt_after).abs() > STEP_TOLERANCE_NS
}

fn realtime_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// Steps the guest's wall clock to the host's plus `offset_ns` (§4.4 host policy): 32 bytes of
/// host entropy with the first step when `inject`, and a second step if the first landed more
/// than 50 ms off.
pub fn step_clock(uds: &Path, offset_ns: i64, inject: bool, timeout: Duration) -> Result<ClockStep> {
    let mut s = connect(uds, STEP_PORT, timeout.min(STEP_CONNECT_TIMEOUT))?;
    let seed = if inject {
        let mut b = vec![0u8; 32];
        getrandom(&mut b).map_err(|e| PropelError::StepFailed {
            message: format!("host getrandom: {e}"),
        })?;
        Some(b)
    } else {
        None
    };
    let injected = seed.as_ref().map_or(0, |s| s.len() as u32);
    let target = realtime_ns() + offset_ns;
    let first = step_on(
        &mut s,
        &StepRequest {
            target_unix_ns: target,
            seed,
        },
        timeout,
    )?;
    let mut last = first;
    let mut steps = 1;
    let mut target_ns = target;
    if needs_second_step(&first, realtime_ns() + offset_ns) {
        target_ns = realtime_ns() + offset_ns;
        last = step_on(
            &mut s,
            &StepRequest {
                target_unix_ns: target_ns,
                seed: None,
            },
            timeout,
        )?;
        steps = 2;
    }
    Ok(ClockStep {
        steps,
        target_ns,
        guest_wall_delta_ns: last.rt_after - (realtime_ns() + offset_ns),
        rng_injected: if first.inject_err == 0 {
            first.inject.min(injected)
        } else {
            0
        },
        first,
        last,
    })
}

fn getrandom(buf: &mut [u8]) -> io::Result<()> {
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

// ---- control (port 52) -----------------------------------------------------------------------

/// A control-channel failure as a [`PropelError`].
pub fn control_error(e: ControlError) -> PropelError {
    match e.code {
        ControlErrorCode::Timeout => PropelError::Timeout {
            what: format!("the guest ({})", e.message),
            after_ms: 0,
        },
        ControlErrorCode::BadRequest => PropelError::InvalidArgument(e.message),
        ControlErrorCode::ExecDisabled => PropelError::EnvUnsupported {
            message: e.message,
            remedy: Some("rebuild the snapshot with `debug_exec = true`".into()),
        },
        ControlErrorCode::JavaNotRunning => PropelError::GuestCrashed {
            message: e.message,
            log_tail: vec![],
        },
        ControlErrorCode::ProtocolMismatch => PropelError::VersionMismatch {
            client: format!("control protocol {PROTOCOL}"),
            daemon: e.message,
        },
        ControlErrorCode::Unsupported | ControlErrorCode::Internal => {
            PropelError::Internal(format!("guest: {e}"))
        }
    }
}

fn io_err(e: io::Error) -> PropelError {
    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        timeout_err("the guest control channel", Duration::ZERO)
    } else {
        PropelError::Internal(format!("guest control channel: {e}"))
    }
}

/// A connection to the control channel. Requests are answered in order.
#[derive(Debug)]
pub struct Control {
    r: BufReader<UnixStream>,
    w: UnixStream,
    next_id: u64,
    /// A frame cut short by a read timeout: the rest arrives with the next read.
    pending: Vec<u8>,
}

impl Control {
    pub fn on(stream: UnixStream) -> Result<Control> {
        let w = stream.try_clone().map_err(io_err)?;
        Ok(Control {
            r: BufReader::new(stream),
            w,
            next_id: 1,
            pending: Vec::new(),
        })
    }

    /// Connects and checks the protocol version (`hello`).
    pub fn connect(uds: &Path, timeout: Duration) -> Result<(Control, HelloResult)> {
        let mut c = Control::on(connect(uds, CONTROL_PORT, timeout)?)?;
        let hello = c.call(Op::Hello { protocol: PROTOCOL }, timeout)?;
        Ok((c, hello))
    }

    fn send(&mut self, op: Op) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.w
            .write_all(Request { id, op }.encode().as_bytes())
            .map_err(|e| match e.kind() {
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => {
                    PropelError::Internal("guest closed the control channel".into())
                }
                _ => io_err(e),
            })?;
        Ok(id)
    }

    fn frame(&mut self) -> Result<GuestFrame> {
        let limit = propel_proto::control::MAX_LINE_BYTES as u64;
        let n = (&mut self.r)
            .take(limit)
            .read_until(b'\n', &mut self.pending)
            .map_err(io_err)?;
        if self.pending.last() != Some(&b'\n') {
            return Err(PropelError::Internal(if n == 0 {
                "guest closed the control channel".into()
            } else {
                format!("guest sent a frame over {limit} bytes")
            }));
        }
        let line = std::mem::take(&mut self.pending);
        GuestFrame::decode(&String::from_utf8_lossy(&line))
            .map_err(|e| PropelError::Internal(format!("guest sent {e}")))
    }

    /// One request → its typed result. `timeout` bounds the wait for the reply.
    pub fn call<T: serde::de::DeserializeOwned>(&mut self, op: Op, timeout: Duration) -> Result<T> {
        // Best effort: macOS refuses timeouts on a socket whose peer is gone, and the read then
        // reports the hang-up anyway.
        let _ = self
            .r
            .get_ref()
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))));
        let name = op.name();
        let id = self.send(op)?;
        loop {
            let f = match self.frame() {
                Err(PropelError::Timeout { .. }) => {
                    return Err(timeout_err(format!("the guest's reply to `{name}`"), timeout));
                }
                f => f?,
            };
            match f {
                GuestFrame::Reply(r) if r.id() == id => return r.into_result().map_err(control_error),
                GuestFrame::Reply(Reply::Err { id: 0, error }) => return Err(control_error(error)),
                _ => continue, // a stale frame from an abandoned request
            }
        }
    }

    pub fn logs(&mut self, from: u64, max_bytes: u64, timeout: Duration) -> Result<LogsResult> {
        self.call(Op::Logs { from, max_bytes }, timeout)
    }

    /// Streams log lines from `from` (§4.5 `logs.follow`) to `on_line` until it returns `false`,
    /// the stream ends (`Ok(true)`), or nothing arrives for `wait` (`Ok(false)`). The connection
    /// is unusable for requests afterwards unless the stream ended.
    pub fn follow(
        &mut self,
        from: u64,
        wait: impl Fn() -> Option<Duration>,
        mut on_line: impl FnMut(LogLine) -> bool,
    ) -> Result<bool> {
        let id = self.send(Op::LogsFollow { from })?;
        loop {
            let Some(w) = wait() else { return Ok(false) };
            let _ = self
                .r
                .get_ref()
                .set_read_timeout(Some(w.max(Duration::from_millis(1))));
            let f = match self.frame() {
                Ok(f) => f,
                Err(PropelError::Timeout { .. }) => continue,
                Err(e) => return Err(e),
            };
            match f {
                GuestFrame::Event {
                    id: eid,
                    event: Event::Log { offset, text },
                } if eid == id => {
                    if !on_line(LogLine { offset, text }) {
                        return Ok(false);
                    }
                }
                GuestFrame::Event {
                    id: eid,
                    event: Event::End,
                } if eid == id => return Ok(true),
                GuestFrame::Reply(r) if r.id() == id || r.id() == 0 => {
                    return Err(match r {
                        Reply::Err { error, .. } => control_error(error),
                        Reply::Ok { .. } => PropelError::Internal("logs.follow answered with a reply".into()),
                    });
                }
                _ => continue,
            }
        }
    }
}

/// What a console `exec` saw (spec §5.2 exec response).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConsoleExec {
    pub matched: bool,
    /// ANSI-stripped.
    pub lines: Vec<String>,
    pub offset_from: u64,
    /// One past the last returned line.
    pub offset_to: u64,
}

/// Sends a console line and collects the log lines it produced: until `expect` matches (an
/// ANSI-stripped line), or — without `expect` — until `idle` passes with no new line, or until
/// `timeout`. An unmatched `expect` is `expect_not_matched`.
pub fn console_exec(
    uds: &Path,
    line: &str,
    expect: Option<&regex::Regex>,
    idle: Duration,
    timeout: Duration,
) -> Result<ConsoleExec> {
    let t0 = Instant::now();
    let (mut ctl, _) = Control::connect(uds, timeout)?;
    let c: ConsoleResult = ctl.call(
        Op::Console {
            line: line.to_owned(),
        },
        timeout,
    )?;
    let (mut stream, _) = Control::connect(uds, timeout.saturating_sub(t0.elapsed()))?;
    let mut lines = Vec::new();
    let mut matched = false;
    let last_activity = std::cell::Cell::new(Instant::now());
    let wait = || {
        let left = timeout.checked_sub(t0.elapsed())?;
        if expect.is_some() {
            return Some(left);
        }
        let idle_left = idle.checked_sub(last_activity.get().elapsed())?;
        Some(left.min(idle_left))
    };
    let mut offset_to = c.log_offset;
    stream.follow(c.log_offset, wait, |l| {
        last_activity.set(Instant::now());
        // The guest's text is its line minus the newline (Paper writes LF-terminated UTF-8).
        offset_to = l.offset + l.text.len() as u64 + 1;
        let text = strip_ansi(&l.text);
        let hit = expect.is_some_and(|re| re.is_match(&text));
        lines.push(text);
        matched |= hit;
        !hit
    })?;
    if let (Some(re), false) = (expect, matched) {
        return Err(PropelError::ExpectNotMatched {
            expect: re.as_str().to_owned(),
            lines,
        });
    }
    Ok(ConsoleExec {
        matched,
        lines,
        offset_from: c.log_offset,
        offset_to,
    })
}

/// A debug guest command (`exec --shell`).
pub fn shell_exec(uds: &Path, argv: &[String], timeout: Duration) -> Result<ExecResult> {
    let (mut ctl, _) = Control::connect(uds, timeout)?;
    ctl.call(
        Op::Exec {
            argv: argv.to_vec(),
            timeout_ms: timeout.as_millis() as u64,
        },
        timeout + Duration::from_secs(5),
    )
}

#[cfg(test)]
mod tests;
