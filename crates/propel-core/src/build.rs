//! `propel build` (spec §5.4): resolve → bake (cached) → boot → warmup → settle → prep → pause →
//! snapshot-and-kill → hot tier → commit → disk tier.
//!
//! The orchestration is portable and runs against any [`Hypervisor`] and [`ImageOps`]; unit tests
//! drive it with fakes, `kvm-it.yml` with Firecracker. Every intermediate (bake scratch, staging
//! dirs, the hot file before commit, the instance dir) is owned by a guard, so a failure at any
//! step leaves only what `prune` would remove anyway.

use crate::assets::download::sha256_file;
use crate::assets::installed::InstalledFile;
use crate::boot;
use crate::console::strip_ansi;
use crate::digest::{Digest, Sha256Hex};
use crate::eligibility::{FsProbe, HostFacts};
use crate::lock::Lock;
use crate::manifest::{
    Artifacts, BootMemory, DiskMode, FileDigest, Fingerprint, GuestInfo, GuestPort, HotKind, HotTier,
    ImageRef, ImageRole, Lifecycle, Manifest, MemArtifact, SNAPSHOT_SCHEMA, ServerInfo, SnapshotState, Tiers,
};
use crate::recipe::{ReadyCondition, Recipe};
use crate::resolve::{Request, Resolver};
use crate::resolved::{ArtifactRole, ResolvedRecipe};
use crate::snapshots::{self, DiskReport, hot::HotEnv};
use crate::store::{self, RemoveOnDrop, Store};
use crate::vm::{Hypervisor, Ready, StagingDir, VmSpec};
use crate::vsock::Control;
use crate::{PropelError, Result};
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::{BuildPhase, PortProto, PortRole};
use propel_proto::control::{Op, PrepResult};
use propel_proto::guest::{GAME_PORT, GuestMode, LAUNCH_PATH, LaunchEgress};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A boot (bake or snapshot) must reach ready within this (spec §5.4).
pub const READY_TIMEOUT: Duration = Duration::from_secs(300);
/// Free space left in a baked image's filesystem after `resize2fs -M`.
pub const IMAGE_SLACK_MIB: u64 = 64;
/// Idle window of a warmup line without `expect`.
pub const WARMUP_IDLE: Duration = Duration::from_millis(250);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// `GC.run` on a 1–2 GiB heap takes a second or two; drop_caches less.
const PREP_TIMEOUT: Duration = Duration::from_secs(120);
const RECIPE_JSON: &str = "recipe.json";
const LOCK_JSON: &str = "lock.json";

/// The e2fsprogs side of a bake, behind a trait so the pipeline is testable anywhere.
pub trait ImageOps {
    /// `mke2fs -d dir img` at `size_mib`.
    fn pack(&self, dir: &Path, img: &Path, size_mib: u64) -> Result<()>;
    /// `e2fsck -fy`: 0 clean, 1 fixed; anything else fails.
    fn fsck(&self, img: &Path) -> Result<i32>;
    /// `resize2fs -M`, then grows the filesystem by `slack_mib` and truncates the file to it.
    /// Returns the image's new size in bytes.
    fn shrink(&self, img: &Path, slack_mib: u64) -> Result<u64>;
}

/// [`ImageOps`] with the host's e2fsprogs.
#[derive(Debug, Clone, Copy, Default)]
pub struct E2fs;

/// `Block count` × `Block size` from `dumpe2fs -h`.
pub fn fs_bytes(dumpe2fs: &str) -> Option<u64> {
    let field = |name: &str| {
        dumpe2fs.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == name).then(|| v.trim().parse::<u64>().ok())?
        })
    };
    field("Block count")?.checked_mul(field("Block size")?)
}

impl ImageOps for E2fs {
    fn pack(&self, dir: &Path, img: &Path, size_mib: u64) -> Result<()> {
        let mke2fs = crate::tool::e2fsprogs("mke2fs")?;
        crate::tool::run(&mke2fs, &boot::mke2fs_args(dir, img, size_mib), &[0]).map(drop)
    }

    fn fsck(&self, img: &Path) -> Result<i32> {
        boot::fsck(img)
    }

    fn shrink(&self, img: &Path, slack_mib: u64) -> Result<u64> {
        let resize = crate::tool::e2fsprogs("resize2fs")?;
        let dump = crate::tool::e2fsprogs("dumpe2fs")?;
        let path = img.display().to_string();
        crate::tool::run(&resize, &["-M".into(), path.clone()], &[0])?;
        let out = crate::tool::run(&dump, &["-h".into(), path.clone()], &[0])?;
        let min = fs_bytes(&String::from_utf8_lossy(&out.stdout))
            .ok_or_else(|| PropelError::Internal(format!("dumpe2fs -h {path}: no block count/size")))?;
        let target = (min + (slack_mib << 20)).div_ceil(1 << 20) << 20;
        crate::tool::run(&resize, &[path.clone(), format!("{}M", target >> 20)], &[0])?;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(img)
            .map_err(|e| PropelError::io("open", img, e))?;
        f.set_len(target)
            .map_err(|e| PropelError::io("truncate", img, e))?;
        f.sync_all().map_err(|e| PropelError::io("sync", img, e))?;
        Ok(target)
    }
}

/// A baked image's record (`images/sha256-<key>.json`): what a build needs without rehashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMeta {
    pub bytes: u64,
    pub sha256: Sha256Hex,
}

/// `propel build` options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildOptions {
    pub name: Option<String>,
    pub store: propel_proto::api::Store,
    pub force: bool,
    pub locked: bool,
    /// Overrides the recipe's `snapshot.max_age`.
    pub max_age_s: Option<u64>,
}

/// The recipe to build, as `propel build` read it.
#[derive(Debug, Clone, Copy)]
pub struct BuildInput<'a> {
    pub recipe: &'a Recipe,
    /// The recipe's directory (`path`, `files` and `world` are relative to it).
    pub dir: &'a Path,
    pub origin: Option<&'a str>,
    pub lock: Option<&'a Lock>,
}

/// Everything a build runs against.
pub struct Builder<'a> {
    pub store: &'a Store,
    pub resolver: Resolver<'a>,
    pub hv: &'a dyn Hypervisor,
    pub images: &'a dyn ImageOps,
    pub rootfs: &'a InstalledFile,
    pub host: &'a HostFacts,
    pub hot_kind: HotKind,
    pub hot_env: &'a dyn HotEnv,
}

impl std::fmt::Debug for Builder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Builder")
            .field("store", self.store)
            .field("hot_kind", &self.hot_kind)
            .finish_non_exhaustive()
    }
}

/// What a build produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Built {
    pub manifest: Manifest,
    /// An identical eligible snapshot already existed (no boot happened).
    pub cached: bool,
    /// The server image came from the bake cache.
    pub bake_cached: bool,
    pub lock: Lock,
    /// `propel.lock` must be (re)written.
    pub lock_changed: bool,
    pub downloads: u32,
    pub disk: Option<DiskReport>,
    /// This run's timings (a cached hit has only `resolve`).
    pub timings_ms: BTreeMap<String, f64>,
}

/// A snapshot name ([`crate::recipe::validate_name`]), which must not look like an id prefix.
pub fn check_name(name: &str) -> Result<()> {
    crate::recipe::validate_name(name)
        .and_then(|()| {
            if name.starts_with("snp_") {
                Err(format!("{name:?} must not start with `snp_` (snapshot ids do)"))
            } else {
                Ok(())
            }
        })
        .map_err(|e| PropelError::InvalidArgument(format!("--name {e}")))
}

/// The `server.properties` a baked image carries: `server-port` is always the guest game port.
pub fn server_properties(r: &ResolvedRecipe) -> String {
    let mut s = String::from("# Written by Propel from the recipe.\n");
    s.push_str(&format!("{}={GAME_PORT}\n", crate::recipe::SERVER_PORT));
    for (k, v) in &r.properties {
        s.push_str(&format!("{k}={v}\n"));
    }
    s
}

/// Assembles the server directory (§5.4 step 2.1) from the blob store: every artifact at its
/// `dest` (the world tar unpacked), `eula.txt`, `server.properties` and `.propel/launch.json`.
pub fn stage_server_dir(store: &Store, r: &ResolvedRecipe, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    for a in &r.artifacts {
        let src = store.blob(&a.sha256);
        let dst = dir.join(&a.dest);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| PropelError::io("create", parent, e))?;
        }
        match a.role {
            ArtifactRole::World => crate::resolve::world::unpack(&src, &dst)?,
            _ => {
                std::fs::copy(&src, &dst).map_err(|e| PropelError::io("copy", &src, e))?;
                crate::fsx::chmod(&dst, 0o644)?;
            }
        }
    }
    let write = |name: &str, body: &[u8]| crate::fsx::write_atomic(&dir.join(name), body, 0o644);
    write("eula.txt", b"eula=true\n")?;
    write("server.properties", server_properties(r).as_bytes())?;
    let launch = dir.join(LAUNCH_PATH);
    let parent = launch.parent().expect("LAUNCH_PATH has a parent");
    std::fs::create_dir_all(parent).map_err(|e| PropelError::io("create", parent, e))?;
    crate::fsx::write_atomic(&launch, &r.launch_config().to_json(), 0o644)
}

fn launch_egress(r: &ResolvedRecipe) -> LaunchEgress {
    r.launch_config().network.egress
}

/// The fingerprint a snapshot of `r` taken on `host` will have.
pub fn fingerprint(r: &ResolvedRecipe, host: &HostFacts) -> Fingerprint {
    Fingerprint {
        vmm: host.vmm.clone(),
        host_kernel: host.host_kernel.clone(),
        cpu_fingerprint: host.cpu_fingerprint,
        arch: host.arch.into(),
        recipe_hash: r.recipe_hash(),
        assets_hash: host.assets_hash,
        memory_mib: r.vm.memory_mib,
        vcpus: r.vm.vcpus,
        boot_memory: BootMemory::Anon4k,
        disk_mode: DiskMode::EphemeralOverlay,
        disk_generation: None,
        extra: Map::new(),
    }
}

fn ms_since(t: Instant) -> f64 {
    boot::ms(t.elapsed())
}

/// The run-mode readiness of a recipe.
pub fn ready_of(r: &ResolvedRecipe) -> Result<Ready> {
    Ok(match &r.snapshot.ready {
        ReadyCondition::Slp => Ready::Slp,
        ReadyCondition::Log(re) => Ready::Log(
            regex::Regex::new(re)
                .map_err(|e| PropelError::recipe_invalid(None, format!("snapshot.ready: {e}")))?,
        ),
    })
}

impl Builder<'_> {
    /// Runs the pipeline. `progress` gets each phase as it starts.
    pub fn build(
        &self,
        input: BuildInput<'_>,
        opts: &BuildOptions,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Built> {
        let name = opts.name.clone().or_else(|| input.recipe.name.clone());
        if let Some(n) = &name {
            check_name(n)?;
        }
        let _lock = self.store.lock_shared()?;
        // Before anything is staged under shm: mounting later would hide it.
        self.hot_env.mount(&self.hot_kind)?;
        let mut timings = BTreeMap::new();

        // 1. resolve
        let t = Instant::now();
        progress(BuildPhase::Resolve, "resolving the recipe".into());
        let out = self.resolver.resolve(
            &Request {
                recipe: input.recipe,
                dir: input.dir,
                origin: input.origin,
                lock: input.lock,
                locked: opts.locked,
            },
            &mut |m| progress(BuildPhase::Resolve, m),
        )?;
        let r = &out.resolved;
        self.record_recipe(r, &out.lock)?;
        timings.insert("resolve".to_owned(), ms_since(t));
        let fp = fingerprint(r, self.host);
        let fp_hash = fp.hash()?;
        let done = |manifest, cached, bake_cached, disk, timings| Built {
            manifest,
            cached,
            bake_cached,
            lock: out.lock.clone(),
            lock_changed: out.lock_changed,
            downloads: out.downloads,
            disk,
            timings_ms: timings,
        };

        // Cached prepare: an identical, eligible, restorable snapshot.
        if !opts.force
            && let Some(mut m) = self.cached(&fp_hash)?
        {
            progress(BuildPhase::Commit, format!("cached: {}", m.id));
            let disk = if opts.store == propel_proto::api::Store::Disk && !snapshots::disk_ready(&m) {
                // It was built `--store memory`; this build asks for durability.
                let hot = PathBuf::from(&m.artifacts.mem.tiers.hot.as_ref().expect("not lost").path);
                Some(snapshots::write_disk_tier(self.store, &mut m, &hot)?)
            } else {
                None
            };
            return Ok(done(m, true, true, disk, timings));
        }

        // 2. bake (cached image)
        let key = r.bake_key(&self.host.assets_hash);
        let t = Instant::now();
        let (image, meta, bake_cached) = match self.cached_image(&key) {
            Some(meta) => {
                progress(BuildPhase::Bake, format!("cached image sha256-{}", key.short()));
                (self.store.image(&key), meta, true)
            }
            None => {
                let (img, meta) = self.bake(r, &key, progress)?;
                timings.insert("bake".to_owned(), ms_since(t));
                (img, meta, false)
            }
        };

        // 3–10.
        let (m, disk) = self.snapshot(r, fp, &image, &meta, name, opts, &mut timings, progress)?;
        Ok(done(m, false, bake_cached, disk, timings))
    }

    fn record_recipe(&self, r: &ResolvedRecipe, lock: &Lock) -> Result<()> {
        let dir = self.store.recipe_dir(&r.recipe_hash());
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        crate::fsx::write_atomic(&dir.join(RECIPE_JSON), &r.canonical_json(), 0o644)?;
        let lock_json = serde_json::to_vec_pretty(lock).map_err(PropelError::internal)?;
        crate::fsx::write_atomic(&dir.join(LOCK_JSON), &lock_json, 0o644)
    }

    /// The newest ready snapshot with this fingerprint that is eligible here and restorable.
    fn cached(&self, fp_hash: &Digest) -> Result<Option<Manifest>> {
        let now = Timestamp::now();
        Ok(snapshots::list(self.store)?
            .into_iter()
            .filter_map(|e| e.manifest.ok())
            .filter(|m| m.fingerprint_hash == *fp_hash && m.state == SnapshotState::Ready)
            .filter(|m| !snapshots::is_lost(m))
            .filter(|m| crate::eligibility::check(m, self.host, now, &FsProbe).is_eligible())
            .max_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id))))
    }

    fn cached_image(&self, key: &Digest) -> Option<ImageMeta> {
        let meta: ImageMeta =
            serde_json::from_slice(&std::fs::read(self.store.image_meta(key)).ok()?).ok()?;
        let len = std::fs::metadata(self.store.image(key)).ok()?.len();
        (len == meta.bytes).then_some(meta)
    }

    /// §5.4 step 2: stage → `mke2fs` → bake boot (rw drive, egress `nat`) → fsck → shrink →
    /// hash → publish `images/sha256-<key>.ext4` (0444) with its record.
    fn bake(
        &self,
        r: &ResolvedRecipe,
        key: &Digest,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(PathBuf, ImageMeta)> {
        let op = store::op_id();
        let staging = self.store.shm_staging(&op).join("server");
        let staging_guard = RemoveOnDrop(Some(self.store.shm_staging(&op)));
        progress(BuildPhase::Bake, "assembling the server directory".into());
        stage_server_dir(self.store, r, &staging)?;
        boot::check_server_dir(&staging, &r.launch_config())?;
        let images = self.store.images_dir();
        std::fs::create_dir_all(&images).map_err(|e| PropelError::io("create", &images, e))?;
        let tmp = self.store.image_tmp(&op);
        let tmp_guard = RemoveOnDrop(Some(tmp.clone()));
        let mib = boot::image_mib(crate::assets::rootfs::tree_bytes(&staging)?, GuestMode::Bake);
        self.images.pack(&staging, &tmp, mib)?;
        drop(staging_guard);
        progress(
            BuildPhase::Bake,
            format!("baking (Paperclip patches the server; {mib} MiB scratch image)"),
        );
        let report = self.hv.bake(&VmSpec {
            id: format!("bake-{}", &op[3..]),
            server_image: tmp.clone(),
            mode: GuestMode::Bake,
            vcpus: r.vm.vcpus,
            mem_mib: r.vm.memory_mib,
            egress: LaunchEgress::Nat,
            extra_ports: Vec::new(),
            ready: Ready::Slp,
            ready_timeout: READY_TIMEOUT,
        })?;
        progress(
            BuildPhase::Bake,
            format!(
                "baked: Paper Done in {:.1} s, exit {}",
                report.paper_done_secs.unwrap_or_default(),
                report.paper_exit_code
            ),
        );
        self.images.fsck(&tmp)?;
        let bytes = self.images.shrink(&tmp, IMAGE_SLACK_MIB)?;
        let sha256 = sha256_file(&tmp).map_err(|e| PropelError::io("read", &tmp, e))?;
        let meta = ImageMeta { bytes, sha256 };
        crate::fsx::write_atomic(
            &self.store.image_meta(key),
            &serde_json::to_vec_pretty(&meta).map_err(PropelError::internal)?,
            0o444,
        )?;
        crate::fsx::chmod(&tmp, 0o444)?;
        let dst = self.store.image(key);
        std::fs::rename(&tmp, &dst).map_err(|e| PropelError::io("rename", &tmp, e))?;
        drop(tmp_guard.disarm());
        Ok((dst, meta))
    }

    /// §5.4 steps 3–10.
    #[allow(clippy::too_many_arguments)]
    fn snapshot(
        &self,
        r: &ResolvedRecipe,
        fingerprint: Fingerprint,
        image: &Path,
        image_meta: &ImageMeta,
        name: Option<String>,
        opts: &BuildOptions,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(Manifest, Option<DiskReport>)> {
        let op = store::op_id();
        let id = store::snapshot_id();
        let t_critical = Instant::now();

        // 3. boot
        progress(BuildPhase::Boot, "booting the snapshot VM".into());
        let vm = self.hv.boot(&VmSpec {
            id: format!("bld-{}", &op[3..]),
            server_image: image.to_path_buf(),
            mode: GuestMode::Run,
            vcpus: r.vm.vcpus,
            mem_mib: r.vm.memory_mib,
            egress: launch_egress(r),
            extra_ports: r.network.ports.clone(),
            ready: ready_of(r)?,
            ready_timeout: READY_TIMEOUT,
        })?;
        let h = vm.handle().clone();
        let _instance = RemoveOnDrop(Some(h.dir.clone()));
        timings.insert("boot_to_ready".to_owned(), h.boot_ms);
        progress(
            BuildPhase::Boot,
            format!(
                "ready in {:.1} s (Paper Done {:.1} s)",
                h.boot_ms / 1e3,
                h.paper_done_secs.unwrap_or_default()
            ),
        );

        // 4–6 on the control channel; any failure kills the VM (the box drops).
        let (mut ctl, _) = Control::connect(&h.vsock(), CONTROL_TIMEOUT)?;
        let t = Instant::now();
        for (i, w) in r.snapshot.warmup.iter().enumerate() {
            progress(
                BuildPhase::Warmup,
                format!("[{}/{}] {}", i + 1, r.snapshot.warmup.len(), w.line),
            );
            let expect = w
                .expect
                .as_deref()
                .map(regex::Regex::new)
                .transpose()
                .map_err(|e| {
                    PropelError::recipe_invalid(None, format!("snapshot.warmup[{i}].expect: {e}"))
                })?;
            crate::vsock::console_exec(
                &h.vsock(),
                &w.line,
                expect.as_ref(),
                WARMUP_IDLE,
                Duration::from_millis(w.timeout_ms),
            )?;
        }
        timings.insert("warmup".to_owned(), ms_since(t));
        let settle = Duration::from_millis(r.snapshot.settle_ms);
        progress(BuildPhase::Settle, format!("settling {} s", settle.as_secs_f64()));
        let t = Instant::now();
        sleep_checked(settle)?;
        timings.insert("settle".to_owned(), ms_since(t));
        if r.snapshot.prep {
            progress(BuildPhase::Prep, "GC.run + drop_caches".into());
            let t = Instant::now();
            let p: PrepResult = ctl.call(
                Op::Prep {
                    gc: true,
                    drop_caches: true,
                },
                PREP_TIMEOUT,
            )?;
            timings.insert("prep".to_owned(), ms_since(t));
            timings.insert("prep_gc".to_owned(), p.gc_ms as f64);
            timings.insert("prep_drop_caches".to_owned(), p.drop_ms as f64);
        }
        // The Paper log so far, for boot.log (the guard agent's report is in it).
        let mut paper_log = Vec::new();
        ctl.drain_logs(0, CONTROL_TIMEOUT, |l| {
            paper_log.push(strip_ansi(&l.text));
            Ok(())
        })?;
        drop(ctl);

        // 7. snapshot: pause → snapshot_and_kill (the VM dies either way).
        progress(BuildPhase::Snapshot, "pause + snapshot/create".into());
        let shm = StagingDir(self.store.shm_staging(&op));
        let _shm = RemoveOnDrop(Some(shm.path().to_path_buf()));
        std::fs::create_dir_all(shm.path()).map_err(|e| PropelError::io("create", shm.path(), e))?;
        let paused = vm.pause()?;
        timings.insert("pause".to_owned(), paused.pause_ms());
        let (files, _exited) = paused.snapshot_and_kill(&shm)?;
        timings.insert("snapshot_create".to_owned(), files.create_ms);

        // 8. hot
        let mem_bytes = std::fs::metadata(&files.mem)
            .map_err(|e| PropelError::io("read", &files.mem, e))?
            .len();
        progress(
            BuildPhase::Hot,
            format!("{} MiB → {}", mem_bytes >> 20, self.hot_kind),
        );
        let hot_dst = snapshots::hot_path(self.store, &self.hot_kind, &id);
        self.hot_env.prepare(&self.hot_kind, mem_bytes)?;
        let hot_guard = HotGuard {
            path: Some(hot_dst.clone()),
            kind: self.hot_kind.clone(),
            bytes: mem_bytes,
            env: self.hot_env,
        };
        let hot = snapshots::hot::install(&self.hot_kind, &files.mem, &hot_dst)?;
        timings.insert("hot_copy".to_owned(), hot.ms);

        // 9. commit
        progress(BuildPhase::Commit, id.clone());
        let t = Instant::now();
        let staging = self.store.snapshot_staging(&op);
        let staging_guard = RemoveOnDrop(Some(staging.clone()));
        std::fs::create_dir_all(&staging).map_err(|e| PropelError::io("create", &staging, e))?;
        let vmstate = staging.join(store::VMSTATE);
        std::fs::copy(&files.vmstate, &vmstate).map_err(|e| PropelError::io("copy", &files.vmstate, e))?;
        let vmstate_digest = FileDigest {
            sha256: sha256_file(&vmstate).map_err(|e| PropelError::io("read", &vmstate, e))?,
            bytes: std::fs::metadata(&vmstate)
                .map_err(|e| PropelError::io("read", &vmstate, e))?
                .len(),
            extra: Map::new(),
        };
        write_boot_log(&staging.join(store::BOOT_LOG), &paper_log, &h.dir)?;

        let created_at = Timestamp::now();
        let max_age_s = opts.max_age_s.unwrap_or(r.snapshot.max_age_s);
        let expires_at = created_at
            .checked_add(SignedDuration::from_secs(
                i64::try_from(max_age_s).unwrap_or(i64::MAX),
            ))
            .unwrap_or(Timestamp::MAX);
        let mut ports = vec![GuestPort {
            guest: GAME_PORT,
            proto: PortProto::Tcp,
            role: Some(PortRole::Game),
            extra: Map::new(),
        }];
        ports.extend(r.network.ports.iter().map(|&p| GuestPort {
            guest: p,
            proto: PortProto::Tcp,
            role: None,
            extra: Map::new(),
        }));
        timings.insert("critical_path".to_owned(), ms_since(t_critical));
        let stats: BTreeMap<String, Value> = timings
            .iter()
            .map(|(k, v)| (format!("{k}_ms"), json!(v)))
            .chain([
                ("paper_done_s".to_owned(), json!(h.paper_done_secs)),
                ("slot".to_owned(), json!(h.slot)),
            ])
            .collect();
        let mut m = Manifest {
            schema: SNAPSHOT_SCHEMA.into(),
            id: id.clone(),
            name,
            state: SnapshotState::Ready,
            created_at,
            max_age_s,
            expires_at,
            lifecycle: Lifecycle::Ephemeral,
            fingerprint,
            fingerprint_hash: Digest([0; 32]),
            artifacts: Artifacts {
                vmstate: vmstate_digest,
                images: vec![
                    ImageRef {
                        role: ImageRole::Rootfs,
                        path: self.rootfs.path.to_string_lossy().into_owned(),
                        sha256: self.rootfs.sha256,
                        bytes: self.rootfs.bytes,
                        extra: Map::new(),
                    },
                    ImageRef {
                        role: ImageRole::Server,
                        path: image.to_string_lossy().into_owned(),
                        sha256: image_meta.sha256,
                        bytes: image_meta.bytes,
                        extra: Map::new(),
                    },
                ],
                mem: MemArtifact {
                    bytes: hot.bytes,
                    nonzero_bytes: hot.nonzero_bytes,
                    tiers: Tiers {
                        hot: Some(HotTier {
                            kind: self.hot_kind.clone(),
                            path: hot_dst.to_string_lossy().into_owned(),
                            extra: Map::new(),
                        }),
                        disk: None,
                        extra: Map::new(),
                    },
                    extra: Map::new(),
                },
                extra: Map::new(),
            },
            guest: GuestInfo {
                ports,
                server: ServerInfo {
                    kind: r.server.kind.clone(),
                    version: r.server.version.clone(),
                    build: r.server.build,
                    protocol: h
                        .slp
                        .as_ref()
                        .and_then(|s| u32::try_from(s.protocol).ok())
                        .unwrap_or(0),
                    extra: Map::new(),
                },
                java_args: r.java.args.clone(),
                egress: r.network.egress.clone(),
                debug_exec: r.snapshot.debug_exec,
                extra: Map::new(),
            },
            stats,
            extra: Map::new(),
        };
        m.seal()?;
        snapshots::commit(self.store, &staging, &m)?;
        drop(staging_guard.disarm());
        hot_guard.disarm();
        timings.insert("commit".to_owned(), ms_since(t));

        // 10. disk tier
        let disk = if opts.store == propel_proto::api::Store::Disk {
            progress(BuildPhase::Commit, "disk tier (zstd-1 per 2 MiB)".into());
            let d = snapshots::write_disk_tier(self.store, &mut m, &hot_dst)?;
            timings.insert("disk_tier".to_owned(), d.ms);
            m.stats.insert("disk_tier_ms".to_owned(), json!(d.ms));
            snapshots::write_manifest(self.store, &m)?;
            Some(d)
        } else {
            None
        };
        Ok((m, disk))
    }
}

/// Removes an uncommitted hot file and hands its pages back.
struct HotGuard<'a> {
    path: Option<PathBuf>,
    kind: HotKind,
    bytes: u64,
    env: &'a dyn HotEnv,
}

impl HotGuard<'_> {
    fn disarm(mut self) {
        self.path = None;
    }
}

impl Drop for HotGuard<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
            self.env.release(&self.kind, self.bytes);
        }
    }
}

/// Sleeps `d`, waking early (as a failure) on SIGINT/SIGTERM.
fn sleep_checked(d: Duration) -> Result<()> {
    let end = Instant::now() + d;
    loop {
        if boot::stop_requested() {
            return Err(PropelError::Internal("stopped by SIGINT/SIGTERM".into()));
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// `boot.log`: the Paper log up to the snapshot, then the serial console's tail.
fn write_boot_log(path: &Path, paper: &[String], instance_dir: &Path) -> Result<()> {
    let mut f = std::fs::File::create(path).map_err(|e| PropelError::io("write", path, e))?;
    let io = |e| PropelError::io("write", path, e);
    writeln!(f, "# paper").map_err(io)?;
    for l in paper {
        writeln!(f, "{l}").map_err(io)?;
    }
    writeln!(f, "# serial (tail)").map_err(io)?;
    for l in boot::tail(
        &instance_dir.join(crate::fc::config::SERIAL_LOG),
        boot::TAIL_LINES,
    ) {
        writeln!(f, "{}", strip_ansi(&l)).map_err(io)?;
    }
    f.sync_all().map_err(io)
}

#[cfg(test)]
mod tests;
