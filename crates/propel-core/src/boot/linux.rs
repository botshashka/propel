//! A real cold boot on Linux (root + KVM). See the parent module for the sequence.

use super::{TAIL_LINES, Timings, boot_failure, done_secs, ms};
use crate::PropelError;
use crate::fc::api::FcApi;
use crate::fc::cgroup::{self, InstanceCgroup};
use crate::fc::config::{self, BootConfig};
use crate::fc::spawner::{SpawnSpec, Spawner};
use crate::mc::slp::{self, SlpResult};
use crate::net::forward::Forwarder;
use crate::net::slots::{Egress, Slot, SlotManager, SlotNet};
use crate::setup::RealRunner;
use crate::vsock::Control;
use propel_proto::control::{HealthResult, HelloResult, JavaState, Op, ShutdownResult};
use propel_proto::guest::{GAME_PORT, GuestMode};
use std::collections::VecDeque;
use std::fs::File;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

const API_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
const HEALTH_EVERY: Duration = Duration::from_secs(1);
const SLP_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct BootSpec {
    pub firecracker: PathBuf,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub server_image: PathBuf,
    pub mode: GuestMode,
    pub vcpus: u32,
    pub mem_mib: u32,
    pub net: SlotNet,
    pub slot: u16,
    pub egress: Egress,
    /// Guest ports behind host ports `i = 1..` (the game port is always `i = 0`).
    pub extra_ports: Vec<u16>,
    pub instances_dir: PathBuf,
    pub id: String,
    /// Place the VM in its own cgroup when a cgroup2 hierarchy is writable.
    pub cgroup: bool,
    pub ready_timeout: Duration,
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
    pub egress: &'static str,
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

/// A booted VM and everything it holds. Dropping it SIGKILLs Firecracker and releases the
/// slot, forwarder and cgroup; [`Instance::keep_dir`] keeps the instance directory.
#[derive(Debug)]
pub struct Instance {
    pub booted: Booted,
    child: Child,
    control: Control,
    forwarder: Option<Forwarder>,
    cgroup: Option<InstanceCgroup>,
    slot: Slot,
    net: SlotNet,
    _slot_lock: File,
    keep_dir: bool,
    // Last: the spawner thread outlives the child's kill in Drop.
    spawner: Option<Spawner>,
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

/// An exclusive `flock` on the slot, so two debug boots never share one.
fn lock_slot(n: u16) -> crate::Result<File> {
    let dir = Path::new(super::SLOT_LOCK_DIR);
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    let path = dir.join(format!("{n}.lock"));
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| PropelError::io("open", &path, e))?;
    // SAFETY: flock on an fd we own.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(PropelError::InvalidArgument(format!(
            "slot {n} is in use by another boot (pass --slot)"
        )));
    }
    Ok(f)
}

/// Partial state while booting; cleaned up on any failure. [`Building::commit`] disarms it once
/// an [`Instance`] owns everything.
struct Building {
    committed: bool,
    spawner: Option<Spawner>,
    child: Option<Child>,
    forwarder: Option<Forwarder>,
    cgroup: Option<InstanceCgroup>,
    slot: Slot,
    net: SlotNet,
}

impl Building {
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for Building {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.forwarder.take();
        if let Some(cg) = self.cgroup.take() {
            let _ = cg.destroy(Duration::from_secs(2));
        }
        SlotManager {
            net: self.net,
            runner: &RealRunner,
        }
        .teardown(&self.slot);
        self.spawner.take();
    }
}

impl Instance {
    /// Boots `spec` and waits until it is ready: in run mode the `Done (` line **and** a real
    /// SLP on the direct address; in bake mode the `Done (` line.
    pub fn boot(spec: &BootSpec) -> crate::Result<Instance> {
        let t0 = Instant::now();
        let slot = spec.net.slot(spec.slot).map_err(PropelError::InvalidArgument)?;
        let lock = lock_slot(spec.slot)?;
        let dir = spec.instances_dir.join(&spec.id);
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        // Firecracker appends to an existing log file.
        let fc_log = dir.join(config::FC_LOG);
        File::create(&fc_log).map_err(|e| PropelError::io("create", &fc_log, e))?;
        let serial_path = dir.join(config::SERIAL_LOG);
        let serial = File::create(&serial_path).map_err(|e| PropelError::io("create", &serial_path, e))?;

        let mut b = Building {
            committed: false,
            spawner: None,
            child: None,
            forwarder: None,
            cgroup: None,
            slot,
            net: spec.net,
        };
        let mgr = SlotManager {
            net: spec.net,
            runner: &RealRunner,
        };
        mgr.ensure(&slot)?;
        mgr.set_egress(&slot, spec.egress)?;
        if spec.mode == GuestMode::Run {
            let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &slot.host_ports())
                .map_err(|e| PropelError::Internal(format!("forwarder: {e}")))?;
            f.starting(spec.ready_timeout);
            b.forwarder = Some(f);
        }
        let cg_root = Path::new(cgroup::CGROUP_ROOT);
        if spec.cgroup && cgroup::available(cg_root) {
            b.cgroup = Some(
                InstanceCgroup::create(cg_root, &spec.id)
                    .map_err(|e| PropelError::io("create cgroup", cg_root, e))?,
            );
        }
        let prepare = t0.elapsed();

        let spawner = Spawner::start().map_err(|e| PropelError::Internal(format!("fc-spawner: {e}")))?;
        let t_fork = Instant::now();
        let child = spawner
            .spawn(SpawnSpec {
                exe: spec.firecracker.clone(),
                args: config::args(),
                cwd: dir.clone(),
                netns: Some(slot.netns_path()),
                cgroup: b.cgroup.as_ref().map(|c| c.path.clone()),
                output: Some(serial),
            })
            .map_err(|e| PropelError::Internal(format!("spawn firecracker: {e}")))?;
        b.spawner = Some(spawner);
        let pid = child.id();
        b.child = Some(child);

        let api = FcApi {
            sock: dir.join(config::API_SOCK),
            timeout: API_TIMEOUT,
        };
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
        };
        let calls = cfg.calls();
        let t_cfg = Instant::now();
        let (start_call, config_calls) = calls.split_last().expect("calls end with InstanceStart");
        for c in config_calls {
            debug_assert_eq!(c.method, "PUT");
            api.put(c.path, &c.body)
                .map_err(|e| boot_failure(e.to_string(), &dir, &[]))?;
        }
        let configure = t_cfg.elapsed();
        let t_start = Instant::now();
        api.put(start_call.path, &start_call.body)
            .map_err(|e| boot_failure(e.to_string(), &dir, &[]))?;
        let instance_start = t_start.elapsed();

        let deadline = t_start + spec.ready_timeout;
        let (mut control, hello) = connect_control(&dir, pid, deadline)?;
        let guest_hello = t_start.elapsed();

        let (direct, host) = slot.game();
        let mut wait = ReadyWait::new(spec.mode, direct.into());
        wait.run(&mut control, &dir, pid, t_start, deadline)?;
        let ready = t_fork.elapsed();

        let mut ports = vec![PortMap {
            guest: GAME_PORT,
            direct: direct.into(),
            host: b.forwarder.as_ref().map(|_| host.into()),
        }];
        for (i, &g) in spec.extra_ports.iter().enumerate() {
            let i = u16::try_from(i + 1)
                .ok()
                .filter(|&i| i < crate::recipe::PORTS_PER_SLOT)
                .ok_or_else(|| {
                    PropelError::InvalidArgument(format!(
                        "at most {} extra ports",
                        crate::recipe::MAX_EXTRA_PORTS
                    ))
                })?;
            ports.push(PortMap {
                guest: g,
                direct: slot.direct(g).into(),
                host: b
                    .forwarder
                    .as_ref()
                    .map(|_| SocketAddr::from((Ipv4Addr::LOCALHOST, slot.host_port(i)))),
            });
        }
        if let Some(f) = &b.forwarder {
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
            host: b.forwarder.as_ref().map(|_| host.into()),
            ports,
            egress: spec.egress.as_str(),
            cgroup: b.cgroup.as_ref().map(|c| c.path.clone()),
            guest: hello,
            paper_done_secs: wait.done_secs,
            slp: wait.slp.clone(),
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
        let state = dir.join("state.json");
        let mut json = serde_json::to_vec_pretty(&booted).map_err(PropelError::internal)?;
        json.push(b'\n');
        crate::fsx::write_atomic(&state, &json, 0o644)?;

        b.commit();
        Ok(Instance {
            booted,
            child: b.child.take().expect("spawned"),
            control,
            forwarder: b.forwarder.take(),
            cgroup: b.cgroup.take(),
            slot,
            net: spec.net,
            _slot_lock: lock,
            keep_dir: false,
            spawner: b.spawner.take(),
        })
    }

    pub fn keep_dir(&mut self, keep: bool) {
        self.keep_dir = keep;
    }

    /// `None` while Firecracker runs, else its exit status.
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    pub fn control(&mut self) -> &mut Control {
        &mut self.control
    }

    /// Bake mode: `shutdown` (init stops Paper, syncs, unmounts and reboots), then wait for
    /// Firecracker to exit. Returns Paper's exit code.
    pub fn finish_bake(mut self, timeout: Duration) -> crate::Result<i32> {
        let r: ShutdownResult = self.control.call(
            Op::Shutdown {
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            },
            timeout + Duration::from_secs(10),
        )?;
        let t = Instant::now();
        while self.exited().is_none() {
            if t.elapsed() > Duration::from_secs(30) {
                return Err(boot_failure(
                    "the guest did not power off within 30 s of shutdown".into(),
                    &self.booted.dir,
                    &[],
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(r.exit_code)
    }

    /// A failure report for an instance that died after it was ready.
    pub fn crashed(&self, status: std::process::ExitStatus) -> PropelError {
        match boot_failure(format!("firecracker exited ({status})"), &self.booted.dir, &[]) {
            PropelError::BootFailed { message, log_tail } => PropelError::GuestCrashed { message, log_tail },
            other => other,
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.forwarder.take();
        if let Some(cg) = self.cgroup.take() {
            let _ = cg.destroy(Duration::from_secs(2));
        }
        let mgr = SlotManager {
            net: self.net,
            runner: &RealRunner,
        };
        mgr.release(&self.slot);
        mgr.teardown(&self.slot);
        if !self.keep_dir {
            let _ = std::fs::remove_dir_all(&self.booted.dir);
        }
        self.spawner.take();
    }
}

/// The guest's control channel, retried until its listener exists (it comes up a second or so
/// after `InstanceStart`).
fn connect_control(dir: &Path, pid: u32, deadline: Instant) -> crate::Result<(Control, HelloResult)> {
    let uds = dir.join(config::VSOCK_UDS);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match Control::connect(
            &uds,
            left.min(Duration::from_secs(10)).max(Duration::from_millis(100)),
        ) {
            Ok(c) => return Ok(c),
            Err(e) => {
                if !running(pid) {
                    return Err(boot_failure(
                        "firecracker exited before the guest answered".into(),
                        dir,
                        &[],
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(boot_failure(
                        format!("the guest's control channel never answered: {e}"),
                        dir,
                        &[],
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// The readiness poll: Paper's log through `logs`, `health` once a second, and in run mode a
/// real SLP every 50 ms.
struct ReadyWait {
    mode: GuestMode,
    direct: SocketAddr,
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
            offset: 0,
            tail: VecDeque::new(),
            done_at: None,
            done_secs: None,
            slp_at: None,
            slp: None,
        }
    }

    fn tail_vec(&self) -> Vec<String> {
        self.tail.iter().cloned().collect()
    }

    fn ready(&self) -> bool {
        self.done_at.is_some() && (self.mode == GuestMode::Bake || self.slp_at.is_some())
    }

    fn run(
        &mut self,
        c: &mut Control,
        dir: &Path,
        pid: u32,
        t_start: Instant,
        deadline: Instant,
    ) -> crate::Result<()> {
        let mut last_health = Instant::now() - HEALTH_EVERY;
        loop {
            if !running(pid) {
                return Err(boot_failure(
                    "firecracker exited during boot".into(),
                    dir,
                    &self.tail_vec(),
                ));
            }
            loop {
                let r = c.logs(self.offset, 128 << 10, Duration::from_secs(5))?;
                for l in &r.lines {
                    if self.done_at.is_none()
                        && let Some(s) = done_secs(&l.text)
                    {
                        self.done_at = Some(t_start.elapsed());
                        self.done_secs = Some(s);
                    }
                    if self.tail.len() == TAIL_LINES {
                        self.tail.pop_front();
                    }
                    self.tail.push_back(l.text.clone());
                }
                let more = r.next > self.offset && !r.lines.is_empty();
                self.offset = r.next;
                if !more {
                    break;
                }
            }
            if self.mode == GuestMode::Run
                && self.slp_at.is_none()
                && let Ok(s) = slp::ping(self.direct, SLP_TIMEOUT)
            {
                self.slp_at = Some(t_start.elapsed());
                self.slp = Some(s);
            }
            if self.ready() {
                return Ok(());
            }
            if last_health.elapsed() >= HEALTH_EVERY {
                last_health = Instant::now();
                let h: HealthResult = c.call(Op::Health, Duration::from_secs(5))?;
                if h.java.state == JavaState::Exited {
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
                let what = match (self.done_at, self.slp_at) {
                    (None, _) => "no `Done (` line",
                    (Some(_), _) => "no SLP answer on the direct address",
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

    /// The boot guard tears the slot down on failure only: a committed boot keeps it (the
    /// regression was a ready VM losing its netns the moment `boot` returned). Real `ip`
    /// commands, so it runs where `PROPEL_IT_NET=1` (privileged CI and containers).
    #[test]
    fn a_committed_boot_keeps_its_slot_and_a_failed_one_releases_it() {
        if std::env::var_os("PROPEL_IT_NET").is_none() {
            return;
        }
        let net = SlotNet::default();
        let slot = net.slot(251).unwrap();
        let mgr = SlotManager {
            net,
            runner: &RealRunner,
        };
        let guard = |committed| Building {
            committed,
            spawner: None,
            child: None,
            forwarder: None,
            cgroup: None,
            slot,
            net,
        };
        mgr.ensure(&slot).unwrap();
        let mut b = guard(false);
        b.commit();
        drop(b);
        assert!(slot.exists(), "a committed boot's slot survives the guard");
        drop(guard(false));
        assert!(!slot.exists(), "a failed boot's slot is torn down");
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
}
