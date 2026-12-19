//! A real cold boot on Linux (root + KVM). See the parent module for the sequence.

use super::{
    STATE_FILE, SlotRelease, TAIL_LINES, Timings, boot_failure, check_extra_ports, done_secs, ms,
    retire_sockets,
};
use crate::PropelError;
use crate::fc::api::FcApi;
use crate::fc::cgroup::{self, InstanceCgroup};
use crate::fc::config::{self, BootConfig};
use crate::fc::spawner::{SpawnSpec, Spawner};
use crate::mc::slp::{self, SlpResult};
use crate::net::forward::Forwarder;
use crate::net::slots::{SLOT_LOCK_DIR, Slot, SlotLock, SlotManager, SlotNet};
use crate::setup::RealRunner;
use crate::vsock::{self, Control};
use propel_proto::control::{HealthResult, HelloResult, JavaState, LogLine, Op, ShutdownResult};
use propel_proto::guest::{GAME_PORT, GuestMode, LaunchEgress};
use propel_proto::vsock::CONTROL_PORT;
use std::collections::VecDeque;
use std::fs::File;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

pub(crate) const API_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
const HEALTH_EVERY: Duration = Duration::from_secs(1);
const SLP_TIMEOUT: Duration = Duration::from_millis(500);
/// How often the control channel is retried while the guest's listener comes up.
const CONTROL_RETRY: Duration = Duration::from_millis(20);
/// One control request during boot; a timeout is retried at the next poll.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
/// From `shutdown`'s reply to Firecracker's exit (the guest syncs, unmounts and reboots).
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CGROUP_DESTROY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct BootSpec {
    pub firecracker: PathBuf,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub server_image: PathBuf,
    pub mode: GuestMode,
    pub vcpus: u32,
    pub mem_mib: u32,
    /// Boot the kernel without `init_on_free=1` ([`crate::vm::VmSpec::fast_boot`]).
    pub fast_boot: bool,
    pub net: SlotNet,
    pub slot: u16,
    /// The slot's egress; must match the image's launch config (its DNS assumes it).
    pub egress: LaunchEgress,
    /// Guest ports behind host ports `i = 1..` (the game port is always `i = 0`).
    pub extra_ports: Vec<u16>,
    /// The instance directory (Firecracker's cwd: sockets, logs, `state.json`). The caller
    /// owns it: a boot fills it and retires its sockets once the VM is gone, but never removes
    /// it.
    pub dir: PathBuf,
    pub id: String,
    /// Place the VM in its own cgroup when a cgroup2 hierarchy is writable.
    pub cgroup: bool,
    pub ready_timeout: Duration,
    /// Bind the slot's host ports and forward them once ready (run mode). A build's snapshot
    /// boot has no clients, so it doesn't.
    pub forward: bool,
    /// Run mode: ready on this Paper log line (ANSI stripped) instead of a real SLP; both also
    /// need `Done (`.
    pub ready_log: Option<regex::Regex>,
    /// [`crate::vm::VmSpec::fail_on_log`].
    pub fail_on_log: regex::RegexSet,
    pub started: crate::vm::Started,
    /// A gVisor sandbox instead of a Firecracker VM (`firecracker`, `kernel`, `rootfs` and
    /// `server_image` unused).
    pub gvisor: Option<GvisorBoot>,
}

/// What a gVisor boot runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GvisorBoot {
    pub runsc: PathBuf,
    /// The read-only root: a server image's root (run mode), or the bare rootfs (a bake).
    pub root: PathBuf,
    /// A bake's unpacked server dir, mounted read-write at `/srv/server`.
    pub server_bind: Option<PathBuf>,
    pub run_mib: u32,
    pub tmp_mib: u32,
}

impl GvisorBoot {
    /// The sandbox `spec` boots.
    pub fn sandbox(&self, spec: &BootSpec) -> crate::gvisor::SandboxSpec {
        crate::gvisor::SandboxSpec {
            id: spec.id.clone(),
            dir: spec.dir.clone(),
            root: self.root.clone(),
            server_bind: self.server_bind.clone(),
            mode: spec.mode,
            vcpus: spec.vcpus,
            mem_mib: spec.mem_mib,
            run_mib: self.run_mib,
            tmp_mib: self.tmp_mib,
            slot: spec.slot,
            cgroup: None,
        }
    }
}

/// What a ready boot reports.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Booted {
    pub id: String,
    pub dir: PathBuf,
    pub mode: GuestMode,
    pub firecracker_pid: u32,
    pub slot: u16,
    pub netns: String,
    /// `10.201.<n>.2:25565` (Linux only).
    pub direct: SocketAddr,
    /// `127.0.0.1:<port_base + 20n>` (run mode only).
    pub host: Option<SocketAddr>,
    pub ports: Vec<PortMap>,
    pub egress: LaunchEgress,
    pub cgroup: Option<PathBuf>,
    pub guest: HelloResult,
    pub paper_done_secs: Option<f64>,
    pub slp: Option<SlpResult>,
    pub timings_ms: Timings,
    /// The Paper log offset where readiness was reached.
    pub log_offset: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PortMap {
    pub guest: u16,
    pub direct: SocketAddr,
    pub host: Option<SocketAddr>,
}

/// Whether `pid` is running (not gone, not a zombie).
pub fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, rest)| !rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

/// Everything a boot or a restore holds, from the slot lock on. One guard for a VM in progress
/// and a ready instance alike: dropping it releases everything in order — the forwarder first
/// (no client reaches a dying VM), Firecracker killed and reaped, then its UFFD handler (nothing
/// faults any more) and its capacity reservation (its memory is free now), its cgroup, the
/// slot's netns (or, for a pooled slot, handing it back), the instance's sockets, the spawner
/// thread, and the slot lock last.
pub(crate) struct Held {
    pub(crate) forwarder: Option<Forwarder>,
    pub(crate) child: Option<Child>,
    pub(crate) uffd: Option<crate::uffd::linux::UffdServer>,
    /// A gVisor sandbox's host side (its netns, state, image dir), torn down once `runsc` is.
    pub(crate) sandbox: Option<crate::gvisor::linux::Sandbox>,
    pub(crate) admission: Option<crate::instance::linux::Admission>,
    pub(crate) cgroup: Option<InstanceCgroup>,
    pub(crate) slot: Slot,
    pub(crate) dir: PathBuf,
    pub(crate) spawner: Option<Spawner>,
    pub(crate) lock: Option<SlotLock>,
    /// A slot leased from the daemon's pool: handed back (with its forwarder) instead of torn
    /// down, once everything that used it is gone.
    pub(crate) release: Option<SlotRelease>,
}

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Held")
            .field("slot", &self.slot)
            .field("dir", &self.dir)
            .field("child", &self.child.as_ref().map(Child::id))
            .field("pooled", &self.release.is_some())
            .finish_non_exhaustive()
    }
}

impl Held {
    /// A guard holding just the slot (and its lock) so far.
    pub(crate) fn new(slot: Slot, dir: PathBuf, lock: SlotLock) -> Held {
        Held {
            forwarder: None,
            child: None,
            uffd: None,
            sandbox: None,
            admission: None,
            cgroup: None,
            slot,
            dir,
            spawner: None,
            lock: Some(lock),
            release: None,
        }
    }

    /// A guard for a slot leased from a pool: `release` hands it back when dropped.
    pub(crate) fn leased(slot: Slot, dir: PathBuf, release: SlotRelease) -> Held {
        Held {
            forwarder: None,
            child: None,
            uffd: None,
            sandbox: None,
            admission: None,
            cgroup: None,
            slot,
            dir,
            spawner: None,
            lock: None,
            release: Some(release),
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // No new connection reaches the dying VM (a reset's hand-off holds them for the next
        // one); a pooled forwarder stays bound.
        let forwarder = self.forwarder.take();
        if let Some(f) = &forwarder {
            f.release();
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.uffd.take();
        self.sandbox.take();
        self.admission.take();
        if let Some(cg) = self.cgroup.take() {
            let _ = cg.destroy(CGROUP_DESTROY_TIMEOUT);
        }
        match self.release.take() {
            Some(release) => release(forwarder),
            None => {
                drop(forwarder);
                SlotManager {
                    net: self.slot.net,
                    runner: &RealRunner,
                }
                .teardown(&self.slot);
            }
        }
        retire_sockets(&self.dir);
        self.spawner.take();
        self.lock.take();
    }
}

/// A booted VM and everything it holds. Dropping it SIGKILLs Firecracker and releases the
/// slot, forwarder and cgroup; the instance directory stays (its owner removes it).
#[derive(Debug)]
pub struct Instance {
    pub booted: Booted,
    control: Control,
    held: Held,
}

/// What runs in instance dir `dir`, for messages: `runsc` when it holds a gVisor state dir.
pub(crate) fn vmm_name(dir: &Path) -> &'static str {
    if dir.join(crate::gvisor::STATE_DIR).is_dir() {
        "runsc"
    } else {
        "firecracker"
    }
}

/// The `in use` error for a slot whose host ports something else holds.
pub(crate) fn ports_in_use(slot: &Slot, e: &std::io::Error) -> PropelError {
    let ports = slot.host_ports();
    PropelError::InUse {
        kind: crate::net::slots::SLOT_KIND.into(),
        id: slot.n.to_string(),
        dependents: vec![format!(
            "whatever holds a host port in {}–{} ({e}; pass another --slot)",
            ports[0],
            ports[ports.len() - 1]
        )],
    }
}

/// Fails the boot when its VM (Firecracker, or `runsc`) died or a stop was requested.
pub(crate) fn check_alive(pid: u32, dir: &Path, what: &str, tail: &[String]) -> crate::Result<()> {
    if !running(pid) {
        return Err(boot_failure(
            format!("{} exited {what}", vmm_name(dir)),
            dir,
            tail,
        ));
    }
    if super::stop_requested() {
        return Err(boot_failure(super::stop_message(what), dir, tail));
    }
    Ok(())
}

impl Instance {
    /// Boots `spec` and waits until it is ready: in run mode the `Done (` line **and** a real
    /// SLP on the direct address; in bake mode the `Done (` line.
    pub fn boot(spec: &BootSpec) -> crate::Result<Instance> {
        let t0 = Instant::now();
        check_extra_ports(&spec.extra_ports)?;
        let slot = spec.net.slot(spec.slot).map_err(PropelError::InvalidArgument)?;
        let lock = slot.lock(Path::new(SLOT_LOCK_DIR))?;
        let dir = spec.dir.clone();
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        // Firecracker appends to an existing log file.
        let fc_log = dir.join(config::FC_LOG);
        File::create(&fc_log).map_err(|e| PropelError::io("create", &fc_log, e))?;
        let serial_path = dir.join(config::SERIAL_LOG);
        let serial = File::create(&serial_path).map_err(|e| PropelError::io("create", &serial_path, e))?;

        let mut held = Held::new(slot, dir.clone(), lock);
        let mgr = SlotManager {
            net: spec.net,
            runner: &RealRunner,
        };
        mgr.ensure(&slot)?;
        mgr.set_egress(&slot, spec.egress)?;
        if spec.mode == GuestMode::Run && spec.forward {
            let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &slot.host_ports()).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AddrInUse {
                    ports_in_use(&slot, &e)
                } else {
                    PropelError::Internal(format!("forwarder: {e}"))
                }
            })?;
            // Held from the start; re-armed with the boot's own deadline at `InstanceStart`.
            f.starting(Instant::now() + API_TIMEOUT + spec.ready_timeout);
            held.forwarder = Some(f);
        }
        // Optional (§3.2): without a writable cgroup2 hierarchy the VM runs without one, which
        // `Booted::cgroup` reports.
        if spec.cgroup {
            held.cgroup = InstanceCgroup::create(Path::new(cgroup::CGROUP_ROOT), &spec.id).ok();
        }
        let prepare = t0.elapsed();

        let spawner = Spawner::start().map_err(|e| PropelError::Internal(format!("fc-spawner: {e}")))?;
        let t_fork = Instant::now();
        let (spawn, configure, instance_start, t_start, pid) = match &spec.gvisor {
            None => {
                let child = spawner
                    .spawn(SpawnSpec {
                        exe: spec.firecracker.clone(),
                        args: config::args(),
                        cwd: dir.clone(),
                        netns: Some(slot.netns_path()),
                        cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
                        output: Some(serial),
                    })
                    .map_err(|e| PropelError::Internal(format!("spawn firecracker: {e}")))?;
                held.spawner = Some(spawner);
                let pid = child.id();
                held.child = Some(child);
                spec.started.tell(pid);
                let api = FcApi::new(&dir.join(config::API_SOCK), API_TIMEOUT);
                let spawn = api
                    .wait_listening(API_TIMEOUT, || running(pid))
                    .map_err(|m| boot_failure(m, &dir, &[]))?;
                let cfg = BootConfig {
                    kernel: spec.kernel.clone(),
                    rootfs: spec.rootfs.clone(),
                    server: spec.server_image.clone(),
                    mode: spec.mode,
                    vcpus: spec.vcpus,
                    mem_mib: spec.mem_mib,
                    fast_boot: spec.fast_boot,
                };
                let calls = cfg.calls();
                let t_cfg = Instant::now();
                let (start_call, config_calls) = calls.split_last().expect("calls end with InstanceStart");
                for c in config_calls {
                    api.put(c.path, &c.body)
                        .map_err(|e| boot_failure(e.to_string(), &dir, &[]))?;
                }
                let configure = t_cfg.elapsed();
                let t_start = Instant::now();
                api.put(start_call.path, &start_call.body)
                    .map_err(|e| boot_failure(e.to_string(), &dir, &[]))?;
                (spawn, configure, t_start.elapsed(), t_start, pid)
            }
            Some(g) => {
                // `runsc run` in the foreground: the sandbox is up once its guest answers.
                let sb = crate::gvisor::SandboxSpec {
                    cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
                    ..g.sandbox(spec)
                };
                held.sandbox = Some(crate::gvisor::linux::Sandbox::prepare(&g.runsc, &sb, &slot)?);
                let child = spawner
                    .spawn(SpawnSpec {
                        exe: g.runsc.clone(),
                        args: sb.run_args(),
                        cwd: dir.clone(),
                        netns: None,
                        cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
                        output: Some(serial),
                    })
                    .map_err(|e| PropelError::Internal(format!("spawn runsc: {e}")))?;
                held.spawner = Some(spawner);
                let pid = child.id();
                held.child = Some(child);
                spec.started.tell(pid);
                (Duration::ZERO, Duration::ZERO, Duration::ZERO, t_fork, pid)
            }
        };

        let deadline = t_start + spec.ready_timeout;
        if let Some(f) = &held.forwarder {
            f.starting(deadline);
        }
        let (mut control, hello) = connect_control(&dir, pid, deadline)?;
        let guest_hello = t_start.elapsed();

        let (direct, host) = slot.game();
        let mut wait = ReadyWait::new(spec.mode, direct.into());
        wait.log = spec.ready_log.clone();
        wait.fail_on = spec.fail_on_log.clone();
        wait.run(&mut control, &dir, pid, t_start, deadline)?;
        if wait.slp.is_none() && spec.mode == GuestMode::Run {
            // Ready by log line: one best-effort ping for the protocol number.
            wait.slp = slp::ping(direct.into(), SLP_TIMEOUT).ok();
        }
        let ready = t_fork.elapsed();

        let forwarded = |i: u16| {
            held.forwarder
                .as_ref()
                .map(|_| SocketAddr::from((Ipv4Addr::LOCALHOST, slot.host_port(i))))
        };
        let ports: Vec<PortMap> = std::iter::once(GAME_PORT)
            .chain(spec.extra_ports.iter().copied())
            .zip(0u16..)
            .map(|(g, i)| PortMap {
                guest: g,
                direct: slot.direct(g).into(),
                host: forwarded(i),
            })
            .collect();
        if let Some(f) = &held.forwarder {
            f.live(ports.iter().map(|p| Some(p.direct)).collect());
        }

        let booted = Booted {
            id: spec.id.clone(),
            dir: dir.clone(),
            mode: spec.mode,
            firecracker_pid: pid,
            slot: spec.slot,
            netns: slot.netns(),
            direct: direct.into(),
            host: held.forwarder.as_ref().map(|_| host.into()),
            ports,
            egress: spec.egress,
            cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
            guest: hello,
            paper_done_secs: wait.done_secs,
            slp: wait.slp.take(),
            timings_ms: Timings {
                prepare_ms: ms(prepare),
                spawn_ms: ms(spawn),
                configure_ms: ms(configure),
                instance_start_ms: ms(instance_start),
                guest_hello_ms: ms(guest_hello),
                done_ms: wait.done_at.map(ms),
                slp_ms: wait.slp_at.map(ms),
                boot_ms: ms(ready),
                total_ms: ms(t0.elapsed()),
            },
            log_offset: wait.offset,
        };
        let state = dir.join(STATE_FILE);
        let mut json = serde_json::to_vec_pretty(&booted).map_err(PropelError::internal)?;
        json.push(b'\n');
        crate::fsx::write_atomic(&state, &json, 0o644)?;
        Ok(Instance {
            booted,
            control,
            held,
        })
    }

    /// `None` while Firecracker runs, else its exit status.
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.held.child.as_mut()?.try_wait().ok().flatten()
    }

    pub fn control(&mut self) -> &mut Control {
        &mut self.control
    }

    /// The Firecracker API of this VM.
    pub fn api(&self) -> FcApi {
        self.api_with(API_TIMEOUT)
    }

    /// The Firecracker API with a longer reply timeout (a Full snapshot answers only once the
    /// whole guest memory is written).
    pub fn api_with(&self, timeout: Duration) -> FcApi {
        FcApi::new(&self.booted.dir.join(config::API_SOCK), timeout)
    }

    /// Pauses the VM (Firecracker's API, or `runsc pause`). Nothing resumes it.
    pub fn pause_vm(&self) -> crate::Result<()> {
        match &self.held.sandbox {
            Some(sb) => sb.pause(),
            None => self
                .api()
                .pause()
                .map_err(|e| PropelError::Internal(e.to_string())),
        }
    }

    /// Writes the paused VM's full snapshot into `dst`: Firecracker's `snapshot/create`, or
    /// `runsc checkpoint` (`checkpoint.img` as the vmstate, `pages.img` as the memory).
    pub fn snapshot_into(
        &self,
        dst: &crate::vm::StagingDir,
        mem_mib: u32,
    ) -> crate::Result<crate::vm::SnapshotFiles> {
        snapshot_held(&self.held, dst, mem_mib)
    }

    /// SIGKILL Firecracker and reap it, then release everything else; how it ended (`None` if
    /// it was already reaped).
    pub fn kill(mut self) -> Option<std::process::ExitStatus> {
        let st = self.held.child.take().and_then(|mut c| {
            let _ = c.kill();
            c.wait().ok()
        });
        drop(self);
        st
    }

    /// Bake mode: `shutdown` (init stops Paper, syncs, unmounts and reboots), then wait for
    /// Firecracker to exit cleanly. Returns Paper's exit code.
    pub fn finish_bake(mut self, timeout: Duration) -> crate::Result<i32> {
        let r: ShutdownResult = self.control.call(
            Op::Shutdown {
                timeout_ms: crate::error::duration_ms(timeout),
            },
            timeout + Duration::from_secs(10),
        )?;
        let dir = self.booted.dir.clone();
        let t = Instant::now();
        let status = loop {
            if let Some(st) = self.exited() {
                break st;
            }
            if super::stop_requested() {
                return Err(boot_failure(
                    super::stop_message("while the guest powered off"),
                    &dir,
                    &[],
                ));
            }
            if t.elapsed() > POWER_OFF_TIMEOUT {
                return Err(boot_failure(
                    format!(
                        "the guest did not power off within {} s of shutdown",
                        POWER_OFF_TIMEOUT.as_secs()
                    ),
                    &dir,
                    &[],
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // A guest reboot is Firecracker's clean exit; anything else (a crash, a signal) may
        // have left the drive mid-write.
        if !status.success() {
            return Err(boot_failure(
                format!("{} exited ({status}) after shutdown", vmm_name(&dir)),
                &dir,
                &[],
            ));
        }
        Ok(r.exit_code)
    }

    /// A failure report for an instance that died after it was ready.
    pub fn crashed(&self, status: std::process::ExitStatus) -> PropelError {
        let what = format!("{} exited ({status})", vmm_name(&self.booted.dir));
        match boot_failure(what, &self.booted.dir, &[]) {
            PropelError::BootFailed { message, log_tail } => PropelError::GuestCrashed { message, log_tail },
            other => other,
        }
    }
}

/// [`Instance::snapshot_into`] for whatever `held` holds; the time it took is `create_ms`.
pub(crate) fn snapshot_held(
    held: &Held,
    dst: &crate::vm::StagingDir,
    mem_mib: u32,
) -> crate::Result<crate::vm::SnapshotFiles> {
    let t = Instant::now();
    let timeout = crate::fc::vm::snapshot_timeout(mem_mib, dst.is_on_disk());
    if let Some(sb) = &held.sandbox {
        // Like Firecracker's snapshot/create: the whole memory is written.
        sb.checkpoint(dst.path(), timeout)?;
        let (vmstate, mem, meta) = crate::gvisor::linux::checkpoint_files(dst.path());
        return Ok(crate::vm::SnapshotFiles {
            vmstate,
            mem,
            pages_meta: Some(meta),
            create_ms: ms(t.elapsed()),
        });
    }
    // A dump to disk takes long enough that a kill or the daemon's shutdown must not wait for it.
    let stop = || dst.is_on_disk() && super::stop_requested();
    FcApi::new(&held.dir.join(config::API_SOCK), timeout)
        .put_unless("/snapshot/create", &crate::fc::vm::snapshot_body(dst), &stop)
        .map_err(|e| PropelError::Internal(format!("snapshot/create: {e}")))?;
    Ok(crate::vm::SnapshotFiles {
        vmstate: dst.vmstate(),
        mem: dst.mem(),
        pages_meta: None,
        create_ms: ms(t.elapsed()),
    })
}

/// The guest's control channel, retried every [`CONTROL_RETRY`] until its listener exists (it
/// comes up a second or so after `InstanceStart`), Firecracker dies, a stop is requested, or
/// `deadline`. Once connected, `hello` is definitive: a protocol mismatch is not retried.
fn connect_control(dir: &Path, pid: u32, deadline: Instant) -> crate::Result<(Control, HelloResult)> {
    let uds = dir.join(config::VSOCK_UDS);
    let what = "before the guest answered";
    let stream = vsock::connect_with(
        &uds,
        CONTROL_PORT,
        deadline.saturating_duration_since(Instant::now()),
        CONTROL_RETRY,
        || check_alive(pid, dir, what, &[]),
    )
    .map_err(|e| match e {
        PropelError::Timeout { .. } => boot_failure(
            format!("the guest's control channel never answered: {e}"),
            dir,
            &[],
        ),
        other => other,
    })?;
    let mut c = Control::on(stream)?;
    let hello = c.hello(CONTROL_TIMEOUT)?;
    Ok((c, hello))
}

/// How long a boot that logged a [`BootSpec::fail_on_log`] line goes on, for the rest of what it
/// has to say about it.
const FAIL_ON_LOG_REST: Duration = Duration::from_secs(1);

/// The readiness poll: Paper's log through `logs`, `health` once a second, and in run mode —
/// once `Done (` is logged — a real SLP every poll.
struct ReadyWait {
    mode: GuestMode,
    direct: SocketAddr,
    /// Ready on a log line instead of an SLP.
    log: Option<regex::Regex>,
    log_at: Option<Duration>,
    /// A line that ends the boot, and the one that did.
    fail_on: regex::RegexSet,
    failed: Option<(Duration, String)>,
    offset: u64,
    tail: VecDeque<String>,
    done_at: Option<Duration>,
    done_secs: Option<f64>,
    slp_at: Option<Duration>,
    slp: Option<SlpResult>,
}

impl ReadyWait {
    fn new(mode: GuestMode, direct: SocketAddr) -> Self {
        ReadyWait {
            mode,
            direct,
            log: None,
            log_at: None,
            fail_on: regex::RegexSet::empty(),
            failed: None,
            offset: 0,
            tail: VecDeque::with_capacity(TAIL_LINES),
            done_at: None,
            done_secs: None,
            slp_at: None,
            slp: None,
        }
    }

    fn tail_vec(&self) -> Vec<String> {
        self.tail.iter().cloned().collect()
    }

    /// Whether a `fail_on` line was logged, and what follows it (a stack trace, its `Caused by:`)
    /// had [`FAIL_ON_LOG_REST`] to be logged.
    fn failed(&self, since_start: Duration) -> bool {
        self.failed
            .as_ref()
            .is_some_and(|(at, _)| since_start.saturating_sub(*at) >= FAIL_ON_LOG_REST)
    }

    /// How the boot ended: a `fail_on` line is why, whatever came of it since (the server exited,
    /// the VM is off, the time is up) but a stop.
    fn verdict(&self, end: crate::Result<()>, dir: &Path) -> crate::Result<()> {
        let Some((_, line)) = &self.failed else {
            return end;
        };
        match end {
            Ok(()) if super::stop_requested() => Err(super::stopped("during boot")),
            Err(e) if super::stop_requested() || !matches!(e, PropelError::BootFailed { .. }) => Err(e),
            _ => Err(boot_failure(
                format!("the server logged: {line}"),
                dir,
                &self.tail_vec(),
            )),
        }
    }

    fn ready(&self) -> bool {
        self.failed.is_none()
            && self.done_at.is_some()
            && match (self.mode, &self.log) {
                (GuestMode::Bake, _) => true,
                (GuestMode::Run | GuestMode::Durable, Some(_)) => self.log_at.is_some(),
                (GuestMode::Run | GuestMode::Durable, None) => self.slp_at.is_some(),
            }
    }

    fn observe(&mut self, l: LogLine, since_start: Duration) {
        if self.done_at.is_none()
            && let Some(s) = done_secs(&l.text)
        {
            self.done_at = Some(since_start);
            self.done_secs = Some(s);
        }
        let text = crate::console::strip_ansi(&l.text);
        if self.log_at.is_none()
            && let Some(re) = &self.log
            && re.is_match(&text)
        {
            self.log_at = Some(since_start);
        }
        if self.failed.is_none() && self.fail_on.is_match(&text) {
            // The report starts at this line: what came before doesn't explain it.
            self.tail.clear();
            self.failed = Some((since_start, text));
        }
        if self.tail.len() == TAIL_LINES {
            if self.failed.is_some() {
                return;
            }
            self.tail.pop_front();
        }
        self.tail.push_back(l.text);
    }

    /// A control request's error: a timeout is retried next poll, anything else (a closed
    /// channel, a guest error) ends the boot with the log tail.
    fn transient<T>(&self, r: crate::Result<T>, dir: &Path) -> crate::Result<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(PropelError::Timeout { .. }) => Ok(None),
            Err(e) => Err(boot_failure(
                format!("the guest's control channel failed during boot: {e}"),
                dir,
                &self.tail_vec(),
            )),
        }
    }

    fn run(
        &mut self,
        c: &mut Control,
        dir: &Path,
        pid: u32,
        t_start: Instant,
        deadline: Instant,
    ) -> crate::Result<()> {
        let end = self.until_ready(c, dir, pid, t_start, deadline);
        self.verdict(end, dir)
    }

    /// Reads what was logged since; whether that was all (`false`: the guest took too long).
    fn drain(&mut self, c: &mut Control, dir: &Path, t_start: Instant) -> crate::Result<bool> {
        let drained = c.drain_logs(self.offset, CONTROL_TIMEOUT, |l| {
            self.observe(l, t_start.elapsed());
            Ok(())
        });
        let next = self.transient(drained, dir)?;
        self.offset = next.unwrap_or(self.offset);
        Ok(next.is_some())
    }

    /// Until it is ready or [`ReadyWait::failed`].
    fn until_ready(
        &mut self,
        c: &mut Control,
        dir: &Path,
        pid: u32,
        t_start: Instant,
        deadline: Instant,
    ) -> crate::Result<()> {
        let mut last_health: Option<Instant> = None;
        loop {
            check_alive(pid, dir, "during boot", &self.tail_vec())?;
            self.drain(c, dir, t_start)?;
            if self.failed(t_start.elapsed()) {
                return Ok(());
            }
            if self.mode != GuestMode::Bake
                && self.log.is_none()
                && self.done_at.is_some()
                && self.slp_at.is_none()
                && let Ok(s) = slp::ping(self.direct, SLP_TIMEOUT)
            {
                self.slp_at = Some(t_start.elapsed());
                self.slp = Some(s);
            }
            // What it logged up to here counts too: a ping takes a while.
            if self.ready() && (self.fail_on.is_empty() || self.drain(c, dir, t_start)? && self.ready()) {
                return Ok(());
            }
            if last_health.is_none_or(|t| t.elapsed() >= HEALTH_EVERY) {
                last_health = Some(Instant::now());
                let h = c.call::<HealthResult>(Op::Health, CONTROL_TIMEOUT);
                if let Some(h) = self.transient(h, dir)?
                    && h.java.state == JavaState::Exited
                {
                    // What it logged last is why.
                    let _ = c.drain_logs(self.offset, CONTROL_TIMEOUT, |l| {
                        self.observe(l, t_start.elapsed());
                        Ok(())
                    });
                    return Err(boot_failure(
                        format!(
                            "the server exited (code {:?}) before it was ready",
                            h.java.exit_code
                        ),
                        dir,
                        &self.tail_vec(),
                    ));
                }
            }
            if Instant::now() >= deadline {
                let what = match (self.done_at, &self.log) {
                    (None, _) => "no `Done (` line".to_owned(),
                    (Some(_), Some(re)) => format!("no log line matching {:?}", re.as_str()),
                    (Some(_), None) => "no SLP answer on the direct address".to_owned(),
                };
                return Err(boot_failure(
                    format!("not ready in time: {what}"),
                    dir,
                    &self.tail_vec(),
                ));
            }
            std::thread::sleep(POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guard tears down everything it holds and leaves the instance directory. Real `ip`
    /// commands (CI's `netns` job runs the ignored tests as root).
    #[test]
    #[ignore = "needs root and iproute2"]
    fn the_guard_releases_the_slot_and_the_lock_on_drop() {
        let net = SlotNet::default();
        let slot = net.slot(251).unwrap();
        let d = tempfile::tempdir().unwrap();
        let locks = d.path().join("locks");
        let mgr = SlotManager {
            net,
            runner: &RealRunner,
        };
        mgr.ensure(&slot).unwrap();
        std::fs::write(d.path().join(config::VSOCK_UDS), "").unwrap();
        let mut held = Held::new(slot, d.path().to_path_buf(), slot.lock(&locks).unwrap());
        held.child = Some(std::process::Command::new("sleep").arg("30").spawn().unwrap());
        let pid = held.child.as_ref().unwrap().id();
        assert!(slot.exists());
        assert!(slot.lock(&locks).is_err(), "held");
        drop(held);
        assert!(!slot.exists(), "the slot is torn down");
        assert!(!running(pid), "firecracker is killed and reaped");
        assert!(
            !d.path().join(config::VSOCK_UDS).exists(),
            "the sockets are retired"
        );
        assert!(d.path().exists(), "the instance dir stays");
        slot.lock(&locks).unwrap();
    }

    #[test]
    fn running_tells_live_from_gone_and_zombie() {
        assert!(running(std::process::id()));
        assert!(!running(u32::MAX));
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        // Unreaped: a zombie once it exits.
        let t = Instant::now();
        while running(pid) {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        c.wait().unwrap();
        assert!(!running(pid));
    }

    #[test]
    fn a_taken_port_block_is_in_use_and_names_the_range() {
        let slot = SlotNet::default().slot(2).unwrap();
        let e = ports_in_use(
            &slot,
            &std::io::Error::new(std::io::ErrorKind::AddrInUse, "bind 127.0.0.1:25641: taken"),
        );
        assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
        let s = e.to_string();
        assert!(s.contains("25640–25659") && s.contains("25641: taken"), "{s}");
    }

    #[test]
    fn readiness_needs_done_and_in_run_mode_an_slp() {
        let direct: SocketAddr = "10.201.0.2:25565".parse().unwrap();
        let line = |t: &str| LogLine {
            offset: 0,
            text: t.to_owned(),
        };
        let mut w = ReadyWait::new(GuestMode::Run, direct);
        w.observe(line("[INFO]: Loading"), Duration::from_millis(5));
        assert!(!w.ready());
        w.observe(
            line(r#"[INFO]: Done (1.5s)! For help, type "help""#),
            Duration::from_millis(9),
        );
        w.observe(line(r#"[INFO]: Done (9.9s)! again"#), Duration::from_millis(10));
        assert_eq!(
            (w.done_at, w.done_secs),
            (Some(Duration::from_millis(9)), Some(1.5))
        );
        assert!(!w.ready(), "run mode also needs the SLP");
        w.slp_at = Some(Duration::from_millis(11));
        assert!(w.ready());
        let mut b = ReadyWait::new(GuestMode::Bake, direct);
        b.observe(line(r#"Done (2s)! For help"#), Duration::ZERO);
        assert!(b.ready());
        // The tail keeps the last TAIL_LINES lines.
        for i in 0..TAIL_LINES + 5 {
            b.observe(line(&format!("l{i}")), Duration::ZERO);
        }
        assert_eq!(b.tail.len(), TAIL_LINES);
        assert_eq!(b.tail.back().cloned(), Some(format!("l{}", TAIL_LINES + 4)));
    }

    #[test]
    fn a_log_condition_replaces_the_slp_and_still_needs_done() {
        let line = |t: &str| LogLine {
            offset: 0,
            text: t.to_owned(),
        };
        let mut w = ReadyWait::new(GuestMode::Run, "10.201.0.2:25565".parse().unwrap());
        w.log = Some(regex::Regex::new("^Timings Reset$").unwrap());
        w.observe(line("\x1b[32mTimings Reset\x1b[0m"), Duration::from_millis(3));
        assert_eq!(w.log_at, Some(Duration::from_millis(3)), "matched ANSI-stripped");
        assert!(!w.ready(), "Done ( is still required");
        w.observe(line("Done (1.0s)! For help"), Duration::from_millis(4));
        assert!(w.ready());
        assert!(w.slp_at.is_none());
    }

    #[test]
    fn a_fail_on_log_line_ends_the_boot_with_what_follows_it() {
        let d = tempfile::tempdir().unwrap();
        let line = |t: &str| LogLine {
            offset: 0,
            text: t.to_owned(),
        };
        let at = Duration::from_secs;
        let mut w = ReadyWait::new(GuestMode::Run, "10.201.0.2:25565".parse().unwrap());
        w.fail_on = regex::RegexSet::new(["^Could not load"]).unwrap();
        w.observe(line("Loading plugins"), at(1));
        assert!(!w.failed(at(9)) && w.verdict(Ok(()), d.path()).is_ok());
        w.observe(line("\x1b[31mCould not load 'a.jar'\x1b[0m"), at(10));
        w.observe(line("Caused by: ClassNotFoundException: a.B"), at(10));
        w.observe(line("Done (1.0s)! For help"), at(10));
        w.slp_at = Some(at(10));
        assert!(!w.ready(), "ready or not, it failed");
        assert!(!w.failed(at(10)), "its stack trace may still come");
        // However much it logs after it, the report starts at the line.
        for i in 0..TAIL_LINES {
            w.observe(line(&format!("l{i}")), at(10));
        }
        assert!(w.failed(at(11)));
        // The line is why, also when the server exited over it meanwhile.
        let exited = boot_failure("firecracker exited during boot".into(), d.path(), &[]);
        for end in [Ok(()), Err(exited)] {
            let e = w.verdict(end, d.path()).unwrap_err();
            assert!(
                e.to_string()
                    .contains("the server logged: Could not load 'a.jar'"),
                "{e}"
            );
        }
        // A stop is told as one, also when it comes as the boot had ended: never as ready.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let e = crate::boot::with_cancel(stop, || w.verdict(Ok(()), d.path())).unwrap_err();
        assert!(e.to_string().contains("stopped (cancelled) during boot"), "{e}");
        let Err(PropelError::BootFailed { message, log_tail }) = w.verdict(Ok(()), d.path()) else {
            panic!("not failed");
        };
        assert_eq!(message, "the server logged: Could not load 'a.jar'");
        let paper: Vec<&str> = log_tail
            .iter()
            .filter_map(|l| l.strip_prefix("paper: "))
            .collect();
        assert_eq!(
            paper[..2],
            ["Could not load 'a.jar'", "Caused by: ClassNotFoundException: a.B"]
        );
        assert_eq!(paper.len(), TAIL_LINES);
    }

    #[test]
    fn control_timeouts_are_retried_and_other_errors_end_the_boot() {
        let d = tempfile::tempdir().unwrap();
        let w = ReadyWait::new(GuestMode::Bake, "10.201.0.2:25565".parse().unwrap());
        assert_eq!(w.transient(Ok(3), d.path()).unwrap(), Some(3));
        let t: crate::Result<u8> = Err(PropelError::timeout("x", Duration::ZERO));
        assert_eq!(w.transient(t, d.path()).unwrap(), None);
        let e: crate::Result<u8> = Err(PropelError::Internal(vsock::CHANNEL_CLOSED.into()));
        let e = w.transient(e, d.path()).unwrap_err();
        assert!(matches!(e, PropelError::BootFailed { .. }), "{e:?}");
        assert!(e.to_string().contains(vsock::CHANNEL_CLOSED), "{e}");
    }

    #[test]
    fn a_dead_boot_fails_with_the_reason() {
        let d = tempfile::tempdir().unwrap();
        check_alive(std::process::id(), d.path(), "during boot", &[]).unwrap();
        let e = check_alive(u32::MAX, d.path(), "during boot", &[]).unwrap_err();
        assert!(e.to_string().contains("firecracker exited during boot"), "{e}");
    }
}
