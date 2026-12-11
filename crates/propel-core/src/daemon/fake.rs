//! An in-memory [`Backend`] with deterministic data: the HTTP layer's tests and the CLI's client
//! tests run against it (feature `testkit`). Every call is recorded; any method can be made to
//! fail with [`FakeState::fail`].

use super::Backend;
use crate::digest::Sha256Hex;
use crate::{PropelError, Result};
use propel_proto::api::{
    AssetsInfo, BlobCreated, BuildPhase, CreateInstanceRequest, CreateSnapshotRequest,
    DeleteInstanceResponse, EnvClass, ExecKind, ExecResponse, Health, HealthStatus, HostSummary,
    HugepageInfo, HugepagePolicy, Instance, InstancePort, InstanceState, LogEvent, MemoryBacking,
    MemoryBackingInfo, PortProto, PortRole, PruneRequest, PruneResponse, ResetRequest, ShellExecResponse,
    SlotInfo, Snapshot, Timings, WaitMode,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The snapshot every fake build returns (and the store starts with): the golden manifest.
pub const SNAPSHOT_ID: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";
pub const SNAPSHOT_NAME: &str = "lp-demo";
/// The golden v1 manifest (`tests/golden/manifest-v1.json`).
pub const MANIFEST: &str = include_str!("../../tests/golden/manifest-v1.json");

/// The fake's state, open to tests.
#[derive(Debug, Default)]
pub struct FakeState {
    pub snapshots: Vec<Snapshot>,
    pub instances: Vec<Instance>,
    /// Exited (`crashed`/`failed`) instances, shown with `all`.
    pub exited: Vec<Instance>,
    pub blobs: BTreeMap<Sha256Hex, Vec<u8>>,
    /// Errors to return, by method name (`"spawn"`, `"build"`, …); kept until removed.
    pub fail: BTreeMap<&'static str, PropelError>,
    /// `method arg…` per call, in order.
    pub calls: Vec<String>,
    /// The progress a build reports.
    pub build_phases: Vec<(BuildPhase, String)>,
    /// The last build request, as received.
    pub last_build: Option<CreateSnapshotRequest>,
    /// The last spawn request, as received.
    pub last_spawn: Option<CreateInstanceRequest>,
    /// Instances a spawn may add beyond those live (`capacity_exhausted` past it).
    pub capacity: u32,
    /// The Paper log `logs` serves, one line each, from offset 0.
    pub log: Vec<String>,
    /// The next instance's number (ids are deterministic).
    pub next: u32,
    /// Set once a build saw its cancel flag.
    pub build_cancelled: bool,
    /// A build blocks until its cancel flag is set (to test disconnects).
    pub build_blocks: bool,
    /// The build id `health` reports (`fake` when unset): a client's handshake compares it.
    pub build_id: Option<String>,
    /// The builds `health` reports in flight.
    pub prepares_in_flight: u32,
    /// The background disk tiers `health` reports still being written.
    pub disk_tiers_pending: u32,
    /// `shutdown` panics (once recorded): a shutdown that never finishes.
    pub shutdown_panics: bool,
}

#[derive(Debug, Default)]
pub struct FakeBackend {
    state: Mutex<FakeState>,
}

/// The fake snapshot's API object: the golden manifest, eligible, its hot tier present.
pub fn snapshot() -> Snapshot {
    let m: serde_json::Map<String, Value> =
        serde_json::from_str(MANIFEST).expect("the golden manifest parses");
    let mut s = Snapshot::new(m, true, Vec::new());
    s.hot_state = Some("present".into());
    s.bytes = Some(1 << 30);
    s
}

/// The lock every fake build resolves.
pub fn lock() -> crate::lock::Lock {
    crate::lock::Lock {
        version: crate::lock::LOCK_VERSION,
        recipe_hash: crate::digest::Digest([7; 32]),
        server: crate::lock::LockedServer {
            kind: crate::recipe::ServerType::Paper,
            version: "26.3".into(),
            build: 273,
            url: "https://fill-data.papermc.io/v1/objects/x/paper-26.3-273.jar".into(),
            sha256: Sha256Hex([1; 32]),
        },
        plugins: Vec::new(),
        files: Vec::new(),
        world: None,
    }
}

/// Fake instance `n` (deterministic id, slot `n - 1`, ports `25600 + 20 (n - 1)`).
pub fn instance(n: u32, name: Option<String>, snapshot: &str) -> Instance {
    let slot = n.saturating_sub(1);
    Instance {
        id: format!("ins_01JQ8000000000000000000{n:03}"),
        name,
        snapshot: snapshot.to_owned(),
        snapshot_name: (snapshot == SNAPSHOT_ID).then(|| SNAPSHOT_NAME.to_owned()),
        state: InstanceState::Ready,
        slot: Some(slot),
        memory_backing: MemoryBacking::Hugetlb2m,
        ports: vec![InstancePort {
            guest: 25565,
            proto: PortProto::Tcp,
            role: Some(PortRole::Game),
            host: Some(format!("127.0.0.1:{}", 25600 + 20 * slot)),
            direct: Some(format!("10.201.{slot}.2:25565")),
        }],
        clock: None,
        timings_ms: Timings {
            load: Some(8.0),
            step: Some(11.0),
            load_to_slp: Some(60.0),
            api_to_ready: Some(80.0),
            ..Timings::default()
        },
        pid: Some(1000 + n),
        created_at: "2026-12-09T00:00:00Z".into(),
        error: None,
        log_offset: Some(0),
        uffd: None,
        transferred: None,
        volume: None,
        volume_name: None,
    }
}

impl FakeBackend {
    /// A store holding [`snapshot`], room for 4 instances, and a three-line log.
    pub fn new() -> Arc<FakeBackend> {
        Arc::new(FakeBackend {
            state: Mutex::new(FakeState {
                snapshots: vec![snapshot()],
                capacity: 4,
                next: 1,
                build_phases: vec![
                    (BuildPhase::Resolve, "resolving the recipe".into()),
                    (BuildPhase::Boot, "booting".into()),
                ],
                log: vec![
                    "[00:00:01 INFO]: Done (1.0s)!".into(),
                    "[00:00:02 INFO]: joined".into(),
                    "[00:00:03 INFO]: left".into(),
                ],
                ..FakeState::default()
            }),
        })
    }

    pub fn state(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Records `call` and returns the injected failure of `method`, if any.
    fn enter(&self, method: &'static str, call: String) -> Result<MutexGuard<'_, FakeState>> {
        let mut s = self.state();
        s.calls.push(call);
        match s.fail.get(method) {
            Some(e) => Err(e.clone()),
            None => Ok(s),
        }
    }
}

fn not_found(kind: &str, id: &str) -> PropelError {
    PropelError::NotFound {
        kind: kind.into(),
        id: id.into(),
    }
}

fn find_instance<'a>(all: &'a [Instance], arg: &str) -> Option<&'a Instance> {
    all.iter()
        .find(|i| i.id == arg || i.name.as_deref() == Some(arg))
        .or_else(|| {
            let hits: Vec<&Instance> = all
                .iter()
                .filter(|i| arg.len() >= 8 && i.id.starts_with(arg))
                .collect();
            (hits.len() == 1).then(|| hits[0])
        })
}

fn snapshot_matches(s: &Snapshot, arg: &str) -> bool {
    let field = |k: &str| s.manifest.get(k).and_then(Value::as_str);
    field("id") == Some(arg)
        || field("name") == Some(arg)
        || (arg.len() >= 8 && field("id").is_some_and(|i| i.starts_with(arg)))
}

impl Backend for FakeBackend {
    fn health(&self) -> Health {
        let s = self.state();
        Health {
            status: HealthStatus::Ok,
            version: env!("CARGO_PKG_VERSION").into(),
            build_id: s.build_id.clone().unwrap_or_else(|| "fake".into()),
            api: propel_proto::API_VERSION,
            host: HostSummary {
                arch: "x86_64".into(),
                env: EnvClass::BareMetal,
                kernel: "7.0.0".into(),
                cpu: "Fake CPU".into(),
                kvm: true,
            },
            memory_backing: MemoryBackingInfo {
                mode: MemoryBacking::Hugetlb2m,
                reason: "fake".into(),
            },
            hugepages: HugepageInfo {
                policy: HugepagePolicy::Dynamic,
                total: 0,
                free: 0,
                reserved: 0,
                baseline: 0,
            },
            slots: SlotInfo {
                total: 8,
                used: u32::try_from(s.instances.len()).unwrap_or(u32::MAX),
            },
            instances: u32::try_from(s.instances.len()).unwrap_or(u32::MAX),
            prepares_in_flight: s.prepares_in_flight,
            assets: AssetsInfo {
                provider: "fake".into(),
                assets_hash: "sha256:00".into(),
                firecracker: "1.18.0".into(),
            },
            pid: Some(4242),
            max_instances: Some(s.capacity),
            capacity_waiters: Some(0),
            disk_tiers_pending: Some(s.disk_tiers_pending),
            reconcile: Some(propel_proto::api::ReconcileReport::default()),
        }
    }

    fn has_blob(&self, sha256: &Sha256Hex) -> bool {
        let mut s = self.state();
        s.calls.push(format!("has_blob {sha256}"));
        s.blobs.contains_key(sha256)
    }

    fn put_blob(&self, sha256: Sha256Hex, body: &mut dyn Read) -> Result<BlobCreated> {
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes)
            .map_err(|e| PropelError::InvalidArgument(format!("request body: {e}")))?;
        let mut s = self.enter("put_blob", format!("put_blob {sha256}"))?;
        let actual = Sha256Hex::of(&bytes);
        if actual != sha256 {
            return Err(PropelError::InvalidArgument(format!(
                "the body hashes to sha256:{actual}, not the Propel-Sha256 sha256:{sha256}"
            )));
        }
        let n = bytes.len() as u64;
        s.blobs.insert(sha256, bytes);
        Ok(BlobCreated {
            sha256: sha256.to_string(),
            bytes: n,
        })
    }

    fn build(
        &self,
        req: CreateSnapshotRequest,
        progress: &mut dyn FnMut(BuildPhase, String),
        cancel: Arc<AtomicBool>,
    ) -> Result<Snapshot> {
        let (phases, blocks) = {
            let mut s = self.enter("build", "build".into())?;
            s.last_build = Some(req.clone());
            (s.build_phases.clone(), s.build_blocks)
        };
        for (p, m) in phases {
            progress(p, m);
        }
        if blocks {
            let t = std::time::Instant::now();
            while !cancel.load(Ordering::SeqCst) && t.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        if cancel.load(Ordering::SeqCst) {
            self.state().build_cancelled = true;
            return Err(crate::boot::stopped("in the fake build"));
        }
        let mut s = snapshot();
        s.lock = Some(serde_json::to_value(lock()).map_err(PropelError::internal)?);
        s.lock_changed = req.lock.is_none();
        s.cached = req.lock.is_some() && !req.force;
        Ok(s)
    }

    fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        Ok(self
            .enter("list_snapshots", "list_snapshots".into())?
            .snapshots
            .clone())
    }

    fn get_snapshot(&self, arg: &str) -> Result<Snapshot> {
        let s = self.enter("get_snapshot", format!("get_snapshot {arg}"))?;
        s.snapshots
            .iter()
            .find(|x| snapshot_matches(x, arg))
            .cloned()
            .ok_or_else(|| not_found("snapshot", arg))
    }

    fn delete_snapshot(&self, arg: &str, force: bool) -> Result<PruneResponse> {
        let mut s = self.enter("delete_snapshot", format!("delete_snapshot {arg} force={force}"))?;
        let Some(pos) = s.snapshots.iter().position(|x| snapshot_matches(x, arg)) else {
            return Err(not_found("snapshot", arg));
        };
        let id = s.snapshots[pos]
            .manifest
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let deps: Vec<String> = s
            .instances
            .iter()
            .filter(|i| i.snapshot == id)
            .map(|i| i.id.clone())
            .collect();
        if !deps.is_empty() && !force {
            return Err(PropelError::InUse {
                kind: "snapshot".into(),
                id,
                dependents: deps,
            });
        }
        s.instances.retain(|i| i.snapshot != id);
        s.snapshots.remove(pos);
        Ok(PruneResponse {
            removed: vec![id],
            freed_bytes: 1 << 30,
        })
    }

    fn prune(&self, req: &PruneRequest) -> Result<Value> {
        drop(self.enter(
            "prune",
            format!("prune {}", serde_json::to_string(req).unwrap_or_default()),
        )?);
        // The real report type, so the wire shape is the real one.
        let r = crate::snapshots::PruneReport {
            dry_run: req.dry_run,
            removed: vec![crate::snapshots::Pruned {
                what: "images/sha256-ab.ext4".into(),
                reason: crate::snapshots::PruneReason::Unreferenced,
                bytes: 1 << 20,
                detail: None,
            }],
            freed_bytes: 1 << 20,
            kept: vec![SNAPSHOT_ID.into()],
            warnings: Vec::new(),
        };
        serde_json::to_value(r).map_err(PropelError::internal)
    }

    fn warm(&self, arg: &str) -> Result<Value> {
        let s = self.enter("warm", format!("warm {arg}"))?;
        if !s.snapshots.iter().any(|x| snapshot_matches(x, arg)) {
            return Err(not_found("snapshot", arg));
        }
        let r = crate::snapshots::WarmReport {
            id: SNAPSHOT_ID.into(),
            rehydrated: true,
            hot: crate::manifest::HotTier {
                kind: crate::manifest::HotKind::Hugetlbfs,
                path: format!("/run/propel/hugetlbfs/{SNAPSHOT_ID}.mem"),
                extra: Default::default(),
            },
            verified_chunks: 3,
            timings_ms: [("warm".to_owned(), 120.0)].into_iter().collect(),
        };
        serde_json::to_value(r).map_err(PropelError::internal)
    }

    fn spawn(&self, req: CreateInstanceRequest) -> Result<Vec<Instance>> {
        let mut s = self.enter("spawn", format!("spawn {} x{}", req.snapshot, req.count))?;
        s.last_spawn = Some(req.clone());
        let found = s
            .snapshots
            .iter()
            .find(|x| snapshot_matches(x, &req.snapshot))
            .ok_or_else(|| not_found("snapshot", &req.snapshot))?;
        let field = |k: &str| found.manifest.get(k).and_then(Value::as_str).map(str::to_owned);
        let snap = field("id").ok_or_else(|| not_found("snapshot", &req.snapshot))?;
        let snap_name = field("name");
        let names: Vec<Option<String>> = if req.name.is_none() && req.auto_name {
            let live = s.instances.iter().filter_map(|i| i.name.as_deref());
            crate::instance::auto_names(snap_name.as_deref(), live, req.count)
                .into_iter()
                .map(Some)
                .collect()
        } else {
            (0..req.count)
                .map(|i| crate::instance::instance_name(req.name.as_deref(), i, req.count))
                .collect()
        };
        if let Some(taken) = s
            .instances
            .iter()
            .find(|i| i.name.is_some() && names.contains(&i.name))
            .map(|i| i.name.clone().unwrap_or_default())
        {
            if !req.replace {
                return Err(PropelError::NameConflict { name: taken });
            }
            s.instances.retain(|i| !names.contains(&i.name));
        }
        let free = s
            .capacity
            .saturating_sub(u32::try_from(s.instances.len()).unwrap_or(u32::MAX));
        if req.count > free {
            return Err(PropelError::CapacityExhausted {
                resource: "instances (--max-instances)".into(),
                need: u64::from(req.count),
                available: u64::from(free),
                retry_after_s: 1,
            });
        }
        let mut out = Vec::new();
        for name in names {
            let n = s.next;
            s.next += 1;
            let mut i = instance(n, name, &snap);
            i.snapshot_name.clone_from(&snap_name);
            if req.wait == WaitMode::None {
                i.state = InstanceState::Starting;
            }
            if req.clock_offset_ms != 0 {
                i.clock = Some(propel_proto::api::ClockInfo {
                    offset_ms: req.clock_offset_ms,
                    target_ns: 0,
                    guest_wall_delta_ms: 0,
                    steps: 1,
                    rng_injected: 32,
                    first_delta_ms: None,
                    ur0: None,
                });
            }
            s.instances.push(i.clone());
            out.push(i);
        }
        Ok(out)
    }

    fn list_instances(&self, all: bool) -> Vec<Instance> {
        let mut s = self.state();
        s.calls.push(format!("list_instances all={all}"));
        let mut v = s.instances.clone();
        if all {
            v.extend(s.exited.iter().cloned());
        }
        v
    }

    fn get_instance(&self, arg: &str) -> Result<Instance> {
        let s = self.enter("get_instance", format!("get_instance {arg}"))?;
        let all: Vec<Instance> = s.instances.iter().chain(&s.exited).cloned().collect();
        find_instance(&all, arg)
            .cloned()
            .ok_or_else(|| not_found("instance", arg))
    }

    fn reset(&self, arg: &str, req: ResetRequest) -> Result<Instance> {
        let mut s = self.enter("reset", format!("reset {arg} timeout_ms={}", req.timeout_ms))?;
        let old = find_instance(&s.instances, arg)
            .cloned()
            .ok_or_else(|| not_found("instance", arg))?;
        let n = s.next;
        s.next += 1;
        let mut i = instance(n, old.name.clone(), &old.snapshot);
        i.snapshot_name.clone_from(&old.snapshot_name);
        // Same slot, same ports.
        i.slot = old.slot;
        i.ports = old.ports.clone();
        s.instances.retain(|x| x.id != old.id);
        s.instances.push(i.clone());
        Ok(i)
    }

    fn exec(&self, arg: &str, kind: ExecKind) -> Result<Value> {
        let s = self.enter("exec", format!("exec {arg} {kind:?}"))?;
        find_instance(&s.instances, arg).ok_or_else(|| not_found("running instance", arg))?;
        Ok(match kind {
            ExecKind::Console { line, expect, .. } => {
                let lines = vec![format!("[00:00:04 INFO]: ran {line}")];
                if let Some(e) = expect
                    && !lines.iter().any(|l| l.contains(&e))
                {
                    return Err(PropelError::ExpectNotMatched { expect: e, lines });
                }
                serde_json::to_value(ExecResponse {
                    matched: true,
                    lines,
                    offset_from: 100,
                    offset_to: 140,
                })
                .expect("serialises")
            }
            ExecKind::Shell { argv, .. } => serde_json::to_value(ShellExecResponse {
                status: i32::from(argv.first().map(String::as_str) == Some("false")),
                stdout: format!("{}\n", argv.join(" ")),
                stderr: String::new(),
            })
            .expect("serialises"),
        })
    }

    fn logs(
        &self,
        arg: &str,
        from: Option<u64>,
        follow: bool,
        sink: &mut dyn FnMut(LogEvent) -> bool,
        wanted: &dyn Fn() -> bool,
    ) -> Result<()> {
        let lines = {
            let s = self.enter("logs", format!("logs {arg} from={from:?} follow={follow}"))?;
            find_instance(&s.instances, arg).ok_or_else(|| not_found("running instance", arg))?;
            s.log.clone()
        };
        let mut offset = 0u64;
        for text in lines {
            let next = offset + text.len() as u64 + 1;
            if offset >= from.unwrap_or(0) && !sink(LogEvent { offset, next, text }) {
                return Ok(());
            }
            offset = next;
        }
        // A follow ends when its client is gone.
        while follow && wanted() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }

    fn kill(&self, arg: &str, ignore_missing: bool) -> Result<DeleteInstanceResponse> {
        let mut s = self.enter("kill", format!("kill {arg}"))?;
        let all: Vec<Instance> = s.instances.iter().chain(&s.exited).cloned().collect();
        match find_instance(&all, arg).map(|i| i.id.clone()) {
            Some(id) => {
                s.instances.retain(|i| i.id != id);
                s.exited.retain(|i| i.id != id);
                Ok(DeleteInstanceResponse {
                    id,
                    state: InstanceState::Gone,
                })
            }
            None if ignore_missing => Ok(DeleteInstanceResponse {
                id: arg.to_owned(),
                state: InstanceState::Gone,
            }),
            None => Err(not_found("instance", arg)),
        }
    }

    fn busy(&self) -> bool {
        let s = self.state();
        super::busy_with(
            s.instances.len(),
            s.prepares_in_flight as usize,
            s.disk_tiers_pending,
        )
    }

    fn shutdown(&self) {
        let panics = {
            let mut s = self.state();
            s.calls.push("shutdown".into());
            s.instances.clear();
            s.shutdown_panics
        };
        assert!(!panics, "the fake's shutdown panics");
    }
}
