//! `propel-guest-init` — PID 1 of every Propel guest (spec §4.2).
//!
//! M0 ships a stub that proves the static-musl build for both guest architectures and links the
//! shared wire crate. M2 replaces it with the real init: mounts, raw-netlink network setup, the
//! STEP thread (vsock 53), the control thread (vsock 52), the JVM launch and the reaper.

use propel_proto::{control, vsock};

fn banner() -> String {
    format!(
        "propel-guest-init {} (M0 stub; control protocol v{} on vsock {}, STEP on vsock {})",
        env!("CARGO_PKG_VERSION"),
        control::PROTOCOL,
        vsock::CONTROL_PORT,
        vsock::STEP_PORT
    )
}

fn main() {
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() };
    if pid != 1 {
        println!("{}", banner());
        return;
    }
    eprintln!("{}", banner());
    // PID 1 must never exit (that panics the kernel): reap orphans forever.
    loop {
        let mut status = 0;
        // SAFETY: waitpid with a valid out-pointer; -1 waits for any child.
        if unsafe { libc::waitpid(-1, &mut status, 0) } < 0 {
            // No children (ECHILD): sleep until a signal arrives.
            // SAFETY: pause has no preconditions.
            unsafe { libc::pause() };
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn banner_names_the_wire_ports() {
        let b = super::banner();
        assert!(
            b.contains("vsock 52") && b.contains("vsock 53") && b.contains("protocol v1"),
            "{b}"
        );
    }
}
