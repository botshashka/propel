//! The server JVM, PID 1's one long-lived child (spec §4.2 step 6).
//!
//! stdin is a pipe whose write end init holds: that is the console. stdout and stderr share one
//! pipe, drained into the [`LogStore`] by a pump thread.

use crate::logstore::{self, LogStore};
use crate::reaper::Reaper;
use propel_proto::control::{JavaState, JavaStatus};
use std::io::{self, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// The environment the JVM runs with: nothing inherited from the kernel's init environment.
/// `TERM=linux` is the spikes' proven console; Paper then colours its log, which the host strips
/// before matching `--expect`.
pub const ENV: &[(&str, &str)] = &[
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("HOME", "/root"),
    ("LANG", "C.UTF-8"),
    ("TERM", "linux"),
];

#[derive(Debug, Default)]
struct Inner {
    pid: Option<i32>,
    stdin: Option<ChildStdin>,
}

#[derive(Debug)]
pub struct Java {
    reaper: &'static Reaper,
    inner: Mutex<Inner>,
}

impl Java {
    pub fn new(reaper: &'static Reaper) -> Java {
        Java {
            reaper,
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts `argv` in `cwd`, its output pumped into `logs`. At most one start per boot.
    pub fn start(&self, argv: &[String], cwd: &Path, logs: Arc<LogStore>) -> io::Result<i32> {
        let mut g = self.lock();
        if g.pid.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the JVM was already started",
            ));
        }
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
        let (reader, writer) = io::pipe()?;
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(ENV.iter().copied())
            .stdin(Stdio::piped())
            .stdout(writer.try_clone()?)
            .stderr(writer);
        let mut child = self.reaper.spawn(&mut cmd)?;
        // `cmd` holds the pipe's write ends: drop it so EOF arrives when the JVM exits.
        drop(cmd);
        let pid = child.id() as i32;
        g.stdin = child.stdin.take();
        g.pid = Some(pid);
        std::thread::Builder::new()
            .name("paper-log".into())
            .spawn(move || logstore::pump(reader, &logs))?;
        Ok(pid)
    }

    pub fn pid(&self) -> Option<i32> {
        self.lock().pid
    }

    pub fn status(&self) -> JavaStatus {
        match self.pid() {
            None => JavaStatus {
                pid: None,
                state: JavaState::NotStarted,
                exit_code: None,
            },
            Some(pid) => match self.reaper.status(pid) {
                None => JavaStatus {
                    pid: Some(pid as u32),
                    state: JavaState::Running,
                    exit_code: None,
                },
                Some(code) => JavaStatus {
                    pid: Some(pid as u32),
                    state: JavaState::Exited,
                    exit_code: Some(code),
                },
            },
        }
    }

    pub fn running_pid(&self) -> Option<i32> {
        let pid = self.pid()?;
        self.reaper.status(pid).is_none().then_some(pid)
    }

    /// Writes one console line. `NotConnected` if the JVM isn't running.
    pub fn console(&self, line: &str) -> io::Result<()> {
        if self.running_pid().is_none() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut g = self.lock();
        let stdin = g.stdin.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        stdin.write_all(&buf)?;
        stdin.flush()
    }

    /// Waits for the JVM to exit; its exit code, or `None` on timeout / never started.
    pub fn wait_exit(&self, timeout: Duration) -> Option<i32> {
        let pid = self.pid()?;
        self.reaper.wait(pid, timeout)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::logstore::ROTATE_AT;
    use crate::reaper::Mode;

    /// A stand-in server: logs a Paper-style "Done" line, echoes console lines, exits 3 on
    /// `stop`, and prints its environment's TERM to prove the env was cleared and set.
    pub const FAKE_SERVER: &str = r#"echo "[Server thread/INFO]: Done (1.234s)! For help, type \"help\""
echo "TERM=$TERM HOME=$HOME" >&2
while read -r l; do echo "> $l"; [ "$l" = stop ] && exit 3; done"#;

    pub fn fake_java() -> (tempfile::TempDir, Arc<LogStore>, Java) {
        let d = tempfile::tempdir().unwrap();
        let logs = Arc::new(LogStore::create(&d.path().join("paper.out"), ROTATE_AT).unwrap());
        let reaper: &'static Reaper = Box::leak(Box::new(Reaper::new(Mode::PerChild)));
        (d, logs, Java::new(reaper))
    }

    pub fn wait_for_line(logs: &LogStore, needle: &str) -> u64 {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (lines, _) = logs.read(0, crate::logstore::MAX_READ).unwrap();
            if let Some(l) = lines.iter().find(|l| l.text.contains(needle)) {
                return l.offset;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no line containing {needle:?}"
            );
            logs.wait_beyond(logs.end(), Duration::from_millis(50));
        }
    }

    #[test]
    fn lifecycle_console_and_exit() {
        let (d, logs, java) = fake_java();
        assert_eq!(java.status().state, JavaState::NotStarted);
        assert_eq!(java.console("x").unwrap_err().kind(), io::ErrorKind::NotConnected);
        assert_eq!(java.wait_exit(Duration::ZERO), None);
        let argv: Vec<String> = ["sh", "-c", FAKE_SERVER].map(String::from).to_vec();
        let pid = java.start(&argv, d.path(), logs.clone()).unwrap();
        assert_eq!(
            java.status(),
            JavaStatus {
                pid: Some(pid as u32),
                state: JavaState::Running,
                exit_code: None
            }
        );
        assert_eq!(
            java.start(&argv, d.path(), logs.clone()).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        wait_for_line(&logs, "Done (");
        wait_for_line(&logs, "TERM=linux HOME=/root");
        java.console("list").unwrap();
        wait_for_line(&logs, "> list");
        java.console("stop").unwrap();
        assert_eq!(java.wait_exit(Duration::from_secs(10)), Some(3));
        assert_eq!(java.status().state, JavaState::Exited);
        assert_eq!(java.status().exit_code, Some(3));
        assert_eq!(java.running_pid(), None);
        assert_eq!(
            java.console("late").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        // The pump sees EOF once the JVM is gone.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !logs.is_closed() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn start_failures_are_reported() {
        let (d, logs, java) = fake_java();
        assert_eq!(
            java.start(&[], d.path(), logs.clone()).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(java.start(&["/nonexistent/java".into()], d.path(), logs).is_err());
        assert_eq!(java.status().state, JavaState::NotStarted);
    }
}
