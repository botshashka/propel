//! PID 1 proper (spec §4.2), Linux only: the order of operations, the vsock listeners, the
//! metadata service's listener and the reap / power-off loop. Everything it calls is tested in its own module; this file is the
//! wiring, exercised end to end by the KVM integration run.

use crate::control::{Guest, Paths, Shutdown};
use crate::java::Java;
use crate::logstore::{LogStore, MEMORY_ROTATE_AT, ROTATE_AT};
use crate::mds::Mds;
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

/// An init error: on the console and in the Paper log, where the host's failure report reads it.
fn report(logs: &LogStore, msg: &str) {
    log(msg);
    let _ = logs.line(&format!("[propel-guest-init] ERROR: {msg}"));
}

/// A listening `AF_VSOCK` stream socket on `port` (any CID).
fn vsock_listen(port: u32) -> io::Result<OwnedFd> {
    let fd = crate::socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0)?;
    // SAFETY: a zeroed sockaddr_vm is valid; we set family, port and CID.
    let mut sa: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    sa.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    sa.svm_port = port;
    sa.svm_cid = libc::VMADDR_CID_ANY;
    // SAFETY: valid sockaddr of the stated size on our socket.
    crate::cvt(unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&sa as *const libc::sockaddr_vm).cast(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    })?;
    // SAFETY: listen on our bound socket.
    crate::cvt(unsafe { libc::listen(fd.as_raw_fd(), 16) })?;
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
        match crate::cvt(c) {
            // SAFETY: c is a fresh connected socket we own.
            Ok(c) => return Ok(unsafe { UnixStream::from_raw_fd(c) }),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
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

/// The longest pause between failing accepts (`EMFILE` and the like persist).
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// Listens on vsock `port` on a thread named `name` and hands every connection to `on_conn`.
/// Accept errors back off exponentially and are logged once per distinct error.
fn serve_vsock(name: &'static str, port: u32, setup: fn(), on_conn: impl Fn(UnixStream) + Send + 'static) {
    let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
        setup();
        let l = match vsock_listen(port) {
            Ok(l) => l,
            Err(e) => return log(&format!("{name}: listen on vsock {port}: {e}")),
        };
        let mut backoff = Duration::from_millis(1);
        let mut last_err = None;
        loop {
            match vsock_accept(&l) {
                Ok(c) => {
                    backoff = Duration::from_millis(1);
                    last_err = None;
                    on_conn(c);
                }
                Err(e) => {
                    let msg = e.to_string();
                    if last_err.as_ref() != Some(&msg) {
                        log(&format!("{name}: accept: {msg}"));
                        last_err = Some(msg);
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
                }
            }
        }
    });
    if let Err(e) = spawned {
        log(&format!("{name} thread: {e}"));
    }
}

/// STEP before the JVM, pinned to CPU 0 (the per-CPU CRNG is sampled on a fixed CPU, as in
/// Gate B). One connection at a time, on the listener's thread.
fn start_step_thread() {
    let sys = step::linux::RealStep {
        ready_file: guest::READY_FILE,
    };
    serve_vsock("step", STEP_PORT, pin_to_cpu0, move |c| {
        let _ = step::serve(c, &sys);
    });
}

fn start_control_thread(g: Arc<Guest>) {
    serve_vsock(
        "control",
        CONTROL_PORT,
        || {},
        move |c| {
            let g = g.clone();
            if let Err(e) = std::thread::Builder::new()
                .name("control-conn".into())
                .spawn(move || g.serve(c))
            {
                log(&format!("control connection thread: {e}"));
            }
        },
    );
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
    crate::cvt(unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) })?;
    // Without a launch config a run boot is offline; a bake is online.
    let resolv = launch
        .map(|l| l.network.clone())
        .unwrap_or_default()
        .resolv_conf_for(mode);
    std::fs::write(guest::RESOLV_CONF, resolv)
}

/// `/run/hosts` (`/etc/hosts` links to it): the base entries, whatever else failed.
fn hosts(launch: Option<&LaunchConfig>, mode: GuestMode) -> io::Result<()> {
    let h = launch.map_or_else(|| guest::HOSTS_BASE.to_owned(), |l| l.hosts(mode));
    std::fs::write(guest::HOSTS, h)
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

/// How long power-off waits for SIGKILLed processes to be collected (their open files on the
/// server drive must be closed before it is unmounted).
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(1);

/// Stops everything and reboots, which (`reboot=k`) makes Firecracker exit.
fn power_off(mode: GuestMode, reaper: &Reaper, sigset: &libc::sigset_t) -> ! {
    log("powering off");
    // SAFETY: as PID 1, kill(-1) signals every other process.
    unsafe { libc::kill(-1, libc::SIGKILL) };
    let deadline = Instant::now() + KILL_REAP_TIMEOUT;
    loop {
        reaper.reap_all();
        // SAFETY: a zeroed siginfo_t is a valid out-buffer; WNOWAIT leaves zombies to reap_all.
        let none_left = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) != 0
        };
        if none_left || Instant::now() >= deadline {
            break; // ECHILD: every child is collected
        }
        let ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 10_000_000,
        };
        // SAFETY: valid sigset and timespec; a NULL siginfo is allowed.
        unsafe { libc::sigtimedwait(sigset, std::ptr::null_mut(), &ts) };
    }
    let server = std::ffi::CString::new(guest::SERVER_DIR).expect("no NUL in SERVER_DIR");
    // SAFETY: plain sync/umount/mount/reboot with valid C strings.
    unsafe {
        libc::sync();
        // A bake's image and a durable volume are written in place: leave them clean.
        if mode != GuestMode::Run {
            let dir = server.as_c_str();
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
    let reaper = Reaper::leaked(Mode::Global);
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
    if let Err(e) = hosts(launch.as_ref(), mode) {
        errors.push(format!("write {}: {e}", guest::HOSTS));
    }
    if let Err(e) = network(launch.as_ref(), mode) {
        errors.push(format!("network: {e}"));
    }

    let logs = match LogStore::create(Path::new(guest::PAPER_LOG), ROTATE_AT) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            errors.push(format!("create {}: {e}", guest::PAPER_LOG));
            // /run is unusable: keep the log in RAM, so the control ops still answer and the
            // host can read these errors.
            Arc::new(LogStore::in_memory(MEMORY_ROTATE_AT))
        }
    };
    for e in &errors {
        report(&logs, e);
    }

    // STEP first, before anything that could delay the first restore's clock step.
    start_step_thread();
    let java = Arc::new(Java::new(reaper));
    let shutdown = Arc::new(Shutdown::default());
    let mds = Arc::new(Mds::new(Some(propel_proto::mds::STATE_FILE.into())));
    let g = Arc::new(Guest {
        mode,
        launch: launch.clone(),
        logs: logs.clone(),
        java: java.clone(),
        reaper,
        started,
        paths: Paths::default(),
        shutdown: shutdown.clone(),
        mds: mds.clone(),
    });
    start_control_thread(g);
    // Before the JVM, so a plugin finds it at once (it answers 503 / version 0 until the host's
    // first `mds_set`). Never fatal: the server runs without it.
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, propel_proto::mds::PORT));
    if let Err(e) = crate::mds::start(addr, mds) {
        report(&logs, &format!("metadata service on {addr}: {e}"));
    }

    // Only a server the plugin flushes gets it (Fabric saves through its console).
    let plugin =
        launch.as_ref().map(|l| l.server).unwrap_or_default().flush() == Some(guest::FlushMechanism::Plugin);
    if mode == GuestMode::Durable && plugin {
        let jar = Path::new(guest::FLUSH_JAR);
        if let Err(e) = crate::flush::link_plugin(Path::new(guest::SERVER_DIR), guest::FLUSH_PLUGIN_LINK, jar)
        {
            report(&logs, &format!("link the flush plugin: {e}"));
        }
    }
    if let Some(l) = &launch {
        match java.start(&l.java_argv(), Path::new(guest::SERVER_DIR), logs.clone()) {
            Ok(pid) => log(&format!(
                "{mode:?} mode: started the JVM (pid {pid}) after {} ms",
                started.elapsed().as_millis()
            )),
            Err(e) => report(&logs, &format!("start the JVM: {e}")),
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
                // The host is waiting for the shutdown reply. `wait_replied` only means it left
                // our socket; give the vsock device a moment to deliver it before the VM dies.
                shutdown.wait_replied(Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(100));
            }
            power_off(mode, reaper, &sigset);
        }
    }
}
