# AGENTS.md

This file provides guidance to coding agents working in this repository.

## What This Is

Propel (`propel`, alias `ppl`) restores disposable Paper Minecraft servers from Firecracker
microVM snapshots. One static Rust binary is both the root daemon (`propel serve`: VMs, hugepages,
UFFD, network slots) and the CLI/HTTP client. `docs/v0.1-spec.md` is the authoritative spec and
milestone plan; §8 lists what each milestone must prove.

## Build & Test

```bash
cargo test --workspace                                   # all unit + CLI tests
cargo test -p propel-core recipe::                       # one module
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings   # CI gates
PROPEL_UPDATE_GOLDEN=1 cargo test -p propel-core          # regenerate golden files (review the diff!)
cargo xtask agent [--check]                              # guard agent jar (pinned Temurin, reproducible)
cargo xtask dist [--target TRIPLE]                       # static guest init embedded into propel
cargo-zigbuild clippy --workspace --all-targets --target aarch64-unknown-linux-musl -- -D warnings   # and x86_64
sudo "$(cargo test -p propel-core --lib --no-run --message-format=json | jq -r 'select(.profile.test) | .executable')" --ignored   # root-only tests (Linux)
PROPEL=… IT=… tests/it/run.sh <build|it2|it3|…|cleanup>   # restore ITs (KVM host, root; `build` first; see kvm-it.yml)
```

Check locally before pushing rather than iterating through GitHub Actions: cross-check both Linux
musl targets (`cargo zigbuild` / Linux clippy) from any host, and run KVM-touching changes on a
real KVM host — natively on Linux, or in a Lima VM with nested virtualization on Apple M3+.
To watch GitHub Actions runs from the shell, run `gh run watch <id>` once per literal run id, never a
`while` / `for id in $ids` loop (zsh does not word-split `$ids`, so the loop never ends).

## Architecture

- **`propel-proto`** — wire types only (serde + serde_json + hex), because it compiles into the
  static guest init. `guest` (the host↔guest contract: fixed identity, paths, devices, the kernel
  cmdline, `launch.json`), vsock port 53 STEP line codec and the hybrid-vsock handshake, port 52
  control NDJSON with its frame budget, `line` (bounded line reads), HTTP API v1 DTOs, and
  `ErrorCode` with its HTTP status / CLI exit-code mapping. Types embedding core schemas are
  generic (`Snapshot<M>`, `CreateSnapshotRequest<R>`), so proto never depends on core.
- **`propel-core`** — domain model. `recipe` (strict `propel.toml`), `resolved` (`recipe_hash` =
  sha256 of RFC 8785 JCS of the resolved recipe), `lock` (`propel.lock`), `manifest`
  (`propel.snapshot/v1`), `eligibility` (restore truth table), `chunks` (`propel.chunks/v1`),
  `error::PropelError`. `build.rs` verifies `guest/propel-guard-agent.jar` against
  `guest/agent/SHA256` and embeds it, plus `PROPEL_GUEST_INIT` (zero-byte stub when unset).
  Host side: `probe` (pure `classify` over `HostFacts`; `probe/linux.rs` collects them: KVM
  ioctls, CPUID incl. Hyper-V leaf 0x40000004, DMI, hugepage trial, userfaultfd,
  `kvm.report_ignored_msrs`), `backing` (pure `decide`: auto → hugetlb-2m → uffd-4k → refuse;
  never a silent 4 KiB file backing),
  `assets` (embedded `assets.lock.toml` → `AssetPlan` → `assets_hash`; `LocalBuildProvider`
  downloads with retry + sha256, pulls the OCI base, builds the rootfs with `mke2fs -d`),
  `setup` (group, KVM MSR reports off now and in modprobe.d, `--ci` udev rule, systemd units
  through a `Runner`), `doctor` (checks → report), `tool` (the host binaries Propel runs:
  e2fsprogs, `cp`). `fsx` holds the file primitives everything shares: atomic
  `write_atomic` / `write_json` / `publish` (temp sibling + fsync + rename), `remove_any`,
  `RemoveOnDrop`, `lock_file` / `lock_file_shared` (flock) and `check_no_symlinks`. Boot stack: `fc` (`api`: Firecracker HTTP over the API socket;
  `config`: the cold-boot call sequence; `spawner`: a dedicated `fc-spawner` thread per
  `Spawner` that forks its VM with PDEATHSIG, `setns`, its own process group and cgroup
  placement; `cgroup`), `net` (`slots`: per-VM netns plans and the isolation rules through a
  `Runner`, plus the slot lock; `forward`: pre-bound `127.0.0.1` port blocks gated idle →
  starting → live), `vsock` (STEP on 53, control on 52), `mc::slp` (Server List Ping),
  `console` (ANSI stripping for `--expect`), `boot` (server images, readiness,
  `boot::linux::Instance` — a booted VM whose one resource guard tears everything down in order
  on drop). Build stack: `resolve` (Fill v3, Modrinth v2, url, path, files, world → verified
  blobs + `propel.lock`; `resolve::world` is the deterministic tar), `store` (the `$PROPEL_HOME`
  / `/run/propel` layout, content-addressed blobs, snapshot and instance ids, `store.lock`: builds
  and spawns share it, `rm`/`prune`/`warm` take it alone; `run/locks/bake-<key>.lock` makes
  concurrent builds of one image bake it once; `run/warm/<id>.lock` orders preparing a hot tier
  against restores using it), `hugepool` (2 MiB pool arithmetic and sysfs; Propel releases only the
  pages it grew), `vm` (the `RunningVm` → `PausedVm` typestate and the
  `Hypervisor` trait; `fc::vm::Firecracker` implements it on Linux), `build` (the §5.4 pipeline
  over a `Hypervisor` and `ImageOps`, so unit tests drive it with fakes), `snapshots` (commit,
  the hot tier in `snapshots::hot` — hugetlbfs through a shared mapping or tmpfs — the disk tier,
  `warm`, `rm`, `prune`, `ensure_hot`), `hostfp` (this host's fingerprint: vmm, kernel, CPU
  identity). Restore stack: `pagesource` (the `PageSource` trait a UFFD handler serves from:
  `MappedFile` over the hot tier; `ChunkSource` reads the disk tier in place, the tested seam
  for remote chunks, not yet wired to a restore), `uffd` (the native
  userfaultfd handler: Firecracker's socket handshake, one thread per instance serving
  `UFFDIO_COPY` / `UFFDIO_ZEROPAGE` by aligned 64 KiB block), `instance` (records, listing and lookup,
  capacity reservations, the holder report). `instance::linux` is the restore sequence and its
  lifetime: until the daemon exists, every instance is a detached `propel debug hold` process
  that owns its VM, slot, forwarder, UFFD handler, cgroup and hugepage admission, holds
  `holder.lock` while alive, and keeps a `crashed` record when its VM dies; `kill` signals it and
  cleans up after one that died. A spawn keeps `store.lock` (shared) and the hot tier's warm
  lock until its holders have reported, so neither `rm`/`prune` nor a conversion removes what
  they restore from.
- **`propel-cli`** — clap tree in `cli.rs`; `lib.rs::run` is the whole program with injected
  stdout/stderr, so CLI tests run in-process. `ctx.rs::Ctx` injects the machine (probe,
  `$PROPEL_HOME`, the run dir, sysroot, runner, HTTP transport, payload, provider); `host.rs` renders
  `doctor` / `setup`. `PROPEL_FAKE_PROBE=<json>` replaces the probe (golden files in
  `propel-core/tests/golden/fake-probe/`, `PROPEL_UPDATE_GOLDEN=1` regenerates them).
  `ping.rs` is `propel ping HOST:PORT|INSTANCE`; `debug.rs` is the hidden `propel debug
  boot|step|exec|logs|control|hold` (`boot` and `hold`, the instance holder, need Linux + root;
  the rest only need the instance dir's `v.sock`).
  `build.rs` runs `propel build` in-process (Linux + root + installed assets) and writes
  `propel.lock`; `snapshots.rs` is `propel snapshots ls|inspect|rm|prune|warm` over the store;
  `instances.rs` is `spawn|reset|ls|kill|exec|logs` (the backing is decided per spawn from a
  quick probe, guards included; `auto` follows the snapshot's hot tier, which the host's
  measured decision put there).
- **`propel-guest-init`** — guest PID 1, std + libc + the `propel-proto` wire types (no async
  runtime): mounts (overlay in
  run mode, rw server drive in bake mode), raw-netlink networking, the STEP server (vsock 53), the
  control server (vsock 52), the JVM with its log store, and the zombie reaper. The `testkit`
  feature is a fake VM serving the real control and STEP code behind Firecracker's hybrid-vsock
  handshake, for host-side tests on any Unix.
- **`xtask`** — `agent` (reproducible jar) and `dist` (guest init + propel).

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
- **The bake key is the image content**: the server, artifacts, properties and the whole
  `launch.json` (heap, `run_mib`/`tmp_mib`, egress, `debug_exec`) plus `assets_hash`. The VM shape
  (except through a defaulted heap), extra ports and snapshot steps stay out: changing them
  re-snapshots, never re-bakes.
- **Runtime inputs are pinned by sha256** in `assets/assets.lock.toml`, and a mismatch is
  `download_failed` (exit 10) with the file discarded. Changing any pin, the guest payload or
  `rootfs_build` changes `assets_hash`, which invalidates every snapshot built on the old one.
- **`--memory-backing file-4k` is refused on `hyperv-nested` and `apple-vz-nested`**: 4 KiB
  copy-on-write there turns into remote TLB flushes (10–44 s stalls) [CF].
- **Every Firecracker is forked on an `fc-spawner` thread**, never a pool thread: PDEATHSIG fires
  when the forking *thread* exits, so killing the process that forked it (an instance's holder,
  a build, a debug boot) leaves 0 VMs. The pre-exec hook
  never allocates (the process is multi-threaded).
- **Guest identity is fixed** (`172.16.0.2`, `06:00:AC:10:00:02`, CID 3, `tap0`); isolation comes
  from one netns per VM, and the vsock socket is the relative `v.sock` in the instance dir.
- **A guest never opens a connection to the host or another slot**, whatever its egress: the
  netns drops new connections from `tap0` into the slot range, and the host's `PROPEL-FORWARD` /
  `PROPEL-INPUT` chains drop new ones from `pvh+`.
- **A snapshot a live instance restores from is never removed**: `snapshots rm` refuses it
  (`in_use`; `--force` kills the instances first) and `prune` keeps it.
- **A spawn admits its worst case before it forks**: under `hot.lock`, the hugepage pool (or
  `MemAvailable` − 512 MiB) must cover the new reservation plus what every live instance may
  still fault in. Every pool writer holds `hot.lock`, the doctor's trial included. `kill` hands
  its reservation back but keeps one instance's worth of grown pages for the next spawn; a
  build's cold boots and `snapshots rm` / `prune` shrink the pool.
- **Every error is a `PropelError`** with a stable `ErrorCode`; the exit code and HTTP status
  come from the code, never ad hoc.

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
