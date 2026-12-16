//! What the unit tests of several modules share.

/// Writes an executable script from a child process: written here, its open write fd would be
/// inherited by whatever another test thread forks meanwhile, and starting the script before
/// that child execs fails with ETXTBSY ("Text file busy").
#[cfg(unix)]
pub(crate) fn write_exe(path: &std::path::Path, body: &str) {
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
