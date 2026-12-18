//! `POST /v1/instances/{id}/checkpoint` on Linux ([`crate::checkpoint`] has the rules).
//!
//! The request's thread admits (under a priority [`super::Turn`], so what the old VM frees goes
//! to its successor alone) and allocates the staging file the dump goes to (a `huge=always`
//! tmpfs for a hugetlbfs hot tier), runs the guest's `prep` (GC) only when asked — before any
//! player is drained, never while they wait — reserves the slot, drains it
//! ([`super::handoff`]) and hands a [`Job`] to the instance's own thread, which owns the VM: it
//! holds new connections, waits until the server lists nobody, pauses, snapshots and kills it,
//! and reports the files. The request's thread then installs the hot tier, commits the
//! manifest, restores the successor into the reserved slot (taking over the hand-off) and
//! starts the forks; the disk tier is compressed only after them, so it never slows their
//! restores.
//!
//! Failure cleanup: refused before the pause, the VM is `ready` again and its gate live (held
//! reconnects spliced back into it); after it, the dropped [`super::handoff::Handoff`] and
//! [`super::Reserved`] idle the gate (no client hangs), and the staging files and an uncommitted
//! hot file are removed by their guards.

use super::{Inner, Knobs, guard, not_running, send_transfers};
use crate::checkpoint::{self as rules, Captured};
use crate::fsx::RemoveOnDrop;
use crate::instance::linux::{Live as Vm, check_room};
use crate::instance::{self, Reservation, SpawnSpec};
use crate::manifest::{FileDigest, HotKind};
use crate::snapshots::hot::{HotEnv, HotFile};
use crate::vm::{SnapshotFiles, StagingDir};
use crate::vsock::Control;
use crate::{PropelError, Result};
use propel_proto::api::{CheckpointRequest, CheckpointResponse, CheckpointTimings};
use propel_proto::control::{HealthResult, Op, PREP_TIMEOUT, PrepResult};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long the server gets to list nobody once its players were drained.
const PLAYERS_GONE: Duration = Duration::from_secs(5);
const PLAYERS_POLL: Duration = Duration::from_millis(20);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// Beyond the request's own timeout: how long its thread waits for the instance's report
/// (the snapshot of a large guest takes its time).
const CAPTURE_GRACE: Duration = Duration::from_secs(120);

/// A checkpoint handed to an instance's thread.
#[derive(Debug)]
pub(super) struct Job {
    staging: PathBuf,
    deadline: Instant,
    done: mpsc::Sender<std::result::Result<Capture, PropelError>>,
}

impl Job {
    /// Answers the request waiting for it; `false` when it gave up waiting (gone).
    pub(super) fn finish(self, r: std::result::Result<Capture, PropelError>) -> bool {
        self.done.send(r).is_ok()
    }
}

/// What the instance's thread captured.
#[derive(Debug)]
pub(super) struct Capture {
    files: SnapshotFiles,
    log_offset: Option<u64>,
    uptime_ms: Option<u64>,
    snapshot_ms: f64,
}

/// An instance's checkpoint slot: the job its thread takes as soon as it is offered. Its thread
/// closes it when it ends, so a job offered too late is refused at once (never left waiting
/// for a thread that will not take it).
#[derive(Debug, Clone, Default)]
pub(super) struct Slot(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<SlotState>,
    offered: Condvar,
}

#[derive(Debug, Default)]
struct SlotState {
    job: Option<Job>,
    closed: bool,
}

impl Slot {
    /// Hands `job` to the instance's thread; `Err` gives it back when that thread has ended.
    pub(super) fn offer(&self, job: Job) -> std::result::Result<(), Job> {
        let mut g = guard(&self.0.state);
        if g.closed {
            return Err(job);
        }
        g.job = Some(job);
        self.0.offered.notify_all();
        Ok(())
    }

    /// The thread's side: waits at most `tick` for a job; whether there is one.
    pub(super) fn wait(&self, tick: Duration) -> bool {
        let g = guard(&self.0.state);
        let waited = self.0.offered.wait_timeout_while(g, tick, |s| s.job.is_none());
        waited.unwrap_or_else(|p| p.into_inner()).0.job.is_some()
    }

    /// The waiting job, if any (the thread's side, or a request that gave up).
    pub(super) fn take(&self) -> Option<Job> {
        guard(&self.0.state).job.take()
    }

    /// Whether the instance's thread has ended.
    pub(super) fn closed(&self) -> bool {
        guard(&self.0.state).closed
    }

    /// The thread ends: a waiting job is dropped (its request sees its sender go) and later
    /// offers are refused.
    pub(super) fn close(&self) {
        let mut g = guard(&self.0.state);
        g.closed = true;
        g.job = None;
    }
}

/// A hot file not committed yet: removed (its pages handed back) when dropped armed.
struct HotGuard<'a> {
    path: Option<PathBuf>,
    kind: HotKind,
    env: &'a dyn HotEnv,
}

impl Drop for HotGuard<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
            self.env.release(&self.kind);
        }
    }
}

fn ms(t: Instant) -> f64 {
    crate::boot::ms(t.elapsed())
}

/// The guest's `prep` (GC, dropped caches) over instance `id`'s control socket `uds`: best
/// effort, logged on failure (fewer pages to copy is all it buys).
fn prep(id: &str, uds: &std::path::Path) {
    let r = Control::connect(uds, CONTROL_TIMEOUT).and_then(|(mut c, _)| {
        c.call::<PrepResult>(
            Op::Prep {
                gc: true,
                drop_caches: true,
            },
            PREP_TIMEOUT,
        )
    });
    if let Err(e) = r {
        crate::logln!("propel-engine serve: checkpoint {id}: prep: {e}");
    }
}

/// Starts a committed snapshot's disk tier when dropped: on the checkpoint's success, after the
/// successor and the forks; on any failure after the commit, at once.
struct DiskAfter {
    disk: Option<Arc<super::super::disk::DiskJobs>>,
    id: String,
}

impl Drop for DiskAfter {
    fn drop(&mut self) {
        if let Some(d) = &self.disk {
            d.start(&self.id);
        }
    }
}

impl Inner {
    /// The instance thread's side: the job run on its VM. An error with the VM handed back left
    /// it `ready` (its clients let in again); one without came after the pause.
    pub(super) fn capture(
        &self,
        live: Vm,
        job: &Job,
        mem_mib: u32,
    ) -> std::result::Result<Capture, (Option<Box<Vm>>, PropelError)> {
        let id = live.record().instance.id.clone();
        let back = |live: Vm, e: PropelError| {
            live.open_clients();
            (Some(Box::new(live)), e)
        };
        // New connections wait from here (a drained gate is handed off already).
        live.hold_clients(job.deadline);
        // No player's session is in the snapshot: the server saw them all leave.
        let until = Instant::now() + PLAYERS_GONE;
        loop {
            match live.status_json() {
                Some(s) if rules::nobody_online(&s) => break,
                _ if Instant::now() >= until => {
                    let e = PropelError::InUse {
                        kind: "instance".into(),
                        id: id.clone(),
                        dependents: vec![format!(
                            "the server still lists players {} s after they were drained",
                            PLAYERS_GONE.as_secs()
                        )],
                    };
                    return Err(back(live, e));
                }
                _ => std::thread::sleep(PLAYERS_POLL),
            }
        }
        // No `prep` here: a full dump writes every byte whatever the GC freed, so it would only
        // lengthen the blink (`prep: true` runs it before the drain instead).
        let (mut c, _) = match Control::connect(&live.vsock(), CONTROL_TIMEOUT) {
            Ok(c) => c,
            Err(e) => return Err(back(live, e)),
        };
        // Where a restored instance's log starts, and the guest's clock at the snapshot point.
        let log_offset = c.logs(u64::MAX, 1, CONTROL_TIMEOUT).map(|r| r.next).ok();
        let uptime_ms = c
            .call::<HealthResult>(Op::Health, CONTROL_TIMEOUT)
            .ok()
            .map(|h| h.uptime_ms);
        drop(c);
        if crate::boot::stop_requested() {
            return Err(back(live, crate::boot::stopped("before the checkpoint's pause")));
        }
        // Pause, snapshot, kill: the VM is gone either way from here, never resumed.
        let t = Instant::now();
        let staging = StagingDir::new(&job.staging);
        let paused = live.into_vm(mem_mib).pause().map_err(|e| (None, e))?;
        let (files, _) = paused.snapshot_and_kill(&staging).map_err(|e| (None, e))?;
        Ok(Capture {
            files,
            log_offset,
            uptime_ms,
            snapshot_ms: ms(t),
        })
    }

    /// `POST /v1/instances/{id}/checkpoint`.
    #[allow(clippy::too_many_lines)]
    pub(super) fn checkpoint(
        self: &Arc<Self>,
        arg: &str,
        req: CheckpointRequest,
    ) -> Result<CheckpointResponse> {
        let t0 = Instant::now();
        let started = instance::mono_ns();
        self.refuse_if_shut()?;
        rules::check_request(&req)?;
        let l = self.find_live(arg)?;
        let r = l.record.clone().ok_or_else(|| not_running(&l))?;
        if let Some(v) = &r.instance.volume {
            return Err(rules::volume_refused(
                &l.id,
                r.instance.volume_name.as_deref().unwrap_or(v),
            ));
        }
        if r.instance.state != propel_proto::api::InstanceState::Ready {
            return Err(not_running(&l));
        }
        let slot = r
            .instance
            .slot
            .and_then(|s| u16::try_from(s).ok())
            .ok_or_else(|| not_running(&l))?;
        let job_slot = guard(&self.table)
            .live
            .get(&l.id)
            .and_then(|x| x.ckpt.clone())
            .ok_or_else(|| not_running(&l))?;
        let carry_on = req.restore_successor;
        let store = &self.cfg.store;
        let env = self.hot_env();
        let mut timings = CheckpointTimings::default();
        self.yield_prewarm(None);

        // The store, shared, until the snapshot is committed and restored from: no `rm` or
        // `prune` sees it half-made or removes it under its successor. Waited for before the
        // budget starts: the drain and the successor's turn get all of it.
        let _store = store.lock_shared()?;
        let deadline = Instant::now() + Duration::from_millis(req.timeout_ms.max(1));
        let parent = crate::snapshots::load(store, &r.instance.snapshot)?;
        let id = crate::store::snapshot_id();
        let op = crate::store::op_id();
        let mem_bytes = parent.artifacts.mem.bytes;
        let mem_mib = u32::try_from(mem_bytes >> 20).unwrap_or(u32::MAX);

        // 1. Admit, before anyone is touched: the hot tier (a hugetlbfs file is created now,
        // its pages taken), the staging copy, the forks and their slots, under a priority turn.
        // The turn is let go once they are admitted: the guest-paced drain, capture and the hot
        // tier's fill never hold every other tenant's spawn, reset or snap behind it.
        let turn = self.gate.turn(Some(deadline), true)?;
        let t = Instant::now();
        // An auto name is claimed until the commit: two checkpoints of one parent never pick
        // the same one.
        let (name, _name_claim) = match &req.name {
            Some(n) => (n.clone(), None),
            None => {
                let all = crate::snapshots::list(store)?;
                let mut claimed = guard(&self.snap_names);
                let names: Vec<String> = all
                    .into_iter()
                    .filter_map(|e| e.ok().and_then(|m| m.name))
                    .chain(claimed.iter().cloned())
                    .collect();
                let n = rules::auto_name(parent.name.as_deref(), names.iter().map(String::as_str));
                claimed.insert(n.clone());
                drop(claimed);
                let claim = super::Claim {
                    set: &self.snap_names,
                    names: vec![n.clone()],
                };
                (n, Some(claim))
            }
        };
        // Slots first (the cheapest refusal), then RAM for the staging copy (and a tmpfs hot
        // tier, and 4 KiB forks), then the pool grown for the hot tier and hugepage forks —
        // never past that RAM — with idle hot tiers evicted on a shortfall (never the parent's).
        let free = self.pool.free();
        if (req.spawn as usize) > free {
            return Err(PropelError::CapacityExhausted {
                unit: "slots".into(),
                resource: format!(
                    "instances: {} fork(s) asked for, {free} slot(s) free (propel-engine serve --max-instances)",
                    req.spawn
                ),
                need: u64::from(req.spawn),
                available: free as u64,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            });
        }
        let kind = self.cfg.backing.hot_kind();
        let hot_path = store.hot_path(&kind, &id);
        let fork = Reservation::for_backing(self.cfg.backing.mode, mem_mib);
        let (fork_pages, fork_ram) = rules::room(fork, req.spawn, 0);
        let (hot_pages, hot_ram) = if kind == HotKind::Hugetlbfs {
            (crate::hugepool::pages_for_bytes(mem_bytes), 0)
        } else {
            (0, mem_bytes)
        };
        // Held under the same lock: the staging copy (and a tmpfs hot tier) until the hot tier is
        // filled, and each fork's room until that fork admits itself. Only checked, they'd be
        // free for a build, a hibernate or a warm to take meanwhile.
        let staging_hold = Reservation::Ram {
            bytes: mem_bytes + hot_ram,
            fc_pid: None,
        };
        let hold: Vec<Reservation> = std::iter::once(staging_hold)
            .chain(std::iter::repeat_n(fork, req.spawn as usize))
            .collect();
        let mut placeholders = instance::with_eviction(
            || {
                check_room(
                    self.run(),
                    hot_pages + fork_pages,
                    mem_bytes + hot_ram + fork_ram,
                    instance::RamUse::CheckpointStaging,
                    &hold,
                )
            },
            |e| self.evict_idle_hot(&[parent.id.as_str()], e),
        )?;
        let staging_room = placeholders.remove(0);
        let fork_rooms = placeholders;
        let mut hot_guard = HotGuard {
            path: Some(hot_path.clone()),
            kind: kind.clone(),
            env: &env,
        };
        let hot_file: Option<HotFile> = if kind == HotKind::Hugetlbfs {
            Some(env.create(&kind, &hot_path, mem_bytes)?)
        } else {
            env.check(&kind)?;
            None
        };
        timings.admit = Some(ms(t));
        drop(turn);
        // Where the VM's memory and state go (made now: nothing may fail between the drain and
        // the hand-over to the instance's thread, which reopens the gate if it refuses). The
        // memory file is allocated now, its room held already: the dump then only copies
        // (~0.2 s for 2 GiB into 2 MiB tmpfs pages rather than ~0.8 s into fresh 4 KiB ones).
        let t = Instant::now();
        let staging = store.mem_staging(&kind, &op);
        std::fs::create_dir_all(&staging).map_err(|e| PropelError::io("create", &staging, e))?;
        let _staging = RemoveOnDrop::new(&staging);
        let staging_room =
            if self.cfg.gvisor.is_none() && env.stage(&StagingDir::new(&staging).mem(), mem_bytes)? {
                // The allocated file holds its RAM itself now (shmem, gone from `MemAvailable`):
                // only a tmpfs hot tier's room stays held, or everything admitted until the dump
                // would count the staging copy twice.
                instance::linux::replace_room(
                    self.run(),
                    staging_room,
                    Reservation::Ram {
                        bytes: hot_ram,
                        fc_pid: None,
                    },
                )?
            } else {
                staging_room
            };
        timings.stage = Some(ms(t));
        // 1b. `prep` (GC, dropped caches) only when asked, and while the players still play.
        if req.prep {
            let t = Instant::now();
            prep(&l.id, &l.dir.join(crate::fc::config::VSOCK_UDS));
            timings.prep = Some(ms(t));
        }

        // 2. The slot for the successor alone, 3. its players drained and their reconnects held
        // (with nobody to transfer, new connections are held all the same: handed off).
        if job_slot.closed() {
            return Err(not_running(&l));
        }
        let succ_id = instance::instance_id();
        let reserved = self.pool.reserve(slot, &succ_id, &l.id)?;
        let blink = Instant::now();
        let uds = l.dir.join(crate::fc::config::VSOCK_UDS);
        // A proxy has no `transfer` to send: its players are cut (by the hold below), and so are
        // those with no successor to reconnect to.
        let verb = carry_on
            .then(|| super::handoff::transfer_verb(&parent.guest.server.kind))
            .flatten();
        let handoff = verb.and_then(|verb| {
            super::handoff::drain(
                &reserved.gate,
                verb,
                |lines| send_transfers(&l.id, &uds, lines),
                super::handoff::DRAIN_TIMEOUT,
                deadline,
            )
        });
        let transferred = handoff.as_ref().map_or(0, |h| h.drained.transferred);
        timings.drain = handoff.as_ref().map(|h| h.drained.drain_ms);
        let held = handoff
            .is_none()
            .then(|| super::handoff::hold(&reserved.gate, deadline));

        // 4. Its metadata frozen for the successor (a PUT from here is refused, not lost), then
        // the instance's thread pauses, snapshots and kills its VM into tmpfs staging. A kill
        // from here still finds it, even once its VM is gone.
        let Some((metadata, metadata_version)) = self.freeze_mds(&l.id) else {
            return Err(not_running(&l));
        };
        let _replacing = self.replacing(&l);
        // The instance's own room, held for its successor from before the pause: what its VM's
        // end frees goes to no build, warm or spawn meanwhile. Let go if it is refused.
        let room = carry_on
            .then(|| crate::instance::linux::hold_room(self.run(), fork))
            .and_then(|r| {
                r.inspect_err(|e| crate::logln!("propel-engine serve: {succ_id}: its room isn't held: {e}"))
                    .ok()
            });
        let (tx, rx) = mpsc::channel();
        let job = Job {
            staging: staging.clone(),
            deadline,
            done: tx,
        };
        if job_slot.offer(job).is_err() {
            return Err(not_running(&l));
        }
        let wait = deadline.saturating_duration_since(Instant::now()) + CAPTURE_GRACE;
        let cap = match rx.recv_timeout(wait) {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                // Refused before the pause, it is `ready` again (or it failed after, and is gone).
                self.thaw_mds(&l.id);
                return Err(e);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(not_running(&l)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Taken back unless its thread already runs it (then that thread lists it failed
                // once it finds nobody waiting).
                job_slot.take();
                self.thaw_mds(&l.id);
                return Err(PropelError::Internal(format!(
                    "{}: the checkpoint didn't report within {} s",
                    l.id,
                    wait.as_secs()
                )));
            }
        };
        // Its thread ends right after the report: reaped, its slot left to the reservation.
        self.kill_id(&l.id);
        timings.snapshot = Some(cap.snapshot_ms);
        // From here its VM is gone: a failure before the commit lists it `failed`.
        let failed = |e: PropelError| {
            crate::logln!(
                "propel-engine serve: checkpoint of {} failed after the pause: {e}",
                l.id
            );
            self.list_exited(propel_proto::api::Instance {
                state: propel_proto::api::InstanceState::Failed,
                error: Some(e.to_object()),
                pid: None,
                ..r.instance.clone()
            });
            e
        };

        // 5. The hot tier.
        let t = Instant::now();
        let (bytes, nonzero) = match hot_file {
            Some(f) => crate::snapshots::hot::fill(f, &cap.files.mem).map_err(&failed)?,
            None => {
                let h = crate::snapshots::hot::install(&env, &kind, &cap.files.mem, &hot_path)
                    .map_err(&failed)?;
                (h.bytes, h.nonzero_bytes)
            }
        };
        timings.hot = Some(ms(t));
        // The staging copy is gone (or is the tmpfs hot tier now, which RAM counts itself).
        drop(staging_room);

        // 6. The commit: the vmstate copied into the store, the manifest written last.
        let t = Instant::now();
        let snap_staging = store.snapshot_staging(&op);
        std::fs::create_dir_all(&snap_staging)
            .map_err(|e| failed(PropelError::io("create", &snap_staging, e)))?;
        let snap_guard = RemoveOnDrop::new(&snap_staging);
        let vmstate = snap_staging.join(crate::store::VMSTATE);
        std::fs::copy(&cap.files.vmstate, &vmstate)
            .map_err(|e| failed(PropelError::io("copy", &cap.files.vmstate, e)))?;
        let vmstate_digest = FileDigest {
            sha256: crate::assets::download::sha256_file(&vmstate)
                .map_err(|e| failed(PropelError::io("read", &vmstate, e)))?,
            bytes: std::fs::metadata(&vmstate)
                .map_err(|e| failed(PropelError::io("read", &vmstate, e)))?
                .len(),
            extra: serde_json::Map::new(),
        };
        let mut stats = BTreeMap::new();
        for (k, v) in [
            ("admit", timings.admit),
            ("stage", timings.stage),
            ("drain", timings.drain),
            ("prep", timings.prep),
            ("snapshot", timings.snapshot),
            ("hot", timings.hot),
        ] {
            if let Some(v) = v {
                stats.insert(k.to_owned(), v);
            }
        }
        let m = rules::manifest(
            &parent,
            Captured {
                id: id.clone(),
                name: name.clone(),
                instance: &l.id,
                vmstate: vmstate_digest,
                mem_bytes: bytes,
                nonzero_bytes: nonzero,
                hot_kind: kind.clone(),
                hot_path: &hot_path,
                log_offset: cap.log_offset,
                guest_uptime_ms: cap.uptime_ms,
                slot,
                metadata_version,
                timings: stats,
                now: jiff::Timestamp::now(),
            },
        )
        .map_err(&failed)?;
        crate::snapshots::commit(store, &snap_staging, &m).map_err(&failed)?;
        snap_guard.disarm();
        // Its disk tier is written whatever happens next: a successor or a fork that fails must
        // never leave it hot-only (unevictable, and gone with a reboot).
        let disk_after = DiskAfter {
            disk: crate::snapshots::disk_pending(&m).then(|| self.disk.clone()),
            id: m.id.clone(),
        };
        hot_guard.path = None;
        timings.commit = Some(ms(t));
        crate::logln!(
            "propel-engine serve: checkpoint {} → {} ({name}): {transferred} player(s) held",
            l.id,
            m.id
        );

        // 7. The successor, restored from the new snapshot into the reserved slot.
        let t = Instant::now();
        let k = Knobs {
            clock_offset_ms: r.clock_offset_ms,
            inject_entropy: r.inject_entropy,
            wait_ready: true,
            timeout_ms: req.timeout_ms,
            started_mono_ns: started,
            deadline: Some(deadline),
        };
        let mut plan = None;
        let successor = if carry_on {
            let plan = plan.insert(self.plan(&m.id, false, Some(deadline), 0).map_err(&failed)?);
            // `spec` pushes past the snapshot's own version (the frozen one).
            let spec = SpawnSpec {
                id: succ_id,
                metadata: metadata.clone(),
                ..self.spec(plan, r.instance.name.clone(), Some(slot), &k)
            };
            // Its network group's member is the successor from now on.
            let succ = spec.id.clone();
            self.groups.rename(&l.id, &succ);
            // Admitted ahead of every queued spawn, into the room held for it.
            let turn = self
                .gate
                .turn(Some(deadline), true)
                .inspect_err(|_| self.groups.forget(&succ))
                .map_err(&failed)?;
            let (_, rx) = self
                .launch(
                    spec,
                    Some(turn),
                    Some(reserved),
                    room,
                    Some(deadline),
                    Some(&l.id),
                )
                .inspect_err(|_| {
                    // Never started, and its predecessor's VM is gone (or it was killed): neither
                    // is a member any more.
                    self.groups.forget(&succ);
                })?;
            // Its thread pins the tier again under the turn it holds.
            plan.unpin();
            let mut successor = rx.recv().unwrap_or_else(|_| {
                Err(PropelError::Internal(
                    "the checkpoint's successor ended without a report".into(),
                ))
            })?;
            if let Some(h) = handoff {
                let d = h.done();
                successor.transferred = Some(d.transferred);
                successor.timings_ms.drain = Some(d.drain_ms);
            }
            if let Some(h) = held {
                h.done();
            }
            timings.restore = Some(ms(t));
            timings.blink = Some(ms(blink));
            Some(successor)
        } else {
            // Nothing follows it: its slot is free again (the clients it held closed), and its
            // network group has a member less.
            drop(held);
            drop(reserved);
            self.groups.forget(&l.id);
            None
        };

        // 8. The forks: fresh instances of the new snapshot, all or none. Their failure is
        // reported beside what was made (the snapshot and the successor stay).
        let mut fork_error = None;
        let fork = || {
            let mut plan = match plan {
                Some(p) => p,
                None => self.plan(&m.id, false, Some(deadline), 0)?,
            };
            let k = Knobs {
                wait_ready: true,
                started_mono_ns: instance::mono_ns(),
                ..k
            };
            let claim = self.claim_names(Some(&name), req.spawn);
            let specs = claim
                .names
                .iter()
                .map(|n| SpawnSpec {
                    metadata: metadata.clone(),
                    ..self.spec(&plan, Some(n.clone()), None, &k)
                })
                .collect();
            // Each fork takes over the room held for it.
            self.start_all(specs, fork_rooms, &k, &mut plan)
        };
        let forks = if req.spawn == 0 {
            // With the successor's plan, which would keep the disk tier waiting.
            drop(fork);
            Vec::new()
        } else {
            fork().unwrap_or_else(|e| {
                crate::logln!("propel-engine serve: checkpoint {}: forks: {e}", m.id);
                fork_error = Some(e.to_object());
                Vec::new()
            })
        };
        // 9. The disk tier, only now: compressing beside the successor's and the forks'
        // restores would double their page-fault latency.
        drop(disk_after);
        timings.total = Some(ms(t0));
        let snapshot = super::convert::snapshot(store, &m, &self.cfg.host, jiff::Timestamp::now());
        crate::logln!(
            "propel-engine serve: checkpoint {} → {}: {}, {} fork(s), {:.1} ms in all",
            l.id,
            m.id,
            successor.as_ref().map_or("no successor".to_owned(), |s| format!(
                "successor {} ready, blink {:.1} ms",
                s.id,
                timings.blink.unwrap_or_default()
            )),
            forks.len(),
            timings.total.unwrap_or_default()
        );
        Ok(CheckpointResponse {
            snapshot,
            instance: successor,
            forks,
            fork_error,
            transferred,
            timings_ms: timings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> (Job, mpsc::Receiver<std::result::Result<Capture, PropelError>>) {
        let (tx, rx) = mpsc::channel();
        let job = Job {
            staging: PathBuf::from("/x"),
            deadline: Instant::now(),
            done: tx,
        };
        (job, rx)
    }

    #[test]
    fn a_slot_hands_one_job_to_its_thread_and_refuses_once_closed() {
        let slot = Slot::default();
        let no_wait = Duration::ZERO;
        assert!(!slot.wait(no_wait) && !slot.closed());
        let (j, rx) = job();
        slot.offer(j).unwrap();
        assert!(slot.wait(no_wait));
        // The thread takes it and answers; a request that gave up makes `finish` say so.
        let taken = slot.take().unwrap();
        assert!(!slot.wait(no_wait) && slot.take().is_none());
        drop(rx);
        assert!(!taken.finish(Err(PropelError::Internal("x".into()))));

        // The thread ends with a job waiting: its request sees the sender go at once.
        let (j, rx) = job();
        slot.offer(j).unwrap();
        slot.close();
        assert!(slot.closed() && !slot.wait(no_wait));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        // A job offered after it ended is given back, never left for nobody.
        let (j, _rx) = job();
        assert!(slot.offer(j).is_err());
        assert!(!slot.wait(no_wait));
    }

    #[test]
    fn an_offer_wakes_the_waiting_thread_at_once() {
        let slot = Slot::default();
        let thread = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                (slot.wait(Duration::from_secs(60)), t.elapsed())
            })
        };
        let (j, _rx) = job();
        slot.offer(j).unwrap();
        let (found, after) = thread.join().unwrap();
        assert!(found && after < Duration::from_secs(30), "{after:?}");
    }

    #[test]
    fn a_finished_job_reaches_its_waiting_request() {
        let (j, rx) = job();
        assert!(j.finish(Err(PropelError::Internal("refused".into()))));
        assert!(matches!(rx.recv(), Ok(Err(PropelError::Internal(m))) if m == "refused"));
    }
}
