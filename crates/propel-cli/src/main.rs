//! The `propel-engine` binary: the whole program is [`propel_cli::run`], given the real
//! arguments and the process's unlocked stdout and stderr.

use std::process::ExitCode;

fn main() -> ExitCode {
    // `propel-engine … | head` should end quietly, like any Unix tool, not fail its next write.
    // SAFETY: called before any other thread exists; SIG_DFL is a valid disposition.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    // The unlocked handles: each write takes the lock for itself. Holding `stdout().lock()` /
    // `stderr().lock()` here for the whole run would deadlock every other thread's
    // `print!`/`eprint!` — `propel-engine serve` logs from its API and supervisor threads.
    ExitCode::from(propel_cli::run(
        std::env::args_os(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ))
}
