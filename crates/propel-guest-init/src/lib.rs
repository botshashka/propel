//! `propel-guest-init` — PID 1 of every Propel guest (spec §4.2). The library holds every part;
//! the binary is `main`.
//!
//! In order: mount the API filesystems, the server image and the `/run` + `/tmp` tmpfs (plus the
//! overlay in run mode); read `.propel/launch.json`; configure `lo`/`eth0` over raw rtnetlink;
//! start the STEP helper (vsock 53) and the control channel (vsock 52); launch the JVM; then reap
//! children forever (PID 1 must never exit). std + libc only: no async runtime.
//!
//! Run as anything but PID 1 it prints its banner and exits, which is how the host checks a
//! build. The modules are portable so their tests run on every platform; only [`pid1`] and the
//! `linux` submodules touch Linux-only syscalls.

pub mod control;
pub mod java;
pub mod logstore;
pub mod mounts;
pub mod netlink;
#[cfg(target_os = "linux")]
pub mod pid1;
pub mod reaper;
pub mod step;
#[cfg(feature = "testkit")]
pub mod testkit;

use propel_proto::{control as ctl, vsock};

pub fn banner() -> String {
    format!(
        "propel-guest-init {} (control protocol v{} on vsock {}, STEP on vsock {})",
        env!("CARGO_PKG_VERSION"),
        ctl::PROTOCOL,
        vsock::CONTROL_PORT,
        vsock::STEP_PORT
    )
}

/// Whether this process runs as root (effective uid 0).
pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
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
