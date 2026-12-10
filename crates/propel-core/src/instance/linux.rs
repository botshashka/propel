//! Instances on Linux (root + KVM): the holder process that restores and keeps a VM, the
//! capacity admission it runs first, and `kill`'s cleanup.
//!
//! The restore, in order: slot (the first one free with its host ports, or the one asked for)
//! and its forwarder bound and holding (`starting`) → netns + egress → capacity admission →
//! cgroup → UFFD handler (uffd-4k) →
//! `fc-spawner` forks Firecracker → `PUT /snapshot/load` with `resume_vm: true` → two-phase STEP
//! over vsock with host entropy → SLP polled every millisecond on the direct address → forwarder
//! live. Every step's resources live in one [`Held`] guard, so any failure — or the holder's end —
//! releases them in order.

use super::{
    HOLDER_LOCK, HOLDER_LOG, HolderReport, ID_PREFIX, Listed, RECORD, RESERVED, Record, Reservation,
    SPAWN_SPEC, SpawnSpec, anon_bytes, hugetlb_anon_pages, is_instance_id, load_body, lock_held,
    mem_available, mono_ns, outstanding, ram_admits,
};
use crate::boot::linux::{API_TIMEOUT, CGROUP_DESTROY_TIMEOUT, Held, check_alive, ports_in_use, running};
use crate::boot::{boot_failure, ms, retire_sockets, stop_requested};
use crate::fc::api::FcApi;
use crate::fc::cgroup::{self, InstanceCgroup};
use crate::fc::config;
use crate::fc::spawner::{SpawnSpec as FcSpawn, Spawner};
use crate::mc::slp;
use crate::net::forward::Forwarder;
use crate::net::slots::{MAX_SLOTS, SLOT_KIND, SLOT_LOCK_DIR, Slot, SlotLock, SlotManager, SlotNet};
use crate::pagesource::{MappedFile, PageSource};
use crate::setup::RealRunner;
use crate::store::{hot_lock_path, instances_dir};
use crate::uffd::linux::UffdServer;
use crate::{PropelError, Result};
use propel_proto::api::{
    ClockInfo, Instance, InstancePort, InstanceState, MemoryBacking, PortProto, PortRole, Timings,
};
use std::cell::Cell;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `PUT /snapshot/load`: Firecracker maps the memory and loads device state (tens of ms).
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// The clock step's whole exchange (connect included).
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// The readiness poll: one SLP attempt per millisecond, each connect given up quickly.
const SLP_POLL: Duration = Duration::from_millis(1);
const SLP_CONNECT: Duration = Duration::from_millis(20);
const SLP_TIMEOUT: Duration = Duration::from_millis(500);
/// How often a ready holder checks its VM and its stop flag.
const MONITOR: Duration = Duration::from_millis(50);
/// How often a ready holder refreshes the UFFD counters in its record.
const STATS_EVERY: Duration = Duration::from_secs(1);
/// `kill`: SIGTERM, then this long for the holder to release everything, then SIGKILL.
pub const KILL_GRACE: Duration = Duration::from_secs(10);
const KILL_REAP: Duration = Duration::from_secs(5);
/// `kill` of a holder that hasn't written its first record yet waits this long for it.
const RECORD_WAIT: Duration = Duration::from_secs(2);

// ---- capacity ---------------------------------------------------------------------------------

/// What a live instance's Firecracker has consumed of its reservation so far: copy-on-write
/// hugepages, or anonymous bytes. 0 when unknown (no pid yet, or `/proc` unreadable), which only
/// ever over-reserves.
pub fn consumed(r: &Reservation) -> u64 {
    match *r {
        Reservation::Hugepages { fc_pid: Some(p), .. } => {
            std::fs::read_to_string(format!("/proc/{p}/numa_maps"))
                .map(|s| hugetlb_anon_pages(&s))
                .unwrap_or(0)
        }
        Reservation::Ram { fc_pid: Some(p), .. } => {
            std::fs::read_to_string(format!("/proc/{p}/smaps_rollup"))
                .map(|s| anon_bytes(&s))
                .unwrap_or(0)
        }
        _ => 0,
    }
}

/// The reservations of every live instance under `root` but `except`.
pub fn live_reservations(root: &Path, except: Option<&str>) -> Vec<Reservation> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| is_instance_id(n) && Some(n) != except)
        })
        .map(|e| e.path())
        .filter(|d| lock_held(d))
        .filter_map(|d| serde_json::from_slice(&std::fs::read(d.join(RESERVED)).ok()?).ok())
        .collect()
}

/// `(hugepages, ram bytes)` live instances under `root` (but `except`) were promised and haven't
/// consumed.
pub fn outstanding_here(root: &Path, except: Option<&str>) -> (u64, u64) {
    outstanding(&live_reservations(root, except), &consumed)
}

/// An admitted instance's reservation (`reserved.json`). Dropping it removes the record and
/// hands grown hugepages nothing else needs back to the kernel.
#[derive(Debug)]
pub struct Admission {
    dir: PathBuf,
    run_dir: PathBuf,
    res: Reservation,
}

impl Admission {
    /// Records Firecracker's pid, so others read what it has consumed.
    pub fn set_pid(&mut self, pid: u32) {
        self.res = self.res.with_pid(pid);
        let _ = crate::fsx::write_json(&self.dir.join(RESERVED), &self.res, 0o644);
    }

    pub fn reservation(&self) -> Reservation {
        self.res
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join(RESERVED));
        if let Reservation::Hugepages { pages, .. } = self.res {
            release_pool(&self.run_dir, pages);
        }
    }
}

fn hot_lock(run_dir: &Path) -> Result<File> {
    crate::snapshots::hot::linux::lock_blocking(&hot_lock_path(run_dir))
}

/// Hands back grown hugepages that neither a hot file nor a live instance's promise needs,
/// beyond `linger` pages: the departing instance's own worth stays usable for the next spawn,
/// because growing the pool is the slowest part of a hugetlb-2m spawn (~250 ms for 2 GiB on GHA).
/// So at most one instance's worth idles after the last kill (the daemon keeps its whole pool
/// until it stops); a build's cold boot and `snapshots rm` / `prune` shrink it.
pub fn release_pool(run_dir: &Path, linger: u64) {
    if let Ok(_l) = hot_lock(run_dir) {
        let (promised, _) = outstanding_here(&instances_dir(run_dir), None);
        crate::hugepool::Pool::host(run_dir).release(promised + linger);
    }
}

/// Admits instance `id` (directory `dir`) under the host-wide hot-tier lock: its worst case on
/// top of every live instance's unconsumed promise must fit — the 2 MiB pool is grown for it,
/// RAM is checked against `MemAvailable` — else `capacity_exhausted`.
pub fn admit(run_dir: &Path, dir: &Path, id: &str, res: Reservation) -> Result<Admission> {
    let _l = hot_lock(run_dir)?;
    let root = instances_dir(run_dir);
    match res {
        Reservation::Hugepages { pages: need, .. } => {
            // Live instances' share, as last read by the pool (for the refusal's message).
            let held = Cell::new(0);
            crate::hugepool::Pool::host(run_dir)
                .ensure_usable(
                    || {
                        held.set(outstanding_here(&root, Some(id)).0);
                        need + held.get()
                    },
                    crate::backing::POOL_SLACK_PAGES,
                )
            .map_err(|e| match e {
                PropelError::CapacityExhausted {
                    need: n,
                    available,
                    retry_after_s,
                    resource,
                    } => PropelError::CapacityExhausted {
                        resource: format!(
                            "{resource}; this instance's worst case is {need} pages and live instances hold {} more",
                            held.get()
                        ),
                        need: n,
                        available,
                        retry_after_s,
                    },
                    other => other,
                })?;
        }
        Reservation::Ram { bytes: need, .. } => {
            let (_, bytes) = outstanding_here(&root, Some(id));
            let meminfo = std::fs::read_to_string("/proc/meminfo")
                .map_err(|e| PropelError::io("read", Path::new("/proc/meminfo"), e))?;
            let avail = mem_available(&meminfo)
                .ok_or_else(|| PropelError::Internal("/proc/meminfo has no MemAvailable".into()))?;
            ram_admits(avail, bytes, need)?;
        }
    }
    crate::fsx::write_json(&dir.join(RESERVED), &res, 0o644)?;
    Ok(Admission {
        dir: dir.to_path_buf(),
        run_dir: run_dir.to_path_buf(),
        res,
    })
}

// ---- spawn (the parent side) ------------------------------------------------------------------

/// A holder started by [`launch`], not yet reported.
#[derive(Debug)]
pub struct Launched {
    pub id: String,
    pub dir: PathBuf,
    pub run_dir: PathBuf,
    child: Child,
    stdout: ChildStdout,
}

/// Starts the holder for `spec`: writes `spawn.json` into a new instance directory under `root`,
/// takes `holder.lock` and hands it to `exe debug hold <dir>` in a new session (so a terminal's
/// signals and the CLI's exit leave it alone).
pub fn launch(exe: &Path, root: &Path, spec: &SpawnSpec) -> Result<Launched> {
    let dir = root.join(&spec.id);
    std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
    // Until the holder runs, a failure leaves nothing behind.
    let unstarted = crate::fsx::RemoveOnDrop::new(&dir);
    // Locked before anything else is in it, so the directory is never seen unheld with a spec.
    let lock = crate::fsx::lock_file(&dir.join(HOLDER_LOCK), true)?.expect("a blocking lock is always taken");
    crate::fsx::write_json(&dir.join(SPAWN_SPEC), spec, 0o600)?;
    let log_path = dir.join(HOLDER_LOG);
    let log = File::create(&log_path).map_err(|e| PropelError::io("create", &log_path, e))?;
    let fd = lock.as_raw_fd();
    let mut cmd = Command::new(exe);
    cmd.args(["debug", "hold", "--lock-fd", &fd.to_string()])
        .arg(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 || libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| PropelError::Internal(format!("start the instance holder: {e}")))?;
    // The holder now shares the lock; ours closes here.
    drop(lock);
    unstarted.disarm();
    let stdout = child.stdout.take().expect("piped");
    Ok(Launched {
        id: spec.id.clone(),
        dir,
        run_dir: spec.run_dir.clone(),
        child,
        stdout,
    })
}

impl Launched {
    /// The holder's report: the instance once restored (and ready, unless `--wait none`), or its
    /// error. A holder that dies without reporting is cleaned up after.
    pub fn wait(mut self) -> Result<Instance> {
        let mut line = String::new();
        let _ = BufReader::new(&mut self.stdout).read_line(&mut line);
        match serde_json::from_str::<HolderReport>(line.trim()) {
            Ok(HolderReport::Error(e)) => {
                // It released everything before reporting and exits now: reap it.
                let _ = self.child.wait();
                Err(PropelError::Reported(e))
            }
            Ok(r) => r.into_result(),
            Err(_) => {
                let status = self.child.wait().ok();
                let log = crate::boot::tail(&self.dir.join(HOLDER_LOG), 20);
                cleanup(&self.dir, &self.run_dir);
                Err(PropelError::Internal(format!(
                    "the instance holder exited ({}) without a report{}",
                    status.map_or_else(|| "?".to_owned(), |s| s.to_string()),
                    if log.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", log.join(" | "))
                    }
                )))
            }
        }
    }
}

// ---- the holder -------------------------------------------------------------------------------

/// A restored VM and everything it holds.
#[derive(Debug)]
struct Live {
    held: Held,
    record: Record,
    pid: u32,
    direct: SocketAddr,
    t_load: Instant,
    t_stepped: Instant,
    targets: Vec<Option<SocketAddr>>,
}

fn now_rfc3339() -> String {
    jiff::Timestamp::now().to_string()
}

/// A boot-style failure (with the logs' tails) relabelled for an instance by `as_kind`;
/// `infra_kvm_entry_failed` and every other code stay as they are.
fn relabel(e: PropelError, as_kind: fn(String, Vec<String>) -> PropelError) -> PropelError {
    match e {
        PropelError::BootFailed { message, log_tail } => as_kind(message, log_tail),
        other => other,
    }
}

fn restore_failed(message: String, log_tail: Vec<String>) -> PropelError {
    PropelError::RestoreFailed { message, log_tail }
}

fn guest_crashed(message: String, log_tail: Vec<String>) -> PropelError {
    PropelError::GuestCrashed { message, log_tail }
}

/// `boot_failure` (the logs' tails; `KVM_EXIT_FAIL_ENTRY` in `fc.log` is the retryable
/// `infra_kvm_entry_failed`) as `restore_failed`.
fn restore_failure(message: String, dir: &Path) -> PropelError {
    relabel(boot_failure(message, dir, &[]), restore_failed)
}

/// The first record: `starting`, nothing held yet.
fn initial_record(spec: &SpawnSpec) -> Record {
    Record {
        instance: Instance {
            id: spec.id.clone(),
            name: spec.name.clone(),
            snapshot: spec.snapshot.clone(),
            state: InstanceState::Starting,
            slot: None,
            memory_backing: spec.memory_backing,
            ports: Vec::new(),
            clock: None,
            timings_ms: Timings {
                warm: spec.warm_ms,
                ..Timings::default()
            },
            pid: None,
            created_at: now_rfc3339(),
            error: None,
            log_offset: spec.log_offset,
            uffd: None,
        },
        holder_pid: std::process::id(),
        snapshot_name: spec.snapshot_name.clone(),
        clock_offset_ms: spec.clock_offset_ms,
        inject_entropy: spec.inject_entropy,
    }
}

fn write_record(dir: &Path, r: &Record) {
    let _ = crate::fsx::write_json(&dir.join(RECORD), r, 0o644);
}

/// Locks slot `s` and binds its forwarder: a slot whose lock someone holds, or one of whose
/// host ports something else listens on, is `in_use` (kind `slot`).
fn claim_slot(s: Slot) -> Result<(SlotLock, Forwarder)> {
    let l = s.lock(Path::new(SLOT_LOCK_DIR))?;
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &s.host_ports()).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            ports_in_use(&s, &e)
        } else {
            PropelError::Internal(format!("forwarder: {e}"))
        }
    })?;
    Ok((l, f))
}

/// The slot to restore in, locked and its forwarder bound: `want`, or the first one free —
/// skipping slots in use either way, as a build's boot does.
fn take_slot(net: SlotNet, want: Option<u16>) -> Result<(Slot, SlotLock, Forwarder)> {
    if let Some(n) = want {
        let s = net.slot(n).map_err(PropelError::InvalidArgument)?;
        let (l, f) = claim_slot(s)?;
        return Ok((s, l, f));
    }
    for n in 0..MAX_SLOTS {
        let s = net.slot(n).map_err(PropelError::InvalidArgument)?;
        match claim_slot(s) {
            Ok((l, f)) => return Ok((s, l, f)),
            Err(PropelError::InUse { kind, .. }) if kind == SLOT_KIND => {}
            Err(e) => return Err(e),
        }
    }
    Err(PropelError::CapacityExhausted {
        resource: "network slots".into(),
        need: 1,
        available: 0,
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    })
}

/// Fails once the VM died (checked first: its exit explains a handler that lost its memory), its
/// UFFD handler stopped serving, or a stop was requested.
fn check_restoring(held: &Held, pid: u32, what: &str) -> Result<()> {
    check_alive(pid, &held.dir, what, &[]).map_err(|e| relabel(e, restore_failed))?;
    match held.uffd.as_ref().and_then(UffdServer::failed) {
        Some(why) => Err(restore_failure(
            format!("the UFFD handler failed {what}: {why}"),
            &held.dir,
        )),
        None => Ok(()),
    }
}

/// Restores `spec` up to the clock step; [`Live::await_ready`] finishes it.
fn restore(spec: &SpawnSpec, dir: &Path, record: Record) -> Result<Live> {
    let t0 = Instant::now();
    let timeout = Duration::from_millis(spec.timeout_ms);
    let net = SlotNet::default();
    let (slot, lock, forwarder) = take_slot(net, spec.slot)?;
    // Clients wait (not refused) until the guest answers an SLP.
    forwarder.starting(Instant::now() + API_TIMEOUT + LOAD_TIMEOUT + timeout);
    let fc_log = dir.join(config::FC_LOG);
    File::create(&fc_log).map_err(|e| PropelError::io("create", &fc_log, e))?;
    let serial_path = dir.join(config::SERIAL_LOG);
    let serial = File::create(&serial_path).map_err(|e| PropelError::io("create", &serial_path, e))?;
    let mut held = Held::new(slot, dir.to_path_buf(), lock);
    held.forwarder = Some(forwarder);
    let mut record = record;
    record.instance.slot = Some(u32::from(slot.n));
    write_record(dir, &record);

    let mgr = SlotManager {
        net,
        runner: &RealRunner,
    };
    mgr.ensure(&slot)?;
    mgr.set_egress(&slot, spec.egress)?;
    held.admission = Some(admit(
        &spec.run_dir,
        dir,
        &spec.id,
        Reservation::for_backing(spec.memory_backing, spec.mem_mib),
    )?);
    if spec.cgroup {
        held.cgroup = InstanceCgroup::create(Path::new(cgroup::CGROUP_ROOT), &spec.id).ok();
    }
    if spec.memory_backing == MemoryBacking::Uffd4k {
        let source: Arc<dyn PageSource> = Arc::new(MappedFile::open(&spec.hot)?);
        held.uffd = Some(UffdServer::start(
            &dir.join(crate::uffd::SOCKET),
            source,
            API_TIMEOUT + LOAD_TIMEOUT,
        )?);
    }
    let admit_ms = ms(t0.elapsed());

    let spawner = Spawner::start().map_err(|e| PropelError::Internal(format!("fc-spawner: {e}")))?;
    let child = spawner
        .spawn(FcSpawn {
            exe: spec.firecracker.clone(),
            args: config::args(),
            cwd: dir.to_path_buf(),
            netns: Some(slot.netns_path()),
            cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
            output: Some(serial),
        })
        .map_err(|e| PropelError::Internal(format!("spawn firecracker: {e}")))?;
    held.spawner = Some(spawner);
    let pid = child.id();
    held.child = Some(child);
    if let Some(a) = held.admission.as_mut() {
        a.set_pid(pid);
    }
    record.instance.pid = Some(pid);
    write_record(dir, &record);

    let api = FcApi::new(&dir.join(config::API_SOCK), API_TIMEOUT);
    let spawn = api
        .wait_listening(API_TIMEOUT, || running(pid))
        .map_err(|m| restore_failure(m, dir))?;

    let t_load = Instant::now();
    FcApi::new(&dir.join(config::API_SOCK), LOAD_TIMEOUT)
        .put(
            "/snapshot/load",
            &load_body(&spec.vmstate, spec.memory_backing, &spec.hot),
        )
        .map_err(|e| restore_failure(e.to_string(), dir))?;
    let load = t_load.elapsed();
    check_restoring(&held, pid, "during the snapshot load")?;

    let t_step = Instant::now();
    let step = crate::vsock::step_clock(
        &dir.join(config::VSOCK_UDS),
        spec.clock_offset_ms.saturating_mul(1_000_000),
        spec.inject_entropy,
        STEP_TIMEOUT,
    )
    .map_err(|e| {
        // A dead VM explains a failed step better than the step's own error. Firecracker
        // closes the vsock as it exits, before it is reaped: `fc.log` may already name a
        // KVM_EXIT_FAIL_ENTRY (retryable) while its pid still runs.
        check_restoring(&held, pid, "during the clock step")
            .err()
            .unwrap_or_else(|| match restore_failure(e.to_string(), dir) {
                k @ PropelError::InfraKvmEntryFailed { .. } => k,
                _ => e,
            })
    })?;
    let t_stepped = Instant::now();

    let (direct, _) = slot.game();
    let ports: Vec<InstancePort> = spec
        .ports
        .iter()
        .zip(0u16..)
        .map(|(&g, i)| InstancePort {
            guest: g,
            proto: PortProto::Tcp,
            role: (i == 0).then_some(PortRole::Game),
            host: Some(format!("127.0.0.1:{}", slot.host_port(i))),
            direct: Some(slot.direct(g).to_string()),
        })
        .collect();
    let targets = spec
        .ports
        .iter()
        .map(|&g| Some(SocketAddr::from(slot.direct(g))))
        .collect();
    record.instance.ports = ports;
    record.instance.clock = Some(ClockInfo {
        offset_ms: spec.clock_offset_ms,
        target_ns: step.target_ns,
        guest_wall_delta_ms: step.guest_wall_delta_ns / 1_000_000,
        steps: step.steps,
        rng_injected: step.rng_injected,
        first_delta_ms: Some(step.first_delta_ns as f64 / 1e6),
        ur0: Some(hex::encode(step.first.ur0)),
    });
    let t = &mut record.instance.timings_ms;
    t.admit = Some(admit_ms);
    t.vmm_spawn = Some(ms(spawn));
    t.load = Some(ms(load));
    t.step = Some(ms(t_stepped - t_step));
    write_record(dir, &record);
    Ok(Live {
        held,
        record,
        pid,
        direct: direct.into(),
        t_load,
        t_stepped,
        targets,
    })
}

impl Live {
    /// Polls SLP on the direct address every millisecond until Paper answers, then opens the
    /// forwarder: `ready`.
    fn await_ready(&mut self, spec: &SpawnSpec) -> Result<()> {
        let deadline = self.t_stepped + Duration::from_millis(spec.timeout_ms);
        loop {
            check_restoring(&self.held, self.pid, "before the server answered")?;
            if slp::ping_with(self.direct, SLP_CONNECT, SLP_TIMEOUT).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(restore_failure(
                    format!(
                        "no SLP answer on {} within {} ms of the clock step",
                        self.direct, spec.timeout_ms
                    ),
                    &self.held.dir,
                ));
            }
            std::thread::sleep(SLP_POLL);
        }
        let now = Instant::now();
        if let Some(f) = &self.held.forwarder {
            f.live(self.targets.clone());
        }
        let t = &mut self.record.instance.timings_ms;
        t.slp = Some(ms(now - self.t_stepped));
        t.load_to_slp = Some(ms(now - self.t_load));
        t.api_to_ready = Some((mono_ns() - spec.started_mono_ns) as f64 / 1e6);
        self.record.instance.state = InstanceState::Ready;
        self.refresh_stats();
        write_record(&self.held.dir, &self.record);
        Ok(())
    }

    fn refresh_stats(&mut self) -> bool {
        let Some(u) = &self.held.uffd else {
            return false;
        };
        if self
            .record
            .instance
            .uffd
            .as_ref()
            .is_some_and(|s| s.demand_faults == u.demand_faults())
        {
            return false;
        }
        let s = Some(u.stats());
        let changed = s != self.record.instance.uffd;
        self.record.instance.uffd = s;
        changed
    }

    /// Holds the VM until a stop (`kill`) or its end. A crash is recorded (`crashed`, with the
    /// logs' tails) and the directory kept for `ls`; a stop removes it.
    fn hold(mut self) -> Result<()> {
        let mut last_stats = Instant::now();
        loop {
            if stop_requested() {
                self.record.instance.state = InstanceState::Killing;
                write_record(&self.held.dir, &self.record);
                if let Some(f) = &self.held.forwarder {
                    f.idle();
                }
                let dir = self.held.dir.clone();
                drop(self.held);
                let _ = std::fs::remove_dir_all(&dir);
                return Ok(());
            }
            let exited = self.held.child.as_mut().and_then(|c| c.try_wait().ok().flatten());
            let uffd_failed = self.held.uffd.as_ref().and_then(UffdServer::failed);
            if exited.is_some() || uffd_failed.is_some() {
                let why = match (exited, uffd_failed) {
                    (Some(st), _) => format!("firecracker exited ({st})"),
                    (None, Some(e)) => format!("the UFFD handler failed: {e}"),
                    (None, None) => unreachable!(),
                };
                let e = relabel(boot_failure(why, &self.held.dir, &[]), guest_crashed);
                self.refresh_stats();
                self.record.instance.state = InstanceState::Crashed;
                self.record.instance.error = Some(e.to_object());
                if let Some(f) = &self.held.forwarder {
                    f.idle();
                }
                write_record(&self.held.dir, &self.record);
                drop(self.held);
                return Err(e);
            }
            if last_stats.elapsed() >= STATS_EVERY {
                last_stats = Instant::now();
                if self.refresh_stats() {
                    write_record(&self.held.dir, &self.record);
                }
            }
            std::thread::sleep(MONITOR);
        }
    }
}

/// Writes the holder's one-line report and points stdout at `/dev/null` (the parent stops
/// reading after one line, and may be gone).
fn report(r: &HolderReport) {
    let mut out = std::io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, r);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
    drop(out);
    if let Ok(null) = File::options().write(true).open("/dev/null") {
        // SAFETY: dup2 onto our own stdout.
        unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) };
    }
}

/// The holder's lock: inherited from `launch` as `lock_fd`, else taken here (a holder started by
/// hand). Close-on-exec, so Firecracker never inherits it.
fn holder_lock(dir: &Path, lock_fd: Option<i32>) -> Result<File> {
    if let Some(fd) = lock_fd {
        // SAFETY: `launch` passed us this open fd; it is ours from here on.
        let f = unsafe { File::from_raw_fd(fd) };
        // SAFETY: plain fcntl/flock on our fd. Re-locking an fd we hold is a no-op.
        let ok = unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0
                && libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0
        };
        if !ok {
            return Err(PropelError::io(
                "lock",
                &dir.join(HOLDER_LOCK),
                std::io::Error::last_os_error(),
            ));
        }
        return Ok(f);
    }
    crate::fsx::lock_file(&dir.join(HOLDER_LOCK), false)?.ok_or_else(|| PropelError::InUse {
        kind: "instance".into(),
        id: dir.display().to_string(),
        dependents: vec!["another holder".into()],
    })
}

/// `propel debug hold <dir>`: restores the instance `dir/spawn.json` describes, reports it on
/// stdout (one JSON line, [`HolderReport`]) and holds it until SIGTERM (`Ok`) or its end (the
/// crash, recorded in `state.json` with the directory kept for `ls`).
pub fn run_holder(dir: &Path, lock_fd: Option<i32>) -> Result<()> {
    crate::boot::install_stop_signals();
    // SAFETY: ignoring SIGHUP (the holder has no terminal) and SIGPIPE (a `propel spawn` gone
    // before reading the report must not kill the holder mid-instance: the write just fails).
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let fail = |e: PropelError| {
        report(&HolderReport::Error(e.to_object()));
        Err(e)
    };
    let _lock = match holder_lock(dir, lock_fd) {
        Ok(l) => l,
        Err(e) => return fail(e),
    };
    let spec: SpawnSpec = match std::fs::read(dir.join(SPAWN_SPEC))
        .map_err(|e| PropelError::io("read", &dir.join(SPAWN_SPEC), e))
        .and_then(|b| serde_json::from_slice(&b).map_err(PropelError::internal))
    {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let record = initial_record(&spec);
    write_record(dir, &record);
    let restored = restore(&spec, dir, record).and_then(|mut live| {
        if spec.wait_ready {
            live.await_ready(&spec)?;
        }
        Ok(live)
    });
    let mut live = match restored {
        Ok(l) => l,
        Err(e) => {
            let _ = std::fs::remove_dir_all(dir);
            return fail(e);
        }
    };
    report(&HolderReport::Ok(Box::new(live.record.instance.clone())));
    if !spec.wait_ready
        && let Err(e) = live.await_ready(&spec)
    {
        live.record.instance.state = InstanceState::Failed;
        live.record.instance.error = Some(e.to_object());
        write_record(dir, &live.record);
        drop(live.held);
        return Err(e);
    }
    live.hold()
}

// ---- kill -------------------------------------------------------------------------------------

/// What `kill` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Killed {
    /// The holder released everything on SIGTERM.
    Clean,
    /// The holder didn't stop in time: SIGKILLed, then cleaned up after.
    Forced,
    /// Nothing ran any more (a crashed or failed instance): its leftovers were removed.
    Leftover,
}

/// Whether `pid` is the holder of `dir` (its command line names it), not a recycled pid.
fn is_holder_of(pid: u32, dir: &Path) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| {
        let args: Vec<&[u8]> = c.split(|b| *b == 0).collect();
        args.contains(&b"hold".as_slice()) && args.contains(&dir.as_os_str().as_encoded_bytes())
    })
}

fn wait_released(dir: &Path, within: Duration) -> bool {
    let t = Instant::now();
    while lock_held(dir) {
        if t.elapsed() >= within {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Whether `pid` is a Firecracker running in `dir` (its cwd), not a recycled pid — possibly
/// another instance's Firecracker.
fn is_firecracker_of(pid: u32, dir: &Path) -> bool {
    running(pid)
        && std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "firecracker")
        && std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == dir)
}

/// Removes what a holder that ended without cleaning up left: its slot (when nobody took it
/// since), cgroup, Firecracker (PDEATHSIG normally got it), reservation and directory.
pub fn cleanup(dir: &Path, run_dir: &Path) {
    let record = super::read_record(dir);
    if let Some(r) = &record {
        if let Some(pid) = r.instance.pid
            && is_firecracker_of(pid, dir)
        {
            // SAFETY: SIGKILL to the instance's own Firecracker.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        let net = SlotNet::default();
        if let Some(slot) = r.instance.slot.and_then(|n| net.slot(n as u16).ok())
            && let Ok(_l) = slot.lock(Path::new(SLOT_LOCK_DIR))
        {
            SlotManager {
                net,
                runner: &RealRunner,
            }
            .teardown(&slot);
        }
    }
    if let Some(id) = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| n.starts_with(ID_PREFIX))
    {
        let cg = InstanceCgroup::of(Path::new(cgroup::CGROUP_ROOT), id);
        if cg.path.is_dir() {
            let _ = cg.destroy(CGROUP_DESTROY_TIMEOUT);
        }
    }
    retire_sockets(dir);
    let reserved = dir.join(RESERVED);
    let hugepages = std::fs::read(&reserved)
        .ok()
        .and_then(|b| serde_json::from_slice::<Reservation>(&b).ok())
        .and_then(|r| match r {
            Reservation::Hugepages { pages, .. } => Some(pages),
            Reservation::Ram { .. } => None,
        });
    let _ = std::fs::remove_dir_all(dir);
    if let Some(pages) = hugepages {
        release_pool(run_dir, pages);
    }
}

/// Stops instance `l` and releases everything it holds: SIGTERM to its holder, which releases in
/// order; after `grace`, SIGKILL (Firecracker dies with the holder's spawner thread) and
/// [`cleanup`].
pub fn kill(l: &Listed, run_dir: &Path, grace: Duration) -> Result<Killed> {
    if !l.live || !l.dir.exists() {
        cleanup(&l.dir, run_dir);
        return Ok(Killed::Leftover);
    }
    // A holder that just started writes its first record within milliseconds.
    let t = Instant::now();
    let mut record = l.record.clone();
    while record.is_none() && t.elapsed() < RECORD_WAIT && lock_held(&l.dir) {
        std::thread::sleep(Duration::from_millis(10));
        record = super::read_record(&l.dir);
    }
    if record.is_none() && !lock_held(&l.dir) {
        cleanup(&l.dir, run_dir);
        return Ok(Killed::Leftover);
    }
    let pid = record
        .as_ref()
        .map(|r| r.holder_pid)
        .filter(|&p| is_holder_of(p, &l.dir));
    let Some(pid) = pid else {
        return Err(PropelError::Internal(format!(
            "instance {}: its holder is running but its pid is unknown",
            l.id
        )));
    };
    // SAFETY: signals to the verified holder.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    if wait_released(&l.dir, grace) {
        if l.dir.exists() {
            cleanup(&l.dir, run_dir);
        }
        return Ok(Killed::Clean);
    }
    // SAFETY: as above.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_released(&l.dir, KILL_REAP);
    cleanup(&l.dir, run_dir);
    Ok(Killed::Forced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_count_only_live_instances_but_the_one_asking() {
        let root = tempfile::tempdir().unwrap();
        let mk = |id: &str, r: Reservation, live: bool| {
            let d = root.path().join(id);
            std::fs::create_dir_all(&d).unwrap();
            crate::fsx::write_json(&d.join(RESERVED), &r, 0o644).unwrap();
            live.then(|| {
                crate::fsx::lock_file(&d.join(HOLDER_LOCK), false)
                    .unwrap()
                    .unwrap()
            })
        };
        let a = "ins_01JAAAAAAAAAAAAAAAAAAAAAAA";
        let b = "ins_01JBBBBBBBBBBBBBBBBBBBBBBB";
        let c = "ins_01JCCCCCCCCCCCCCCCCCCCCCCC";
        let _la = mk(
            a,
            Reservation::Hugepages {
                pages: 1024,
                fc_pid: None,
            },
            true,
        );
        let _lb = mk(
            b,
            Reservation::Ram {
                bytes: 1 << 30,
                fc_pid: None,
            },
            true,
        );
        let _lc = mk(
            c,
            Reservation::Hugepages {
                pages: 7,
                fc_pid: None,
            },
            false,
        );
        std::fs::create_dir_all(root.path().join("not-an-instance")).unwrap();
        assert_eq!(outstanding_here(root.path(), None), (1024, 1 << 30));
        assert_eq!(outstanding_here(root.path(), Some(a)), (0, 1 << 30));
        assert_eq!(outstanding_here(&root.path().join("missing"), None), (0, 0));
        // Our own process stands in for Firecracker: its numa_maps has no hugetlb pages.
        let me = std::process::id();
        assert_eq!(
            consumed(&Reservation::Hugepages {
                pages: 4,
                fc_pid: Some(me)
            }),
            0
        );
        assert!(
            consumed(&Reservation::Ram {
                bytes: 4,
                fc_pid: Some(me)
            }) > 0
        );
        assert_eq!(
            consumed(&Reservation::Ram {
                bytes: 4,
                fc_pid: Some(u32::MAX)
            }),
            0
        );
    }

    #[test]
    fn only_the_holders_own_command_line_is_signalled() {
        let d = tempfile::tempdir().unwrap();
        assert!(!is_holder_of(std::process::id(), d.path()));
        // `sh -c 'sleep 30; :' hold <dir>`: the trailing `:` keeps sh from exec'ing sleep.
        let mut c = Command::new("sh")
            .args(["-c", "sleep 30; :", "hold"])
            .arg(d.path())
            .spawn()
            .unwrap();
        let t = Instant::now();
        while !is_holder_of(c.id(), d.path()) {
            assert!(t.elapsed() < Duration::from_secs(5), "the cmdline names the dir");
            std::thread::sleep(Duration::from_millis(5));
        }
        let other = tempfile::tempdir().unwrap();
        assert!(!is_holder_of(c.id(), other.path()), "another instance's dir");
        let _ = c.kill();
        let _ = c.wait();
        assert!(!is_holder_of(u32::MAX, d.path()));
    }

    /// A stand-in holder: a script `launch` starts as `<exe> debug hold --lock-fd N <dir>`.
    fn fake_holder(d: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let exe = d.join("holder.sh");
        std::fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        exe
    }

    fn spec(id: &str, run: &Path) -> SpawnSpec {
        SpawnSpec {
            id: id.into(),
            name: None,
            snapshot: "snp_X".into(),
            snapshot_name: None,
            firecracker: "/fc".into(),
            vmstate: "/v".into(),
            hot: "/h".into(),
            memory_backing: MemoryBacking::Uffd4k,
            mem_mib: 1,
            ports: vec![25565],
            egress: propel_proto::guest::LaunchEgress::None,
            slot: None,
            clock_offset_ms: 0,
            inject_entropy: true,
            wait_ready: true,
            timeout_ms: 1,
            started_mono_ns: mono_ns(),
            warm_ms: None,
            log_offset: None,
            run_dir: run.to_path_buf(),
            cgroup: false,
        }
    }

    #[test]
    fn a_holder_that_cannot_start_leaves_nothing() {
        let run = tempfile::tempdir().unwrap();
        let root = run.path().join("instances");
        let id = "ins_01JAAAAAAAAAAAAAAAAAAAAAAA";
        let e = launch(Path::new("/nonexistent/propel"), &root, &spec(id, run.path())).unwrap_err();
        assert!(e.to_string().contains("instance holder"), "{e}");
        assert!(
            !root.join(id).exists(),
            "the directory went with the failed start"
        );
    }

    #[test]
    fn a_holders_report_is_its_result() {
        let run = tempfile::tempdir().unwrap();
        let root = run.path().join("instances");
        // An error report: passed on as reported (and the holder reaped).
        let exe = fake_holder(
            run.path(),
            r#"echo '{"error":{"code":"capacity_exhausted","message":"pool","retryable":true}}'"#,
        );
        let id = "ins_01JAAAAAAAAAAAAAAAAAAAAAAA";
        let l = launch(&exe, &root, &spec(id, run.path())).unwrap();
        assert!(
            root.join(id).join(SPAWN_SPEC).is_file(),
            "written before the holder starts"
        );
        let e = l.wait().unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted, "{e}");
        // No report at all: an internal error naming its log, and the directory cleaned up.
        let exe = fake_holder(run.path(), "echo oops >&2; exit 3");
        let id = "ins_01JBBBBBBBBBBBBBBBBBBBBBBB";
        let e = launch(&exe, &root, &spec(id, run.path()))
            .unwrap()
            .wait()
            .unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::Internal);
        assert!(
            e.to_string().contains("without a report") && e.to_string().contains("oops"),
            "{e}"
        );
        assert!(!root.join(id).exists());
    }

    #[test]
    fn only_an_instances_own_firecracker_is_killed_by_pid() {
        let d = tempfile::tempdir().unwrap();
        assert!(
            !is_firecracker_of(std::process::id(), d.path()),
            "not named firecracker"
        );
        assert!(!is_firecracker_of(u32::MAX, d.path()));
    }

    #[test]
    #[ignore = "needs root (slot locks under /run/propel)"]
    fn a_slot_in_use_either_way_is_skipped() {
        let net = SlotNet::default();
        let first = net.slot(0).unwrap();
        // Something else listens on slot 0's last host port (when slot 0 is free at all).
        let squat = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, *first.host_ports().last().unwrap()));
        let (s, _lock, _fwd) = take_slot(net, None).unwrap();
        if squat.is_ok() {
            assert_ne!(s.n, 0, "a slot with a taken port is skipped");
        }
        // Asked for by number, a slot this process holds is refused, never shared.
        match take_slot(net, Some(s.n)) {
            Err(PropelError::InUse { kind, .. }) => assert_eq!(kind, SLOT_KIND),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_dead_holders_leftovers_are_removed() {
        let run = tempfile::tempdir().unwrap();
        let dir = run.path().join("instances/ins_01JAAAAAAAAAAAAAAAAAAAAAAA");
        std::fs::create_dir_all(&dir).unwrap();
        crate::fsx::write_json(
            &dir.join(RESERVED),
            &Reservation::Ram {
                bytes: 1,
                fc_pid: None,
            },
            0o644,
        )
        .unwrap();
        std::fs::write(dir.join(config::VSOCK_UDS), "").unwrap();
        let listed = crate::instance::list_here(&run.path().join("instances"));
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].live);
        assert_eq!(
            kill(&listed[0], run.path(), Duration::ZERO).unwrap(),
            Killed::Leftover
        );
        assert!(!dir.exists());
    }
}
