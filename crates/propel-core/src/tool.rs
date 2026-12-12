//! Host tools Propel shells out to: e2fsprogs (`mke2fs`, `e2fsck`, `debugfs`) and `cp`.

use crate::PropelError;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// An e2fsprogs binary from `PATH`, or the sbin directories `sudo` may leave out.
pub fn e2fsprogs(name: &str) -> crate::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| PropelError::EnvUnsupported {
            message: format!("{name} not found"),
            remedy: Some("install e2fsprogs (`sudo apt-get install e2fsprogs`)".into()),
        })
}

/// Runs `bin args` to completion; its output when the exit code is one of `ok`.
pub fn run(bin: &Path, args: &[String], ok: &[i32]) -> crate::Result<Output> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| PropelError::io("run", bin, e))?;
    checked(bin, args, ok, out)
}

/// [`run`] within `timeout`: past it the process is killed and the run is a `timeout`.
pub fn run_within(bin: &Path, args: &[String], ok: &[i32], timeout: Duration) -> crate::Result<Output> {
    use std::io::Read;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| PropelError::io("run", bin, e))?;
    // Drained beside the wait, so a chatty process never blocks on a full pipe.
    let drain = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut v);
            }
            v
        })
    };
    let out = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                // The drains end with the pipes (a grandchild may hold them: never joined).
                return Err(PropelError::timeout(
                    format!("{} {}", bin.display(), args.join(" ")),
                    timeout,
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(PropelError::io("wait for", bin, e)),
        }
    };
    let out = Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    };
    checked(bin, args, ok, out)
}

fn checked(bin: &Path, args: &[String], ok: &[i32], out: Output) -> crate::Result<Output> {
    if out.status.code().is_some_and(|c| ok.contains(&c)) {
        return Ok(out);
    }
    Err(PropelError::Internal(format!(
        "{} {} failed ({}): {}",
        bin.display(),
        args.join(" "),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// An ext4 image's size in MiB: the tree rounded up to a MiB, plus `headroom_mib`.
pub fn image_mib(tree_bytes: u64, headroom_mib: u64) -> u64 {
    tree_bytes.div_ceil(1 << 20) + headroom_mib
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_tool_names_the_package() {
        let e = e2fsprogs("propel-no-such-tool").unwrap_err();
        assert_eq!(e.exit_code(), 8);
        assert!(e.to_string().contains("propel-no-such-tool not found"), "{e}");
    }

    #[test]
    fn run_accepts_only_the_listed_exit_codes() {
        let sh = Path::new("sh");
        let args = |c: &str| vec!["-c".to_owned(), c.to_owned()];
        let out = run(sh, &args("echo hi; exit 1"), &[0, 1]).unwrap();
        assert_eq!(out.stdout, b"hi\n");
        let e = run(sh, &args("echo oops >&2; exit 2"), &[0, 1]).unwrap_err();
        assert!(
            e.to_string().contains("sh -c echo oops >&2; exit 2 failed"),
            "{e}"
        );
        assert!(e.to_string().ends_with(": oops"), "{e}");
        // Killed by a signal: no exit code, never "ok".
        assert!(run(sh, &args("kill -9 $$"), &[0]).is_err());
        let e = run(Path::new("/nonexistent/tool"), &[], &[0]).unwrap_err();
        assert!(e.to_string().contains("/nonexistent/tool"), "{e}");
    }

    #[test]
    fn run_within_kills_what_outlasts_its_timeout() {
        let sh = Path::new("sh");
        let args = |c: &str| vec!["-c".to_owned(), c.to_owned()];
        let long = Duration::from_secs(30);
        let out = run_within(sh, &args("echo hi; echo err >&2; exit 1"), &[0, 1], long).unwrap();
        assert_eq!(
            (out.stdout.as_slice(), out.stderr.as_slice()),
            (&b"hi\n"[..], &b"err\n"[..])
        );
        // More than a pipe holds, on both streams.
        let out = run_within(
            sh,
            &args("head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2"),
            &[0],
            long,
        )
        .unwrap();
        assert_eq!((out.stdout.len(), out.stderr.len()), (300_000, 300_000));
        let e = run_within(sh, &args("echo oops >&2; exit 2"), &[0], long).unwrap_err();
        assert!(e.to_string().ends_with(": oops"), "{e}");
        let t = Instant::now();
        let e = run_within(sh, &args("exec sleep 30"), &[0], Duration::from_millis(200)).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::Timeout, "{e}");
        assert!(e.to_string().contains("sleep 30"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(10), "killed, not waited for");
        let e = run_within(Path::new("/nonexistent/tool"), &[], &[0], long).unwrap_err();
        assert!(e.to_string().contains("/nonexistent/tool"), "{e}");
    }

    #[test]
    fn image_size_rounds_the_tree_up_to_a_mib() {
        assert_eq!(image_mib(0, 64), 64);
        assert_eq!(image_mib(1, 64), 65);
        assert_eq!(image_mib(1 << 20, 0), 1);
        assert_eq!(image_mib((1 << 20) + 1, 0), 2);
    }
}
