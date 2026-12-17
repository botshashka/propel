//! The `propel-guest-init` binary: PID 1, or (anywhere else) its banner.

fn main() {
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() };
    if pid != 1 {
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "{}", propel_guest_init::banner());
        return;
    }
    #[cfg(target_os = "linux")]
    propel_guest_init::pid1::run();
    #[cfg(not(target_os = "linux"))]
    unreachable!("the guest init only runs as PID 1 inside a Linux guest");
}
