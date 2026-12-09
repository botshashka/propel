//! PID 1 proper (spec §4.2), Linux only: the order of operations, the vsock listeners and the
//! reap / power-off loop. Everything it calls is tested in its own module; this file is the
//! wiring, exercised end to end by the KVM integration run.

use crate::control::{Guest, Paths, Shutdown};
use crate::java::Java;
use crate::logstore::{LogStore, ROTATE_AT};
use crate::mounts;
use crate::netlink::linux::{Rtnl, ifindex};
use crate::reaper::{Mode, Reaper};
use crate::step;
use propel_proto::control::{GuestMode, JavaState};
use propel_proto::guest::{self, LaunchConfig};
use propel_proto::vsock::{CONTROL_PORT, STEP_PORT};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn log(msg: &str) {
    eprintln!("propel-guest-init: {msg}");
}

/// A listening `AF_VSOCK` stream socket on `port` (any CID).
fn vsock_listen(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: plain socket(2).
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is fresh and ours.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: a zeroed sockaddr_vm is valid; we set family, port and CID.
    let mut sa: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    sa.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    sa.svm_port = port;
    sa.svm_cid = libc::VMADDR_CID_ANY;
    // SAFETY: valid sockaddr of the stated size on our socket.
    let r = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&sa as *const libc::sockaddr_vm).cast(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    // SAFETY: listen on our bound socket.
    if r != 0 || unsafe { libc::listen(fd.as_raw_fd(), 16) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Accepts one connection. The stream is a vsock socket wrapped as a `UnixStream`: its
/// read/write/shutdown/peek/timeouts are plain socket calls that work on any stream socket.
fn vsock_accept(fd: &OwnedFd) -> io::Result<UnixStream> {
    loop {
        // SAFETY: accept4 on our listening socket; no peer address requested.
        let c = unsafe {
            libc::accept4(
                fd.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if c >= 0 {
            // SAFETY: c is a fresh connected socket we own.
            return Ok(unsafe { UnixStream::from_raw_fd(c) });
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn pin_to_cpu0() {
    // SAFETY: a zeroed cpu_set_t with CPU 0 set; applies to this thread.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(0, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

/// STEP before the JVM, pinned to CPU 0 (the per-CPU CRNG is sampled on a fixed CPU, as in
/// Gate B).
fn start_step_thread() {
    let spawned = std::thread::Builder::new().name("step".into()).spawn(|| {
        pin_to_cpu0();
        let l = match vsock_listen(STEP_PORT) {
            Ok(l) => l,
            Err(e) => return log(&format!("STEP: listen on vsock {STEP_PORT}: {e}")),
        };
        let sys = step::linux::RealStep {
            ready_file: guest::READY_FILE,
        };
        loop {
            match vsock_accept(&l) {
                Ok(c) => {
                    let _ = step::serve(c, &sys);
                }
                Err(e) => {
                    log(&format!("STEP: accept: {e}"));
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    });
    if let Err(e) = spawned {
        log(&format!("STEP thread: {e}"));
    }
}

fn start_control_thread(g: Arc<Guest>) {
    let spawned = std::thread::Builder::new().name("control".into()).spawn(move || {
        let l = match vsock_listen(CONTROL_PORT) {
            Ok(l) => l,
            Err(e) => return log(&format!("control: listen on vsock {CONTROL_PORT}: {e}")),
        };
        loop {
            match vsock_accept(&l) {
                Ok(c) => {
                    let g = g.clone();
                    let _ = std::thread::Builder::new()
                        .name("control-conn".into())
                        .spawn(move || g.serve(c));
                }
                Err(e) => {
                    log(&format!("control: accept: {e}"));
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    });
    if let Err(e) = spawned {
        log(&format!("control thread: {e}"));
    }
}

/// Points stdio at the console once `/dev` exists (the kernel may not have had one to give us).
fn reopen_console() {
    // SAFETY: open + dup2 on fds 0..2; the opened fd is closed if it isn't one of them.
    unsafe {
        let fd = libc::open(c"/dev/console".as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        if fd >= 0 {
            for t in 0..3 {
                libc::dup2(fd, t);
            }
            if fd > 2 {
                libc::close(fd);
            }
        }
    }
}

fn network(launch: Option<&LaunchConfig>, mode: GuestMode) -> io::Result<()> {
    let mut nl = Rtnl::open()?;
    nl.link_up(ifindex("lo")?)?;
    let eth0 = ifindex("eth0")?;
    nl.add_addr(eth0, guest::GUEST_IP, guest::GUEST_PREFIX_LEN)?;
    nl.link_up(eth0)?;
    nl.default_route(eth0, guest::GUEST_GATEWAY)?;
    let name = guest::GUEST_HOSTNAME;
    // SAFETY: valid buffer of the stated length.
    if unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Without a launch config a run boot is offline; a bake is always online.
    let resolv = launch
        .map(|l| l.network.clone())
        .unwrap_or_default()
        .resolv_conf_for(mode);
    std::fs::write(guest::RESOLV_CONF, resolv)
}

fn block_sigchld() -> libc::sigset_t {
    // SAFETY: the set is initialised by sigemptyset before use; blocks SIGCHLD for this thread
    // and every thread it spawns (std::process resets the mask in children).
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

/// Stops everything and reboots, which (`reboot=k`) makes Firecracker exit.
fn power_off(mode: GuestMode, reaper: &Reaper) -> ! {
    log("powering off");
    // SAFETY: as PID 1, kill(-1) signals every other process; then plain sync/umount/reboot.
    unsafe {
        libc::kill(-1, libc::SIGKILL);
    }
    std::thread::sleep(Duration::from_millis(100));
    reaper.reap_all();
    // SAFETY: as above.
    unsafe {
        libc::sync();
        if mode == GuestMode::Bake {
            let dir = c"/srv/server";
            if libc::umount2(dir.as_ptr(), 0) != 0 {
                libc::mount(
                    std::ptr::null(),
                    dir.as_ptr(),
                    std::ptr::null(),
                    libc::MS_REMOUNT | libc::MS_RDONLY,
                    std::ptr::null(),
                );
            }
            libc::sync();
        }
        libc::reboot(libc::RB_AUTOBOOT);
    }
    // reboot(2) only returns on failure; PID 1 must never exit.
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

pub fn run() -> ! {
    let started = Instant::now();
    let sigset = block_sigchld();
    let reaper: &'static Reaper = Box::leak(Box::new(Reaper::new(Mode::Global)));
    let mut errors: Vec<String> = Vec::new();

    if let Err(e) = mounts::linux::apply(&mounts::api()) {
        errors.push(e.to_string());
    }
    reopen_console();
    log(&format!("{} starting", crate::banner()));
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let mode = guest::parse_mode(&cmdline).unwrap_or_else(|e| {
        errors.push(e);
        GuestMode::Run
    });
    if let Err(e) = mounts::linux::apply(&[mounts::server(mode)]) {
        errors.push(e.to_string());
    }
    let launch = match std::fs::read(mounts::launch_path(mode)) {
        Ok(b) => LaunchConfig::parse(&b).map_err(|e| e.to_string()),
        Err(e) => Err(format!("read {}: {e}", mounts::launch_path(mode))),
    };
    let launch = launch.map_err(|e| errors.push(e)).ok();
    let vm = launch.as_ref().map(|l| l.vm).unwrap_or_default();
    if let Err(e) = mounts::linux::apply(&mounts::late(mode, vm)) {
        errors.push(e.to_string());
    }
    if let Err(e) = network(launch.as_ref(), mode) {
        errors.push(format!("network: {e}"));
    }

    let logs = match LogStore::create(Path::new(guest::PAPER_LOG), ROTATE_AT) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            errors.push(format!("create {}: {e}", guest::PAPER_LOG));
            // /run is unusable: a store that holds nothing, so the control ops still answer.
            Arc::new(LogStore::create(Path::new("/dev/null"), u64::MAX).expect("/dev/null"))
        }
    };
    for e in &errors {
        log(e);
        let _ = logs.line(&format!("[propel-guest-init] ERROR: {e}"));
    }

    // STEP first, before anything that could delay the first restore's clock step.
    start_step_thread();
    let java = Arc::new(Java::new(reaper));
    let shutdown = Arc::new(Shutdown::default());
    let g = Arc::new(Guest {
        mode,
        launch: launch.clone(),
        logs: logs.clone(),
        java: java.clone(),
        reaper,
        started,
        paths: Paths::default(),
        shutdown: shutdown.clone(),
    });
    start_control_thread(g);

    if let Some(l) = &launch {
        match java.start(&l.java_argv(), Path::new(guest::SERVER_DIR), logs.clone()) {
            Ok(pid) => log(&format!(
                "{mode:?} mode: started the JVM (pid {pid}) after {} ms",
                started.elapsed().as_millis()
            )),
            Err(e) => {
                log(&format!("start the JVM: {e}"));
                let _ = logs.line(&format!("[propel-guest-init] ERROR: start the JVM: {e}"));
            }
        }
    }

    let mut reported = false;
    loop {
        let ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 500_000_000,
        };
        // SAFETY: valid sigset and timespec; a NULL siginfo is allowed.
        unsafe { libc::sigtimedwait(&sigset, std::ptr::null_mut(), &ts) };
        reaper.reap_all();
        let st = java.status();
        if st.state != JavaState::Exited {
            continue;
        }
        if !reported {
            log(&format!("the JVM exited with {}", st.exit_code.unwrap_or(-1)));
            reported = true;
        }
        if mode == GuestMode::Bake || shutdown.is_requested() {
            if shutdown.is_requested() {
                // The host is waiting for the shutdown reply; don't cut it off.
                shutdown.wait_replied(Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(100));
            }
            power_off(mode, reaper);
        }
    }
}
