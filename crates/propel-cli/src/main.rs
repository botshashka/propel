use std::process::ExitCode;

fn main() -> ExitCode {
    // `propel … | head` should end quietly, like any Unix tool, not fail its next write.
    // SAFETY: called before any other thread exists; SIG_DFL is a valid disposition.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    ExitCode::from(propel_cli::run(std::env::args_os(), &mut out, &mut err))
}
