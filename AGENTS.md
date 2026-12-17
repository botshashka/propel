# AGENTS.md

This file provides guidance to coding agents working in this repository.

## What This Is

Propel (`propel`, alias `ppl`) restores disposable Paper Minecraft servers from Firecracker
microVM snapshots. One static Rust binary is both the root daemon (`propel serve`: VMs, hugepages,
UFFD, network slots) and the CLI/HTTP client; macOS and Windows clients run that daemon in a VM
of their own (Lima, a WSL2 distro) through a bridge. Hosts without `/dev/kvm` run the gVisor backend
(`runsc` sandboxes, checkpoint/restore) instead. `docs/v0.1-spec.md` is the authoritative spec and
milestone plan; §8 lists what each milestone must prove.

## Build & Test

```bash
scripts/pre-push.sh [--fast|--strict]                    # CI's push gates locally (privacy, fmt, clippy ×4, tests, shellcheck)
cargo test --workspace                                   # all unit + CLI tests
cargo test -p propel-core recipe::                       # one module
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings   # CI gates
PROPEL_UPDATE_GOLDEN=1 cargo test -p propel-core          # regenerate golden files (review the diff!)
cargo xtask agent [--check]                              # guard agent jar (pinned Temurin, reproducible)
cargo xtask flush-plugin [--check]                       # durable mode's flush plugin jar (same JDK)
cargo xtask renew-agent [--check]                        # the random renewal agent jar (same JDK), checked in that JDK
cargo xtask dist [--target TRIPLE]                       # static guest init embedded into propel
cargo xtask lima-dev / cargo xtask it --lima -- build …  # macOS: daemon into propel-vm / ITs there
cargo xtask mac-smoke                                    # macOS pre-release smoke (upgrade over a hot snapshot, reset, prune)
cargo-zigbuild clippy --workspace --all-targets --target aarch64-unknown-linux-musl -- -D warnings   # and x86_64
cargo-zigbuild clippy --workspace --exclude propel-guest-init --all-targets --target x86_64-pc-windows-gnu -- -D warnings   # Windows cross-check (windows.yml tests on windows-latest)
PROPEL_LINUX_X86_64=… cargo xtask dist --target x86_64-pc-windows-msvc   # on Windows: propel.exe with the linux-x86_64 dist embedded
sudo "$(cargo test -p propel-core --lib --no-run --message-format=json | jq -r 'select(.profile.test) | .executable')" --ignored   # root-only tests (Linux)
PROPEL=… IT=… tests/it/run.sh <build|it2|…|it22|it22net|it14fabric|it21|upgrade|tight|cleanup>   # KVM ITs against propel.service (root; `build` first; see kvm-it.yml); it21 = gVisor (after `setup`, with `--backend gvisor` on a KVM host); tight = a 6 GiB Mac's VM; `percentiles` = the p50/p95/p99 table
PROPEL_CHAOS_SEED=… PROPEL_CHAOS_STEPS=… cargo test -p propel-core hostmodel   # the capacity chaos run over a simulated host (64 seeds × 200 steps by default)
```

Check locally before pushing rather than iterating through GitHub Actions: `scripts/pre-push.sh`
runs every push gate this host can (both Linux musl targets and the Windows target cross-checked
through `cargo-zigbuild`), and KVM-touching changes run on a real KVM host — natively on Linux, or
in a Lima VM with nested virtualization on Apple M3+. Wine is no stand-in for `windows.yml`: it
lets a directory with an open file be renamed, which Windows refuses.

- **A change to runtime behaviour** (what a guest command, an exit, a refusal, a default or a
  timing does) **is grepped for in `tests/it/*.sh` before pushing:** an IT step that relies on the
  old behaviour is updated in the same change.
- **A KVM IT re-run covers only what the change touches:** `gh workflow run kvm-it.yml --ref BRANCH
  -f only="it15w it17"` (the names in `kvm-it.yml`'s `known` list); the full run is for a change to
  the guest payload, the boot path or before a release.
To watch GitHub Actions runs from the shell, run `gh run watch <id>` once per literal run id, never a
`while` / `for id in $ids` loop (zsh does not word-split `$ids`, so the loop never ends).

## Architecture

- **`propel-proto`** — wire types only (serde + serde_json + hex), because it compiles into the
  static guest init. `guest` (the host↔guest contract: fixed identity, paths, devices, the kernel
  cmdline, `launch.json`), vsock port 53 STEP line codec and the hybrid-vsock handshake, port 52
  control NDJSON with its frame budget (`mds_set` pushes the metadata service's state,
  `renew_random` gives the JVM's generators new seeds), `mds`
  (the guest metadata service's contract: port 7172, the 64 KiB cap, `MdsInstance`), `line`
  (bounded line reads), HTTP API v1 DTOs, and
  `ErrorCode` with its HTTP status / CLI exit-code mapping. Types embedding core schemas are
  generic (`Snapshot<M>`, `CreateSnapshotRequest<R>`), so proto never depends on core.
- **`propel-core`** — domain model. `recipe` (strict `propel.toml`; `[server] type =
  "paper@26.3[#273]"` is one string, the old `paper`/`version`/`build` keys are refused with the
  replacement; `ServerType` paper/folia/purpur/fabric (`+loader`)/velocity managed, or a bare
  paper/vanilla/velocity with `jar` or `url` + `sha256` and `seed_files`; `eula` required for
  Minecraft servers and refused for Velocity, `[server.properties]` vs `[server.velocity]`,
  `plugins` vs Fabric's `mods`), `velocity` (the generated `velocity.toml` with Propel's defaults
  and the recipe's table merged over it), `jar` (a minimal zip reader over any `Read + Seek`: Paperclip's
  `download-context`, `patches.list`, `main-class`, bundled `libraries.list`/`versions.list`
  (strict relative paths), Folia's `folia-supported`, `world_hook`: a plugin with `load: STARTUP` or
  a Paper `bootstrapper`, or YAML it can't follow), `paperclip` (Paperclip's patching done
  natively on the host: bsdiff over bzip2, no block inflating past what the output needs, every
  output checked against its listed sha256 and every patch's output on a list; `ensure` patches once per (server,
  vanilla) under `patched/sha256-<key>/` with a `propel.patched/v1` record, `stage` copies the
  tree into an image re-hashing it, a mismatch drops the record), `resolved` (`recipe_hash` =
  sha256 of RFC 8785 JCS of the resolved recipe), `lock` (`propel.lock`), `manifest`
  (`propel.snapshot/v1`), `eligibility` (restore truth table), `chunks` (`propel.chunks/v1`;
  `write_chunks_parallel` compresses on `THREADS` = 4, byte-identical to `write_chunks`;
  `FrameDecoder` reads and checks one frame by position),
  `error::PropelError`, `windows` (the Windows client's requirements: `WinFacts`, `wsl.exe`'s
  UTF-16LE-or-UTF-8 output, `wsl --list --verbose` read by position so a localized state still
  parses, `doctor::windows_report`; tested against `wsl.exe`'s captured bytes in
  `tests/golden/wsl/`). `build.rs` verifies each jar in `guest/` against
  its `SHA256` and embeds it, plus `PROPEL_GUEST_INIT` (zero-byte stub when unset).
  Host side: `probe` (pure `classify` over `HostFacts`; `probe/linux.rs` collects them: KVM
  ioctls, CPUID incl. Hyper-V leaf 0x40000004, DMI, hugepage trial, userfaultfd,
  `kvm.report_ignored_msrs`), `backing` (pure `decide`: auto → hugetlb-2m → uffd-4k → refuse;
  never a silent 4 KiB file backing),
  `assets` (embedded `assets.lock.toml` → `AssetPlan` → `assets_hash`; `LocalBuildProvider`
  downloads with retry + sha256, pulls the OCI base, builds the rootfs with `mke2fs -d`),
  `setup` (group, KVM MSR reports off now and in modprobe.d, `--ci` udev rule, systemd units
  through a `Runner`; `--backend gvisor` writes `serve --backend gvisor` into the unit), `doctor` (checks → report; THP not `always` warns on any nested host, fails on Apple nested KVM), `tool` (the host binaries Propel runs:
  e2fsprogs, `cp`). `fsx` holds the file primitives everything shares: atomic
  `write_atomic` / `write_json` / `publish` (temp sibling + fsync + rename), `remove_any`,
  `RemoveOnDrop`, `lock_file` / `lock_file_shared` / `try_lock` (std's file locks: flock, or
  `LockFileEx` on Windows), `check_no_symlinks`, and the portable shims the Windows client build
  compiles through (`chmod`/`mode_of`/`symlink`/`lchown`, positioned I/O); propel-core and
  propel-cli build and test on `x86_64-pc-windows-msvc` (Unix-only tests are `#[cfg(unix)]`, the
  guest init's testkit a Unix-only dev-dependency), and there the daemon listens on TCP only. `log`
  (`logln!`) is how the daemon logs: one `write(2)` per line to fd 2, never std's stderr lock —
  `main` passes the unlocked `stdout()` / `stderr()`, since a lock held for the run deadlocks
  every other thread's print. Boot stack: `fc` (`api`: Firecracker HTTP over the API socket;
  `config`: the cold-boot call sequence; `spawner`: a dedicated `fc-spawner` thread per
  `Spawner` that forks its VM with PDEATHSIG, `setns`, its own process group and cgroup
  placement; `cgroup`), `net` (`slots`: per-VM netns plans and the isolation rules through a
  `Runner`, plus the slot lock; `forward`: pre-bound `127.0.0.1` port blocks gated idle →
  starting → live, and draining for a zero-kick reset; `groups`: network groups' rules — a proxy
  netns DNATs `172.16.1.<k>:25565` to its backend's slot and accepts only those DNATed
  connections, routes both ways (`proto 201`), and the host `PROPEL-GROUPS` chain (jumped to from
  the top of `PROPEL-FORWARD`, followed by a `pvh+` → `pvh+` drop) accepts the proxy's connections
  and their replies, interface-bound, so a link's removal (its conntrack entries deleted too) cuts
  its open connections; `Groups` is the daemon's in-memory registry,
  attached on ready, detached by the pool's `before_release`, renamed to a reset's or
  checkpoint's successor, forgotten on a kill; a `GateHandle` drives a forwarder's gate
  from outside; the pool's forwarders sniff the game port's handshake (listener 0 only) to track
  `ConnectedPlayer`s and rewrite a transfer's intent 3 → 2; `Sleeping` is the wake-on-join
  gateway: cached status, one coalesced wake per admitted login, held logins replayed or sent a
  Login `Disconnect`), `vsock` (STEP on 53, control on 52: one deadline per call, at most
  `MAX_STALE_FRAMES` stray frames skipped),
  `mc::slp` (Server List Ping), `mc::handshake` (the bounded Handshake + Login Start sniffer, the gateway's own
  answers — `serve_status`, `legacy_status`, `login_disconnect`, `asleep_status` — and
  the console-safe `transfer_host` / `safe_player` / `transfer_command`), `mc::join` (the
  build's warmup join: an offline login as `PropelWarmup` through configuration into Play, at the
  SLP's protocol, compression and Known Packs handled, bounded by one deadline; `PLAY_DWELL` stays
  in Play ≥ 1 s, then until 250 ms of quiet, ≤ 2 s),
  `console` (ANSI stripping for `--expect`), `boot` (server images, readiness,
  `boot::linux::Instance` — a booted VM whose one resource guard tears everything down in order
  on drop). Build stack: `resolve` (Fill v3 for paper/folia/velocity, Purpur v2 (md5 checked,
  sha256 TOFU), Fabric Meta + Maven `.sha256` + Mojang (`resolve::fabric`, `resolve::mojang`),
  custom jars and seeds, Modrinth v2 per loader, url, path, files, world → verified blobs +
  `propel.lock`; a Paperclip's vanilla jar is seeded from its `download-context`, so its bake runs
  with egress none unless a plugin may fetch its libraries; the Modrinth answers of an unlocked
  recipe are asked for beside the server's (`Resolver::ahead`; none after one that failed) and
  taken in recipe order, and a jar whose sha512 the store knows (`Store::lookup_sha512`) is not
  downloaded; `resolve::fetch` queues every blob download and fetches them after the API calls on a pool of 4, in queue order for errors and
  digests, and reads a Paperclip's context through HTTP Range (`Ranged`: the tail, then the
  entry, never a range bigger than asked; a 200 keeps the whole jar; only a Mojang vanilla URL is
  fetched on its word) so its vanilla jar downloads beside it, the context re-read
  from the verified jar (`confirm`); `resolve::plugins` is `POST /v1/plugins/resolve`: remote plugins
  without a recipe, through the same per-jar steps (`modrinth_jar`, `url_jar`), never a local path;
  `resolve::world` is the deterministic tar), `store` (the `$PROPEL_HOME`
  / `/run/propel` layout, content-addressed blobs, snapshot and instance ids, `store.lock`: builds
  and spawns share it, `rm`/`prune`/`warm` take it alone; `run/locks/bake-<key>.lock` makes
  concurrent builds of one image bake it once; `patched/` the patched Paperclips and `worlds/`
  the cached base worlds (`run/locks/patch-<key>.lock`, `world-<key>.lock`; `prune` drops what no
  surviving recipe would reuse, and their `.tmp-` leftovers); `run/warm/<id>.lock` orders preparing a hot tier
  against restores using it; `run/dump/<op>` is a hugetlbfs host's snapshot staging, a tmpfs
  mounted `huge=always` (plain tmpfs where refused) at the daemon's start (after its sweep) and
  required before a hugetlbfs hot tier or a dump, beside `run/shm`, never in it, so small
  files stay small; `verified/` holds image stamps (`prune` drops records whose file is gone or garbled); `last-used` the MRU snapshot), `hugepool` (2 MiB pool arithmetic and sysfs; Propel releases only the
  pages it grew; `files_pages` counts what its own hot files hold: the probe and `backing` credit
  those towards the one-snapshot-plus-one-instance need, so a restart never refuses over its own
  cache), `vm` (the `RunningVm` → `PausedVm` typestate and the
  `Hypervisor` trait; `fc::vm::Firecracker` implements it on Linux; `Hypervisor::backend()` names it;
  `Hypervisor::bake` runs a `during` hook against the running bake VM), `build` (the §5.4 pipeline
  over a `Hypervisor` and `ImageOps`, so unit tests drive it with fakes; `plan` makes an
  `ImagePlan`: a Paper-family server whose Paperclip patches cleanly starts directly
  (`launch.json`'s `java.direct`: `-cp` + its main class, `--enable-native-access` when its
  manifest asks; anything else keeps `-jar`), and with no plugin jar (unless egress `nat` or
  `snapshot.bake = false`), `run_mib` ≥ 256 and no `snapshot.bake = true` skips the bake: a
  `first_start` image (bake key with `"image":"first_start"`, `level-seed` pinned from it unless the recipe sets one) that the snapshot boot starts for the
  first time; otherwise a classic bake, whose world `build::world` caches (`propel.world/v1`,
  keyed by all but the plugins; pre-joined through the bake hook with `warmup_join`; reused only
  with no plugin that can shape a world and every plugin it ran with still present (exactly
  those, when pre-joined; by a single boot only with the recipe's own `level-seed`); a level
  dir the guest made a symlink is never followed); stats
  `image` (`first_start` | `baked`) and `direct_launch`; the bake's egress per type
  (`ResolvedRecipe::bake_offline`), and after a Fabric bake `verify_fabric` checks every library and
  the vanilla jar extracted from the image against the lock; the bake writes the
  default `bukkit.yml` (`connection-throttle: -1`) unless `[[files]]` brings one, and with
  `snapshot.warmup_join` the snapshot boot joins once, waits for `left the game` and has the
  guest `forget_player` before settle and prep), `snapshots` (commit,
  the hot tier in `snapshots::hot` — hugetlbfs through a shared mapping or tmpfs; `scan_pages`
  maps the staging file, skips holes and zero pages and copies on up to 8 threads; `fill_chunks`
  decompresses a disk tier on up to 4 threads straight into the hot file, a tmpfs one leaving
  its all-zero 4 KiB runs unwritten; `preallocate` (`HotEnv::stage`) fallocates a dump's staging
  file at admission, a build's on a thread of its own once its VM is up (`stage_ahead`: waited for
  before the pause, the file's room let go once it is allocated; Firecracker truncates only a file
  of the wrong size; `ENOSPC` refuses with
  `capacity_exhausted`, and a checkpoint then holds only its tmpfs hot tier's room, the file
  holding its own), the disk tier,
  `warm` (`Verify::Full`; a spawn's `ensure_hot` re-warm is `Verify::TrustStamps`:
  `snapshots::stamp` skips re-hashing a server or rootfs image whose dev/inode, size, mtime and
  ctime match what was recorded when it last hashed right — recorded only if unchanged across
  that hash; never for a pull, a push, `snapshots warm` or `prune --verify`), `prewarm_pick` /
  `prewarm` (`serve`'s start: the last used (`mark_used`), else with none recorded the newest, under the tier lock
  taken without waiting), `rm`, `prune` (expired and stale by default; `keep_expired` / `keep_stale`), `ensure_hot`,
  `make_hot_headroom`: a tight `serve` start evicts the oldest idle hugetlbfs hot tiers whose disk
  tier is ready, never a hot-only one; `evict_one`: a running daemon short of room — a spawn, a
  build's VMs or hot tier, a hibernate's or a checkpoint's staging, any `SystemHot::create` —
  drops the oldest idle hot tier of either kind and retries (`instance::with_eviction`), logged;
  never one in `except`, one a live instance maps or one whose tier lock a restore holds),
  `hostfp` (this host's fingerprint: vmm, kernel, CPU
  identity; `vmm.name` is `firecracker` or `gvisor`). gVisor backend (M10b, hosts without KVM):
  `gvisor` (the portable side: `Runtime` from the installed `runsc`, the OCI `config.json` —
  systrap, `--network=sandbox`, `--overlay2=root:memory` over a writable root extracted once per
  image file with `debugfs rdump` (`ensure_root`; keyed by the file's dev/inode/size/mtime too,
  so a re-bake under the same name never reuses a stale root; `launch.json` is read from a root
  without following links, `read_launch`), CAP_DAC_OVERRIDE + CAP_SYS_PTRACE, the CPU quota
  and memory of the VM shape, `cgroupsPath` = the instance cgroup, stdio to files — the inner
  netns `propel-g<n>` (`eth0` 172.16.0.2/30 + the fixed MAC, `gv0` 172.16.0.1/30 in the slot's
  netns), the control guard (host `OUTPUT` rejects non-root connections to `10.201.<n>.2:52`),
  `runsc` arguments: `checkpoint --compression=none`, `restore --background=false`, never
  `--detach` or `--leave-running`) and `gvisor::linux` (bake/boot/restore through `runsc` on the
  `fc-spawner` thread, in the foreground so PDEATHSIG kills the sandbox with it; teardown and
  reconcile delete the container, unmount its `null-netns` bind mounts and the inner netns, and
  a start sweeps `<shm>/gvisor` (each restore's image dir, hard-linked to its hot file); `runsc`
  commands run under a timeout).
  `assets` has a pinned `[gvisor]` per arch (a dated release) with its own `assets_hash`,
  installed under `$PROPEL_HOME/runtime/gvisor/`; `doctor`'s `auto_backend` and the CLI's
  `choose_backend` pick it (KVM, root-only included → Firecracker, else gVisor; `serve::decide`
  refuses with `env_unsupported` when gVisor isn't installed). On gVisor `MemoryBacking::Memfd`
  admits `memory_mib` against `MemAvailable` − 512 MiB less what live sandboxes' own cgroups
  (`anon` + `shmem`) don't hold yet, and the daemon's `SystemHot { admit_ram }` admits a tmpfs
  hot file the same way (on either backend), the guest init runs `PROPEL_MODE=run-gvisor|bake-gvisor` with its
  control server on TCP 52 (the instance dir's `v.sock` is a text file `tcp <addr>:52` that
  `vsock::connect_with` follows; any other port is `env_unsupported`), restores skip STEP, the
  snapshot keeps `artifacts.pages_meta`, `stats.prep_ms` is null, and the supervisor's
  `refuse_on_gvisor` refuses `--clock-offset`, volumes/hibernate/wake (the gateway's wake hook
  and `PUT …/wake` too; `reconcile_gateways` binds none), `snap`, remote tiers (`prune --remote`
  too; `serve --remote-url` refuses to start) and port 52 (at build and at restore) with
  `env_unsupported`. `prune` keeps the other backend's snapshots (`fingerprint.vmm.name`). Restore stack: `pagesource` (the `PageSource` trait a UFFD handler serves from:
  `MappedFile` over the hot tier; `ChunkSource` reads the disk tier in place: a `wake` restores
  from it; both chunked sources share the `PageCache` LRU and the `Telemetry` behind
  `Instance.uffd.disk|remote`, `bytes_before_login` cut at the forwarder's first player,
  `GateHandle::first_joined`), `uffd` (the native
  userfaultfd handler: Firecracker's socket handshake, one thread per instance serving
  `UFFDIO_COPY` / `UFFDIO_ZEROPAGE` by the source's `block_size`, aligned in the memory file:
  64 KiB for the hot tier, a whole 2 MiB chunk for the disk and remote tiers, zero and data
  runs of 64 KiB blocks one ioctl each), `instance` (records, listing and lookup,
  capacity reservations; volume-backed records persist in `$PROPEL_HOME/instances.d`).
  Remote tiers (M8a): `remote` (`RemoteConfig` from `--remote-url` / `PROPEL_REMOTE_*`, path or
  virtual-host addressing, credentials from the environment only; the `RangeGet` / `ObjectStore`
  traits and the layout `<prefix>/snapshots/<fp>/<id>/…`, `<prefix>/leases/<id>/<host_id>`;
  `host_id` in `$PROPEL_HOME/remote-host-id`): `sigv4` (signing, checked against AWS's documented
  vectors), `http::HttpStore` (ureq, a keep-alive pool of 4, Range GET, PUT with
  `x-amz-content-sha256`, HEAD, DELETE, ListObjectsV2; tested against captured S3 responses in
  `tests/golden/s3/`), `mem::MemStore` (in-memory, scripted faults), `chunks::RemoteChunks` (a
  `PageSource` over Range GETs: `FetchPolicy` 3 attempts, a corrupt frame retried once, 2 s
  per request, 50 → 400 ms backoff, a 10 s budget of stalls (each load's wait past 100 ms),
  then `remote_fetch_failed` with the chunk; a `Spill` (an unlinked sparse file) keeps fetched
  frames so each chunk is fetched once; `open` re-fetches a missing index and HEADs `mem.chunks` before any fork), `push`
  (immutable objects, the manifest last, then `tiers.remote` recorded locally), `pull` (an id,
  `<fp>/<id>` or a public URL — that one only with `--trust-publisher` (`trust_publisher`),
  recorded as `tiers.remote.trusted`; verified before the commit; `confine_images` rewrites the
  publisher's image paths to this store's; `--chunks` downloads the disk tier),
  `lease` (5 min TTL, renewed every 60 s, refcounted per snapshot; GC counts one
  pinning for a 5 min clock-skew grace past its expiry; released under its lock), `gc` (remote prune).
  `snapshots::drop_local_memory` drops the hot tier and `mem.chunks` once the remote tier is
  ready (the index stays).
  Volumes: `volume` (`propel.volume/v1` records, `create` = reflink copy of a snapshot's server
  image + one `resize2fs` (a checkpoint refused: its world is in its RAM), `scan` (`ok` + the
  `broken` records it can't read (a volume directory without its record included: `load` says
  `internal`, not `not_found`) + `listing`, why the directory couldn't be listed in full: while
  it isn't `complete`, a lookup by name or prefix, a named create and remote GC fail closed with
  `internal`, and `prune` keeps every hibernate snapshot; `rm_unreadable` is
  `volumes rm ID --force` for one), `volume.lock` (an `in_use` flock, retried for 250 ms; `try_acquire` for a
  caller that must wait outside a lock of its own, the supervisor's table), `Lease` acquire → `advance` →
  `sleep` / `release`, `release_stale`, `rm`), `durable` (the hibernate manifest and `wake_path`:
  restore the committed snapshot if eligible at the volume's generation, else cold-boot), and
  `snapshots::commit_hibernate` (a disk-tier-only `lifecycle: durable` snapshot).
  Capacity (`instance`): `admit_on` / `room_on` are the pure admission rules over a
  `hugepool::PoolSys` (`ensure_usable` writes `hugepages.grown` before it raises
  `nr_hugepages`, and never grows past the RAM 4 KiB guests and sandboxes were promised:
  `grow_leaves_ram`); `instance::linux::check_room` admits a build's VMs, a hibernate's and a
  checkpoint's staging (`RamUse` names what in the refusal, with its unit); `hold_room` /
  `admit_over` hand a reset's or a checkpoint's predecessor's room to its successor under
  `hot.lock`. `hostmodel` (tests only) is a simulated host (RAM, a 2 MiB pool with partial
  grants, tmpfs, hot files) under a real store, driven by seeded chaos steps (build, spawn,
  fault, kill, reset with a build interleaved, snap --fork, hibernate, wake, rm, reboot) that
  check no leak, no overcommit, clean refusals and that no live tier is evicted.
  `instance::linux` is the restore sequence and its lifetime: admission,
  restore, the wait for SLP, then `hold` until a stop or the VM's exit (`crashed`, with the
  logs' tails; its JVM dying included, since the guest then powers off). Daemon (`daemon`): the `Backend` trait is every API operation; `http` is the
  axum router over it (routes, NDJSON streams with keepalives, client disconnect → cancel —
  a build's, and a spawn's (`boot::with_cancel`: its capacity wait ends, what it started is
  killed; a `spawn --volume`'s instance is forgotten, its volume kept),
  `/v1/proxies` → 501, `/v1/networks`), `listen` serves it on the Unix socket (peer credentials logged) and the
  bearer-token TCP listener (at most 256 connections at once, one idle 30 s closed (`TCP_IDLE`: no
  request in flight, nothing written), a 401 closes its connection; the unit sets
  `LimitNOFILE=65536` and `TimeoutStopSec=90` (`setup::STOP_TIMEOUT_SECS`, which a supervisor
  test keeps above a shutdown's worst case with every world's save)), with systemd socket activation, `--idle-exit` and SIGTERM/SIGINT (SIGPIPE ignored: `main` restores its default for the CLI);
  `gate` is the FIFO capacity queue (`--wait-capacity`, priority turns for `reset`), `pool` the
  pre-built slot pool (each slot's `GateHandle` kept, leased or not; slots *kept* by a
  wake-on-join instance across its VMs, grown past `size` up to `--max-asleep` gateways), `handoff` the zero-kick
  reset (drain → `minecraft:transfer` per player, `transfer` on a vanilla dispatcher (`transfer_verb`) → wait → hand the gate off), `disk` the
  background disk-tier jobs (`Placement`: a `propel debug compress` helper process placed by
  `pre_exec` in the `propel/disk` cgroup with `cpu.idle = 1` (`fc::cgroup::IdleCgroup`; threads
  can't join a domain cgroup), else threads at nice 19; 4 threads either way, paused while
  `Restores` counts a restore in flight — `plan()` (from after a rebuild) and a wake hold a
  `Restoring` — by SIGSTOP / SIGCONT of the helper or between pages; `DiskJobs::rush` overrides
  the pause and sets the cgroup's `cpu.idle = 0` until the named jobs end: the supervisor's
  `evict_idle_hot`, short of room with nothing evictable, rushes the idle hot tiers whose disk
  tier is pending when evicting them could cover it (`snapshots::evictable_once_written`), for
  at most `RUSH_WAIT`), `convert` / `sweep` the store-side pieces. `daemon::supervisor` (Linux) is the real backend: one thread per instance
  under `boot::with_cancel`, startup `reconcile`, shutdown back to baseline;
  `daemon::supervisor::durable` is the volume-backed side: `spawn --volume`, `hibernate`
  (flush → prep → pause → snapshot → compress → commit, then the superseded snapshot goes),
  `wake` (concurrent wakes share one `Ctl` report), kill's save (`flush_before_kill`: a failure
  is `flush_failed` and the instance runs on, unless its VM ended meanwhile or `force` — `DELETE …?force=true`, `kill
  --force`; `end_instance` is how a kill, a `--replace` and a forced removal end one, and
  `save_worlds` saves `--replace`'s holders before the spawn's plan or volume), hibernate's
  player count (the forwarder's, else the server's status: `durable::players_online`, none
  answering or no count refuses; players only the server lists get `LEAVE_GRACE` (3 s,
  `durable::players_settled`) to leave its list; the gate is held only once it proceeds, and a plain hibernate
  asks the server once more after the hold), a shutdown saving each world then
  stopping it, the volume routes and the
  reconcile of `instances.d` (non-asleep → `stopped`, stale leases released), and wake on join
  (`gateway`: the kept slot's forwarder `Sleeping` on the status captured at ready and before the
  pause, persisted in the record; `wake_hook` runs `wake` on a thread; `reconcile_gateways`
  re-binds them at start; `PUT …/wake` sets the `WakePolicy`); the start's pre-warm
  (`start_prewarm`: one thread, only if `precheck` admits the hot tier plus one instance, through
  a `SystemHot { evict: false }`; every other restore (wakes, `spawn --volume` and hibernates
  too), build, `rm`, `prune`, `warm`, `volumes rm`, checkpoint and the shutdown `yield_prewarm`
  it, cancelled between chunks, while a restore of its own snapshot joins it uncancelled;
  `serve --no-prewarm`); a checkpoint's `DiskAfter` starts its snapshot's disk tier after the
  successor and forks, or at once on any failure after the commit; `daemon::remote` is the daemon's store (`Remote`: the lease renewer thread, background
  `PushJobs` retried 1 s → 60 s and counted in `busy`, `Health.remote`);
  `daemon::supervisor::remote` is push (`drop_local` refused `in_use` while instances restore
  from it), pull and `prune --remote`; a spawn, reset or wake of a remote-only snapshot opens
  `RemoteChunks` (and its lease) into `SpawnSpec.pages` before admitting or advancing anything,
  and a hibernate with `push` (or `--remote-push-hibernate`) queues a push after its commit.
  `daemon::supervisor::checkpoint`
  is `snap` (`POST …/checkpoint`, rules in the portable `checkpoint` module: names, admission
  sizes, the manifest with its `lineage`): admit under a priority turn, let go once admitted (a
  hugetlbfs hot file created up front; the staging copy and each fork's room held as placeholders,
  an auto name claimed) → the staging file preallocated (`timings.stage`) and, only with
  `--prep` (`CheckpointRequest.prep`, off by default), the guest prepped → reserve the slot →
  `handoff::drain` → a `Job` to the instance's own thread (it holds its clients, waits for 0
  players online, pauses, `snapshot_and_kill`s; refused before the pause it hands the VM back
  `ready`) → hot tier → commit → the successor restored from the new snapshot into the reserved
  slot under a new priority turn (not with `restore_successor: false`) → forks, each taking over its held room → only then the disk
  tier's compression starts. `PUT …/metadata` pushes `mds_set` under
  the supervisor's `mds` lock; the `Recorder` owns an instance's metadata and version (`put`
  never overwrites them, `set_mds` does), and every restore pushes it after STEP, before ready
  (`Arrival` in `instance/linux.rs`); `daemon::fake`
  (feature `testkit`) is a scripted backend for API and CLI tests on any host. A spawn keeps
  `store.lock` (shared) and the hot tier's warm lock until its restores have reported, even while
  queued for capacity, so neither `rm`/`prune` nor a conversion removes what they restore from:
  they get `in_use`.
- **`propel-cli`** — clap tree in `cli.rs`; `lib.rs::run` is the whole program with injected
  stdout/stderr, so CLI tests run in-process. `ctx.rs::Ctx` injects the machine (probe,
  `$PROPEL_HOME`, the run dir, sysroot, runner, HTTP transport, payload, provider); `host.rs` renders
  `doctor` / `setup`. `PROPEL_FAKE_PROBE=<json>` replaces the probe (golden files in
  `propel-core/tests/golden/fake-probe/`, `PROPEL_UPDATE_GOLDEN=1` regenerates them).
  `external.rs` runs plugins: `propel NAME ARGS…` with no built-in NAME is `propel-NAME ARGS…`
  (`dev` / `create` / `new` → `propel-dev dev|create|create`), looked up beside the executable,
  then in `PATH`'s absolute entries, its arguments never parsed; it `exec`s on Unix (Windows waits
  and exits with its code), so nothing may need to run after it, and an in-process test must never
  resolve one (`Ctx::for_tests` finds none: `tests/binary.rs` runs them for real).
  `ping.rs` is `propel ping HOST:PORT|INSTANCE`; `networks.rs` is `propel network
  create|ls|inspect|rm`; `debug.rs` is the hidden `propel debug
  boot|step|exec|logs|control|compress` (`boot` needs Linux + root; `compress` is the disk
  jobs' helper process; the rest only need the instance dir's `v.sock`). `client.rs` is the daemon client: hand-rolled HTTP/1.1 over the Unix socket or
  `--host http://…` (`PROPEL_API_TOKEN`), NDJSON streams, error bodies → `PropelError::Reported`
  (so the exit code is the daemon's), and the `propel serve --session` auto-start for root
  without systemd. `build.rs` uploads the recipe's local inputs (deduped by `HEAD /v1/blobs`),
  streams the build and writes `propel.lock`; `snapshots.rs` and `instances.rs` render
  `snapshots …` (`push [--drop-local]`, `pull [--chunks]`, `prune --remote`; TIER shows
  `remote`) and `spawn|reset|snap|metadata set|ls|kill|exec|logs` (`--metadata` and `metadata set` take `JSON` or `@FILE`); `serve.rs` checks the host (evicting its
  own disk-backed hot tiers when they alone leave too little for an instance) and starts the
  daemon. `--json` prints the API's own object, unchanged. `testkit.rs` runs a fake-backed
  daemon in-process for the CLI tests, and `FakeLima` (a scripted `limactl` that starts and stops
  such a daemon) for the bridge's. macOS (M5): `lima.rs` is the Lima bridge, cross-platform and
  driven through the `Limactl` trait — the embedded template (`lima/propel-vm.yaml.tmpl`;
  `VmShape::nested` turns nested virtualization off on an M1/M2, whose daemon then runs gVisor,
  which doctor warns is unmeasured there), the
  embedded linux-aarch64 `propel` (`PROPEL_LINUX_AARCH64` at build time, a zero-byte stub
  otherwise, which `setup` refuses), `ensure` (health → start a stopped VM → `build_id`
  handshake: an idle daemon of another build is upgraded in place, a busy one refused with
  `version_mismatch` unless the command tolerates it; all but the first step under a client
  flock, so concurrent commands start or upgrade the VM once; a failed `propel.service` ends the
  wait after `Timing::diagnose` with its journal tail) and `setup`; commands then talk to the
  forwarded socket `~/.propel/lima/propel-vm/sock/propel.sock` with no SSH. `Ctx::bridge` is set
  on macOS (and Windows, below); `client::connect` routes through it, and a bridged client drops
  `direct` addresses; `client::connect_awake` (`ls`, `kill`, `ping`) leaves a stopped VM asleep
  (`VmBridge::ensure_awake`). The VM gets 6 GiB by default (`macos::MIN_MEMORY_GIB`, also the least
  `vm config --memory` takes: one 2 GiB guest's pool and snapshot) and sleeps after 30 min
  unused: the `lima-idle.conf` drop-in (`lima/install.sh`, the `INSTALL_SCRIPT` that setup and
  upgrades run, writes it unless one exists, and enables the unit at boot once `setup` wrote it)
  runs `propel serve --idle-exit 30m --idle-poweroff`, and `serve::after_exit` powers off only
  after `listen::ExitReason::Idle`. `bridge.rs` is what the two bridges share: the `VmBridge` trait (the platform's primitives —
  `machine`, `start_vm`, `install`, `mirror_token`, `endpoint`, … — and, as provided methods, the
  flows: `ensure`, `ensure_awake`, the handshake, `wait` with `diagnose`, `upgrade`, `status`),
  `IdleTimeout`, the drop-in helpers and `Payload` (`embedded()` aarch64, `embedded_x86_64()`);
  `lima::Bridge` implements it unchanged, and `Ctx::bridge` is an `Arc<dyn VmBridge>`: Lima on
  macOS, WSL on Windows, `None` on Linux. Windows (M10c): `wsl.rs` is the WSL2 bridge over the
  `Wslctl` trait (`RealWslctl` runs `wsl.exe` with `WSL_UTF8=1`, every command as root through
  `-d propel -u root --exec sh -c`, never a Windows shell; `testkit::FakeWsl` scripts it, its
  daemon behind a fixed loopback `Relay`): `setup` checks `wsl --version` (≥ 2.0; missing →
  `wsl --install --no-distribution`), downloads the pinned Ubuntu 24.04 WSL rootfs
  (`ROOTFS_URL`/`ROOTFS_SHA256`, verified, cached in `%LOCALAPPDATA%\propel\cache`), `wsl --import
  propel %LOCALAPPDATA%\propel\wsl … --version 2`, writes `/etc/wsl.conf` (systemd on;
  `--terminate` when it changed), pipes the embedded linux-x86_64 `propel` (`PROPEL_LINUX_X86_64`)
  in over stdin and runs `wsl/install.sh` (`lima/install.sh` with WSL's `wsl-idle.conf` drop-in —
  `--idle-exit 30m`, no poweroff — after a systemd check; a test holds the two to that). The API is
  the daemon's own `127.0.0.1:7171` listener (WSL's localhost forwarding), its token mirrored to
  `%LOCALAPPDATA%\propel\api-token` (an owner-only DACL: `fsx::chmod`'s private modes) and
  re-mirrored once on a 401. WSL stops a distro no session holds, so `start_vm` spawns a detached
  holder (`HOLD_SCRIPT`: `systemctl start` first, then the lock (`flock -w 10`, one holder at a
  time), then wait while the service is active or getting there; broken away from the caller's
  job) — the daemon's idle exit ends it and WSL stops the distro; a running distro whose daemon
  idled out has it started again (`recover`). The payload is checked against its sha256 in the
  distro (`stage_script`) before `install.sh` runs; `wsl.exe` / `cmd.exe` run from
  `%SystemRoot%\System32` (`windows::system_exe`); a localized `--list` state becomes
  `running`/`stopped`; a failing `--list` is "not set up" only without the distro's
  `ext4.vhdx`. `vm config` refuses a shape (`.wslconfig` sizes WSL2), `vm destroy` is
  `--unregister` plus the distro's directory if empty, doctor adds a Backend row (gVisor warns
  with the `nestedVirtualization=true` hint) and fails Windows on Arm (`WinFacts::native_arch`).
  `vm.rs` is `propel vm start|stop|status|shell|destroy|config|upgrade` over `&dyn VmBridge`
  (`config --idle-timeout DUR|off`; `upgrade --force` reinstalls a daemon that doesn't answer,
  starting a stopped VM, and the install script `reset-failed`s the units before its restart).
- **`propel-guest-init`** — guest PID 1, std + libc + the `propel-proto` wire types (no async
  runtime): mounts (overlay in
  run mode, rw server drive in bake mode), raw-netlink networking (`/etc/hosts` is a link to the
  `/run/hosts` it writes), the STEP server (vsock 53), the
  control server (vsock 52; `forget_player` deletes a player's files under `/srv/server`, its
  fields confined by `propel_proto::control::forget_player_problem`; `flush` asks the
  `propel-flush` plugin to save every world — Fabric: `save-all flush` until `Saved the game`, then `list` as a best-effort tick barrier (2 s);
  Folia and Velocity: unsupported — then `syncfs`es the volume, also when the save fails (a
  `kill --force` keeps what the server finished writing: `server.properties`, rewritten at every
  start, isn't left empty); `shutdown` sends the type's stop
  command), durable mode (`/dev/vdb`, the
  volume, mounted rw at `/srv/server`; `guest/propel-flush.jar` linked into `plugins/` only
  then), the JVM with its log store (an exit the host didn't ask for outside a bake prints its
  `tail` to the console and powers the VM off), `mds` (the metadata service on `127.0.0.1:7172`: a
  thread per connection, at most 16, bounded heads and read timeouts, long polls on a condvar,
  its state mirrored to `/run/propel/metadata.json`), `renew` (asks the renew agent in the JVM,
  `guest/propel-renew-agent.jar`, over `/run/propel-renew.sock`: one connection, one line), and the
  zombie reaper. The `testkit`
  feature is a fake VM serving the real control and STEP code behind Firecracker's hybrid-vsock
  handshake, for host-side tests on any Unix.
- **`xtask`** — `agent` (reproducible jar), `flush-plugin` (the same for
  `guest/propel-flush.jar` from `guest/flush/`, against compile-only Bukkit stubs), `renew-agent` (the same for `guest/propel-renew-agent.jar`
  from `guest/renew/`, whose `check/` it runs in the pinned JDK), `dist` (guest init + propel; for
  `aarch64-apple-darwin` it builds the linux-aarch64 `propel` first and embeds it, with one
  `PROPEL_BUILD_ID` for both; for `x86_64-pc-windows-msvc` it embeds the linux-x86_64 one given in
  `PROPEL_LINUX_X86_64` (else built), no guest init, into `propel.exe`), `lima-dev` (install a fresh daemon into `propel-vm`) and
  `it --lima -- ARGS` (run `tests/it/run.sh` inside `propel-vm`; `tests/it/variants.sh` holds
  IT-22, IT-22d (network) and IT-14-fabric; `tests/it/tight.sh` holds IT-tight (kvm-it.yml's
  `tight-ram`: an mlock balloon leaves ~5.6 GiB, a 3 GiB shm; MemAvailable ≥ 256 MiB, no OOM); `tests/it/gvisor.sh` holds IT-21 (the gVisor
  backend; kvm-it.yml's `gvisor-x64`, forced, and `gvisor-arm64`, auto on a runner without KVM); `tests/it/remote.sh` holds IT-19a/b against
  `tests/it/objstore.py`, a stdlib S3 subset with fault switches in its own netns behind netem; `mac-smoke` is `it --lima --
  mac-smoke`, the macOS pre-release check). CI: `ci.yml` (Linux, KVM ITs
  in `kvm-it.yml`), `macos.yml` (fmt, clippy, tests and a darwin dist smoke test) and `windows.yml`
  (clippy and tests on `windows-latest`; the linux-x86_64 dist built on Ubuntu, embedded into
  `propel.exe` there and smoke-tested).

## Invariants

- **Guard agent sources are byte-identical to Gate B** (`guest/agent/GATE-B.sha256`, checked by
  `xtask agent`). Changing them reopens Gate B.
- **Manifests are forward-compatible:** unknown fields are preserved (`extra`), and v0.2 enum
  values (`lifecycle`, `disk_mode`, `boot_memory`, `state`) parse as `Other(..)` and make a
  snapshot ineligible (`unsupported_snapshot`) — never a parse error, never misread.
- **Recipes are strict:** `deny_unknown_fields` everywhere; `eula` is required and never implied.
- **Identity hashes go through `jcs`**, which refuses integers beyond 2^53.
- **A VM is never resumed in place:** pause → snapshot → kill. `PausedVm` has no resume and
  consumes itself (`tests/typestate.rs` compile-fail cases), and the string for Firecracker's
  in-place resume state must not appear in the codebase.
- **A snapshot is visible only once its `manifest.json` exists**, written last (temp + rename);
  every later change re-commits it the same way, and `rm` removes it first. Everything before
  the commit is owned by a guard, so a failed build leaves only what `prune` removes anyway.
- **The bake key is the image content**: the server, artifacts, properties, the default files
  the bake writes (`bukkit.yml`; their digests are in `recipe_hash` too) and the whole
  `launch.json` (heap, `run_mib`/`tmp_mib`, egress, `debug_exec`, a direct launch's class path)
  plus `assets_hash`, and whether the image is baked or first-started. The VM shape
  (except through a defaulted heap), extra ports and snapshot steps stay out: changing them
  re-snapshots, never re-bakes.
- **Runtime inputs are pinned by sha256** in `assets/assets.lock.toml`, and a mismatch is
  `download_failed` (exit 10) with the file discarded. Changing any pin, the guest payload or
  `rootfs_build` changes `assets_hash`, which invalidates every snapshot built on the old one.
- **The backend never changes a Firecracker host:** `auto` picks Firecracker wherever KVM works,
  and the Firecracker `assets_hash` is computed as before (gVisor has its own). A snapshot
  restores only on its own backend (`fingerprint.vmm.name`), and a gVisor sandbox is never left
  running past its checkpoint (`runsc checkpoint` without `--leave-running`).
- **`--memory-backing file-4k` is refused on `hyperv-nested` and `apple-vz-nested`**: 4 KiB
  copy-on-write there turns into remote TLB flushes (10–44 s stalls) [CF].
- **Every Firecracker (and every foreground `runsc`) is forked on an `fc-spawner` thread**, never a pool thread: PDEATHSIG fires
  when the forking *thread* exits, so killing the process that forked it (the daemon, a debug
  boot) leaves 0 VMs. The pre-exec hook
  never allocates (the process is multi-threaded).
- **Guest identity is fixed** (`172.16.0.2`, `06:00:AC:10:00:02`, CID 3, `tap0`); isolation comes
  from one netns per VM, and the vsock socket is the relative `v.sock` in the instance dir.
- **A guest never opens a connection to the host or another slot** (a network group's proxy →
  backend path aside, below), whatever its egress: the
  netns drops new connections from `tap0` into the slot range, and the host's `PROPEL-FORWARD` /
  `PROPEL-INPUT` chains drop new ones from `pvh+`. `nat` egress reaches the public internet only:
  link-local (cloud metadata), Azure's WireServer, RFC 1918, CGNAT, loopback, `0.0.0.0/8`,
  `192.0.0.0/24`, multicast and `240.0.0.0/4` are dropped (`net::slots::NAT_BLOCKED`).
- **A snapshot a live instance restores from is never removed**: `snapshots rm` refuses it
  (`in_use`; `--force` kills the instances first) and `prune` keeps it.
- **A spawn admits its worst case before it forks**: under `hot.lock`, the hugepage pool (or
  `MemAvailable` − 512 MiB) must cover the new reservation plus what every live instance may
  still fault in. Every pool writer holds `hot.lock`, the doctor's trial included. An instance's
  end hands its reservation back but keeps one instance's worth of grown pages for the next
  spawn or hot tier; a RAM admission that is short without them (`admit_ram`: a build's cold boots,
  a checkpoint's staging copy), `snapshots rm` / `prune`, reconcile and shutdown shrink the pool.
  Growing the pool never takes RAM promised to 4 KiB guests or sandboxes, and the pages Propel
  grew are recorded before the kernel is asked for them (a SIGKILL never leaks them). A build
  admits its bake and snapshot VMs' RAM (the staging copy included), a hibernate its staging
  before the pause, a checkpoint its staging, hot tier and forks before it drains; a refusal
  leaves the instance `ready`. A reset's or a checkpoint's successor takes over its
  predecessor's room, held from before the old VM goes, so nothing admitted meanwhile takes it.
- **Idle exit never cuts work short**: `daemon::busy_with` (every `Backend::busy`) holds the
  daemon up while an instance lives, a build runs or a disk tier is still being written (and the
  supervisor's while a network exists: networks live in memory alone); a
  request's backend call counts as activity until it returns, even after its client left (the
  guard moves into the `spawn_blocking` closure, `http::blocking`); and `--idle-poweroff` powers
  off only after `ExitReason::Idle` and a finished shutdown — never on a signal or an error.
- **Propel's own cache never refuses a start or a request**: the pages its hugetlbfs hot files
  hold count towards the backing's need, and when they alone leave too little for one instance,
  `serve` evicts the oldest idle hot tiers whose disk tier is ready (never a hot-only one, never
  one a live instance or a warm holds); only a host short even counting them exits 8. A running
  daemon does the same for any request short of room (`evict_one`), first finishing the disk
  tiers of idle hot tiers that are still being written when that could cover it
  (`DiskJobs::rush`), so `spawn A; kill A; spawn B` never ratchets a small host out of RAM.
- **A manifest never names a host path:** every `artifacts.images[].path` must be the store's
  own `images/sha256-<key>.ext4` or the rootfs of the snapshot's `assets_hash`
  (`eligibility::image_path_problem`); anything else loads as unusable (never restored, and kept
  by `prune` with a warning, like a schema this build doesn't know),
  never stat'ed or opened, and a pull rewrites the publisher's paths (`confine_images`). A
  public (URL) snapshot is pulled and restored only with `--trust-publisher`, recorded locally
  (`tiers.remote.trusted`), never by the publisher's manifest; a re-pull with it marks it
  trusted, and an untrusted one is never pushed (its tier would become this store's own).
- **A killed instance stays killed:** a reset's or a checkpoint's successor is refused once its
  predecessor was killed (the supervisor's kill tombstones, checked under the table lock).
- **A bridge never trusts its VM's downloads or shells:** the WSL rootfs is pinned by sha256
  (a mismatch is `download_failed`, the file discarded), the daemon piped into the distro is
  checked against its sha256 there, every command Propel runs inside the distro passes its argv
  with `--exec` (no Windows or login shell in between; only an argument-less `vm shell` opens the
  user's login shell), `wsl.exe` is run by its full path, and the mirrored API token is the
  user's alone (`0600`, or an owner-only DACL on Windows). Bridged clients drop `direct`
  addresses on both platforms.
- **Recipe destinations read the same on every host:** `normalize_dest` splits on `/` only and
  refuses a `\`, so a Windows client validates and hashes a recipe exactly as the Linux daemon
  does.
- **Every error is a `PropelError`** with a stable `ErrorCode`; the exit code and HTTP status
  come from the code, never ad hoc.
- **A zero-kick reset never idles a gate it handed off**: with transferable players (1.20.5+,
  protocol ≥ 766) connected, `reset` drains the slot's gate *before* sending
  `minecraft:transfer` (all lines within 500 ms), waits ≤ 500 ms, then `hand_off`s it
  (`Starting`): from `draining` on, the old instance's teardown only `release`s the gate (a no-op
  while handed off), so the reconnects stay held until the new instance takes it (`starting`
  keeps the hand-off across a retry) and goes `live`. A failure drops the `Handoff`, and the
  lapsing `Reserved` idles it under the pool lock: a gate still handed off is idled, never
  leased to another spawn. `reserve` refuses a slot another instance leased since, so a stale
  reset never drains a live instance's gate. No supervisor, pool or instance lock is held while
  it sends or waits; with no transferable player, `reset` pays nothing extra. A login is a player
  only after its guest sent it `JOINED_AFTER` bytes (`Login Start` is unauthenticated), a name
  two sessions claim is never sent, and only a valid player name and a quoted-or-plain host ever
  reach the console.
- **A volume is deleted only by `volumes rm` / `DELETE /v1/volumes/{id}`**: `kill`, a crash, a
  failed hibernate, reconcile and `snapshots rm --force` detach it or stop its instance, never
  remove it. `reset` refuses a volume-backed instance (`durable_ineligible`).
- **Advance before write:** a VM that writes a volume is forked only after `volume.lock` is held,
  `generation += 1`, the lease is taken and `volume.json` is committed. A hibernate snapshot
  records the generation (`fingerprint.disk_generation`) and restores only onto it, so stale RAM
  is never restored onto a disk that moved on: it cold-boots instead.
- **A hibernate commits in order:** the snapshot's `manifest.json`, then `volume.json`, then the
  instance's record, all under a shared `store.lock` taken before the pause; the superseded
  hibernate snapshot is removed only after. A failure before the pause (the flush, a busy store)
  leaves the instance `ready`; one after it, before the commit, leaves it `stopped`, its volume
  intact. A wake refused before its fork leaves an `asleep` instance asleep.
- **A wake-on-join gateway never wakes for a ping, garbage or a refused name**: only a `Login
  Start` the policy admits calls the wake hook, once per wake (later logins join it), and the
  hook never blocks the connection thread. A held login reaches the guest only once it is live,
  its prefix replayed before any guest byte (encryption stays end to end), or gets a Login
  `Disconnect` — never a silent close. A kept slot is leased only by its keeper; `kill` unkeeps
  it (idle), and asleep instances never count as `busy`.
- **A checkpoint admits before it drains:** the hot tier, the staging copy, the forks and their
  slots are admitted (a hugetlbfs hot file created, the staging file preallocated) before the
  slot is reserved or a player is transferred; a shortfall leaves the instance untouched. The staging copy (and a tmpfs hot tier)
  stays held until the hot tier is filled, each fork's room until that fork is admitted. The gate
  turn is held only for the admission and the successor's: never across the guest-paced drain,
  capture or fill. A volume-backed instance is refused
  (`durable_ineligible`). Its VM is paused only once the server lists 0 players online, and is
  never resumed: refused before the pause, the VM is handed back `ready` and its gate let live
  again; failed after it, the dropped `Handoff`/`Reserved` idle the gate, the staging and an
  uncommitted hot file are removed, and the instance is listed `failed`.
- **Only a local re-warm trusts a stamp:** an image is skipped by stamp only by the daemon's own
  re-warm of its own store (`Verify::TrustStamps`); a stamp is recorded only after a matching
  hash and only if the file's stamp did not move during it, and a mismatch forgets it. Chunks are
  always checked against `mem.index.json` as they are decompressed.
- **hugetlb-2m stays the 2 MiB backing:** Firecracker's `huge_pages` is part of a snapshot's
  machine config, so a UFFD-served 2 MiB guest needs snapshots taken from a 2 MiB-booted VM (a
  second format), and UFFD copies per clone where a shared hugetlbfs mapping lets every clone
  share the hot tier's pages; `uffd-2m` is not a backing.
- **No clone shares its siblings' random numbers, and no seeded generator loses its seed:** the STEP
  reseeds the guest's kernel, then `renew_random` has `guest/renew`'s agent reseed the JVM's
  generators that had chosen their own seed (`Random`, `SecureRandom`, `ThreadLocalRandom`,
  Paper's), before the metadata push wakes any plugin and before ready (`Arrival` in
  `instance/linux.rs`, on a thread beside the SLP poll, cancelled with its restore: a retry's VM
  listens on the same `v.sock`). What was given a seed is left alone, and so is a subclass with a
  `setSeed` of its own, which may hide a seeded one (CraftBukkit's chunk generation does).
  Minecraft's are renewed on the server's thread only (`LegacyRandomSource` throws on another), and
  the shared entity generator's one permitted `setSeed` stays a plugin's. A failure is logged,
  never fatal. `guest/renew/README.md` lists what isn't reached.
- **Metadata is pushed, never pulled:** the host sends `mds_set` over vsock 52 (on every restore
  after STEP and before ready, and on `PUT …/metadata`); the guest's service listens on its own
  loopback only, so neither side opens a connection to the other. A failed push fails the
  restore. Versions start at 1 and only grow per instance (a reset's or checkpoint's successor
  is `+1`, its metadata re-read once the instance is frozen: `Live::mds_frozen` refuses a `PUT`
  meanwhile with `in_use`, never loses it — frozen before a reset takes its gate turn, so a push
  in flight to that guest never holds the gate); a restore from a checkpoint or a hibernate
  snapshot starts past the version its guest RAM serves (`lineage.metadata_version`; a wake or
  re-attach pushes `durable::next_metadata_version`), and a failed push still uses its version up.
- **Network groups are the only inter-slot path, and one way:** a group's proxy reaches its
  backends' game port through their service address only (`--ctstate DNAT --ctorigdst
  172.16.1.<k>`, on the host only `pvh<n>` → `pvh<m>`, `10.201.<n>.2` →
  `10.201.<m>.2:25565` and its replies: every other slot-to-slot packet, established or not, is
  dropped); a backend never reaches the proxy or
  another backend, a non-member reaches nobody, and the rules come down before a member's slot
  goes back to the pool. Networks are in memory: a daemon's start and end flush `PROPEL-GROUPS`.
- **A remote snapshot is visible only once its `manifest.json` is in the store**, uploaded after
  every other object; objects are never rewritten (a push skips one already there at its size),
  and a manifest under an id that describes another snapshot is refused, never overwritten. A
  remote tier records the store's endpoint and bucket, never credentials, which come only from
  the daemon's environment.
- **A remote fetch never restores unverified memory:** every chunk is checked against the local
  `mem.index.json` (pinned by `tiers.remote.index_sha256`). A failure before the fork (the
  lease, the index, `mem.chunks`) starts nothing and moves no generation; one after it kills the
  VM — a durable instance is `stopped` and cold-boots on its next wake (never retried from the
  snapshot), an ephemeral one is `crashed` with `remote_fetch_failed` and the chunk.
- **A leased remote snapshot is never collected:** a host paging from one, or pushing it, keeps
  a lease (written before the restore or upload, renewed every 60 s, 5 min TTL, deleted with its
  last user, under its lock); remote GC keeps any snapshot whose lease from any host is within 5
  min (clock skew) of its expiry, re-reads the leases right before it removes one, and keeps a
  volume's committed or a live instance's snapshot here; it deletes a manifest before its
  objects. A failed push never undoes a hibernate: the local disk tier stays authoritative (a
  restart resumes it with `--remote-push-hibernate`).
- **Every server type has its own durability:** Folia (no save to trust) and Velocity (stateless)
  are refused a volume (`durable_ineligible`); Fabric flushes with `save-all flush`; a proxy's
  `reset`/`snap` transfers nobody (its players are kicked).
- **A committed hibernate snapshot is kept:** `snapshots rm` refuses one an `asleep` instance
  wakes from (`--force` leaves it `stopped`), and `prune` (any flag) keeps one a volume's
  `committed_snapshot` or an `asleep` record names, and every one while a volume record is
  unreadable or the volumes can't be listed.

## Public-Repo Privacy Hygiene

This repository and its full history are public. Tracked files and commits must never contain:

- local home directories — a macOS `Users` home, a real Linux home, or a Windows `C:\Users` home
  (generic test fixtures such as `/home/u` are fine);
- real names or personal email addresses — commits are authored as
  `botshashka <65119511+botshashka@users.noreply.github.com>` (repo-local `git config`);
- references to private notes or unpublished research by path or filename (cite results inline
  instead, e.g. "[CF] 44–100 ms").

CI's `privacy` job runs `scripts/privacy-check.sh` over every tracked file and fails on these
patterns; run it before you commit.

## Commit Convention

Use [Conventional Commits](https://www.conventionalcommits.org/). Format: `<type>: <description>`

Types: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `chore`, `ci`, `build`

## Testing Standards

**Aim for 100% coverage on every new module.** Don't declare a feature done until you've audited what's tested. Before claiming completion, walk every public function, every error branch, and every edge case and verify each is exercised by a test. If something isn't covered, either add a test or have a written reason why coverage isn't worth it (e.g. "thin clap wrapper around already-tested logic"). Coverage gaps are a defect, not a tradeoff to defer. The phrase "the tests cover the core" is a smell — list what's NOT covered and decide explicitly.

**External-API clients must be tested against captured real responses, not hand-rolled fixtures.** When testing code that parses output from an external service (Modrinth, Hangar, GitHub releases, Paper API, etc.), the JSON/XML/whatever fixture must come from a real `curl` against the live endpoint, pasted verbatim into the test. Hand-rolled "looks-about-right" fixtures test your assumptions in lockstep with your parser — both can be wrong in the same direction and the test will still pass. Real example: an early `ModrinthClient` parser required `hashes.sha256`, and every test fed it `{"sha256": "..."}` JSON and passed, while real Modrinth responses contain only `sha1` and `sha512` — the entire integration was broken in production despite green tests. Lock the real shape in with at least one golden test per external endpoint, named so it's obviously the source of truth (e.g. `parses real Modrinth response shape`). Hand-rolled fixtures are still fine for edge cases (missing fields, error responses) — but the happy path must be a real captured payload.
