//! `propel-guest-init` — PID 1 of every Propel guest (spec §4.2).
//!
//! Stub PID 1: proves the static-musl build for both guest architectures and links the shared
//! wire crate. Spec §4.2 defines the full init (mounts, raw-netlink network setup, the STEP thread
//! on vsock 53, the control thread on vsock 52, the JVM launch and the reaper).

use propel_proto::{control, vsock};

fn banner() -> String {
    format!(
        "propel-guest-init {} (stub; control protocol v{} on vsock {}, STEP on vsock {})",
        env!("CARGO_PKG_VERSION"),
        control::PROTOCOL,
        vsock::CONTROL_PORT,
        vsock::STEP_PORT
    )
}

/// Reaps every exited child without blocking; returns when none is left to collect.
fn reap_exited() {
    loop {
        let mut status = 0;
        // SAFETY: waitpid with a valid out-pointer; -1 waits for any child.
        if unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } <= 0 {
            return;
        }
    }
}

fn main() {
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() };
    if pid != 1 {
        println!("{}", banner());
        return;
    }
    eprintln!("{}", banner());
    // PID 1 must never exit (that panics the kernel), and the kernel drops default-disposition
    // signals sent to PID 1, so a bare `pause()` would never wake for SIGCHLD. Block SIGCHLD and
    // wait for it synchronously: a child exiting between the reap and the wait stays pending.
    // SAFETY: the sigset is initialised by sigemptyset before use; all pointers are valid.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    loop {
        reap_exited();
        let mut sig = 0;
        // SAFETY: `set` is a valid initialised sigset and `sig` a valid out-pointer.
        unsafe { libc::sigwait(&set, &mut sig) };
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

    #[test]
    fn reaping_collects_exited_children_and_returns_when_none_are_left() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        // Wait for the exit without reaping it, then let the reaper collect it.
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: valid out-pointer; WNOWAIT leaves the child waitable.
            let r = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if r == 0 {
                break;
            }
        }
        super::reap_exited();
        // SAFETY: plain waitpid on our own child id.
        let again = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(again, -1, "the reaper left the child unreaped");
        let _ = child.try_wait();
    }
}
