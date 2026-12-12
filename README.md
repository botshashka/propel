# Propel

Instant, disposable Minecraft (Paper) servers restored from Firecracker microVM snapshots.
`propel build` cold-boots a server from a `propel.toml` recipe and snapshots it; `propel spawn`
restores it in ~60–90 ms on typical GitHub Actions runners (load → Server List Ping, median; up to
~120 ms on slower Azure Xeon SKUs) with the guest clock stepped to now; `propel kill` throws it away, exactly
rolled back by construction. Built for CI: every test gets its own real server, from the same
snapshot, in parallel.

> **v0.1** (pre-release). Linux with KVM (x86_64 or arm64), and macOS on Apple M3 or later through
> a managed Lima VM. The spec and plan: [`docs/v0.1-spec.md`](docs/v0.1-spec.md). Measured
> acceptance on 4 GitHub-hosted runners, AWS and Azure: [`docs/acceptance-v0.1.md`](docs/acceptance-v0.1.md).

## Quickstart (Linux)

```bash
sudo propel setup                  # runtime assets (Firecracker, guest kernel and rootfs), the
                                   # socket-activated daemon, and you in group `propel`
                                   # (log in again to use it without sudo)
propel init my-server --accept-eula && cd my-server   # a commented propel.toml (the flag
                                   # accepts the Minecraft EULA; it is never implied)
propel build                       # bake + snapshot → propel.lock
propel spawn                       # ✓ my-server-1   127.0.0.1:25600   74 ms
propel exec "say hi" --expect hi   # the only instance needs no name
propel logs -f                     # its Paper log
propel reset                       # ⟳ a fresh copy on the same port, same name
propel kill                        # ✓ Stopped my-server-1
```

With no arguments, `build` names the snapshot after the directory and `spawn` restores the
`propel.toml` here (else the daemon's only snapshot). Instances are named `<snapshot>-<n>` unless
`--name` says otherwise, and `logs`, `exec`, `ping`, `reset` and `kill` take the only running
instance when none is named; with several, they list the names to choose from. `-v` adds ids,
backing and timings.

`reset` is zero-kick for players on Minecraft 1.20.5+: instead of a Disconnected screen, each
connected player gets vanilla's `minecraft:transfer` back to the address they used, and their
reconnect is held on the same port while the old VM is killed and the new one restored, then
spliced into it. No proxy, plugin, `server.properties` change or re-bake: the forwarder rewrites
the reconnect's transfer intent to a plain login, so Paper's default `accepts-transfers=false`
admits it. Older clients are disconnected as before, and a reset with nobody connected takes the
plain path at no extra cost.

### Persistent worlds (volumes)

A volume keeps a world across instances. `spawn --volume` mounts one read-write as the server
directory, creating it from the snapshot the first time; `hibernate` (alias `sleep`) saves the
world and the server's RAM to disk and frees the VM, and `wake` brings the same instance back
where it left off, its memory paged in on demand:

```bash
propel spawn --volume survival     # a new volume from this snapshot; cold-boots it
propel hibernate survival-1        # ✓ survival-1 asleep: flush → snapshot → compress → commit
propel wake survival-1             # restored from its hibernate snapshot, same ports
propel kill survival-1             # the world stays on the volume
propel spawn --volume survival     # re-attached: cold-boots the saved world
propel volumes ls                  # NAME  SERVER  GEN  SIZE  INSTANCE  HIBERNATE
propel volumes rm survival         # the only way to delete a world
```

An asleep instance holds no VM, slot or RAM and survives a daemon restart. A volume has one writer
at a time; its generation advances before every VM that writes it is forked, so a hibernate
snapshot never restores onto a disk that moved on (it cold-boots instead). `reset` refuses
volume-backed instances.

The whole recipe can be three lines ([`docs/recipe.md`](docs/recipe.md) has every field):

```toml
[server]
type = "paper@26.3#273"
eula = true
```

`ppl` is the short name (`sudo ln -s "$(command -v propel)" /usr/local/bin/ppl`). Every command
takes `--json` (the API's own objects, stable for scripts) and exits with its error's code (`2`
invalid or in use, `3` daemon unreachable, `6` stale snapshot, `7` no capacity, … — see the
[API reference](docs/api-v1.md#error-codes)). Without systemd, the CLI starts
`propel serve --session --idle-exit 10m` itself the first time it runs as root.

## Measured (v0.1 acceptance)

Run [48587886722](https://github.com/botshashka/propel/actions/runs/48587886722) of
`kvm-acceptance.yml`: 4 GitHub-hosted `ubuntu-latest` runners — 1 AWS (Intel Xeon 6975P-C, nested
KVM) and 3 Azure (AMD EPYC 9V74 ×2, EPYC 9V45; nested KVM under Hyper-V), 4 vCPU each, full
counts. Ranges are across the 4 runners.

| spec §7.3 | CI gate | measured |
|---|---|---|
| warm restore, load → SLP (50× per runner, `hugetlb-2m`) | median ≤ 130 ms, p95 ≤ 180 ms | median **59.6–70.2 ms** on Azure, **86.6 ms** on AWS; p95 70.9–94.4 ms |
| API → ready (`POST /v1/instances` → ready) | median ≤ 150 ms | median **67.4–77.4 ms** on Azure, **97.6 ms** on AWS |
| snapshot critical path (bake cached) | ≤ 45 s | **36.1–38 s** |
| full cold prepare (bake uncached) | ≤ 120 s | **62–64.5 s** |
| UFFD fallback (forced `uffd-4k`) | IT-8 median ≤ 300 ms on ≥ 2 Azure runners | 4 of 4: **173–194.2 ms** |
| correctness, MSPT parity, clock step (20/20), 4 in parallel, crash cleanup | IT-1…IT-7, IT-9…IT-12 | all pass on 4/4 runners |

**Typical warm restore is ~60–90 ms on GitHub Actions runners, up to ~120 ms on slower Azure Xeon
SKUs.** Per runner-run medians over all 7 acceptance runs on the v0.1 PR, by CPU: EPYC 9V45
55–64.2 ms, EPYC 9V74 65.1–83.4 ms, EPYC 7763 72.1–81.6 ms, Xeon 6975P-C (AWS) 86.6 ms, Xeon
Platinum 8573C 98.6–119.2 ms. The CI gates are regression gates with headroom over those hosts,
not the claim; §7.3 first set 100 / 160 / 120 ms and 250 ms for IT-8, which the 8573C (119.2 ms)
and 5 of 26 IT-8 runner-runs (up to 286.9 ms, mostly EPYC 7763) missed.

Spawns that arrive together queue for admission: the JUnit example (4 tests at a time, 8 servers)
measured `api_to_ready` p50 560.9 ms / p95 674.7 ms on the AWS runner.

Every number comes from `kvm-acceptance.yml` artifacts; the per-runner and per-CPU detail, the
AWS/Azure split and the checks behind each row are in [`docs/acceptance-v0.1.md`](docs/acceptance-v0.1.md).

### Known limitations (v0.1)

- **The JDK's DRBG `SecureRandom` is not reseeded across clones.** A `SecureRandom.getInstance("DRBG")`
  seeded before the snapshot produces the same stream in every clone; create it after the restore
  when each server needs its own randomness. `/dev/urandom`, `NativePRNG` and `UUID.randomUUID()`
  differ per clone (acceptance IT-9).
- A spawn is not cancelled when its client goes away: the instance it made stays live until it is
  killed. Give spawns a `name` to find them again, or `propel kill --all` at the end of a CI job.
- Parallel spawns are admitted one after another (see above). Only volume-backed instances
  survive a daemon restart (asleep ones as they were, others cold-boot on `wake`); cross-host
  snapshots are not supported yet.

## Use it from tests and CI

- **GitHub Actions:** [`setup-propel`](.github/actions/setup-propel) installs Propel on a KVM runner
  (`ubuntu-latest` has KVM), starts the daemon and exports `PROPEL_API_TOKEN`:

  ```yaml
  - uses: botshashka/propel/.github/actions/setup-propel@v0.1.0
    with:
      version: v0.1.0
  - run: propel build && propel spawn --json
  ```

- **JUnit 5:** [`examples/junit-ci`](examples/junit-ci) is a Testcontainers-style adapter on the
  JDK's `HttpClient` alone: `@PropelTest(snapshot = "junit-ci")` gives each test a fresh server,
  killed after it; 4 tests run at once and the run ends with spawn p50/p95.
- **Any language:** the daemon serves HTTP on `127.0.0.1:7171` with `Authorization: Bearer
  <token>` (in `/var/lib/propel/api-token`, group `propel`) next to its Unix socket
  `/run/propel/propel.sock`. [`examples/api-demo`](examples/api-demo) drives both with `curl`;
  [`docs/api-v1.md`](docs/api-v1.md) is the reference.

## macOS (Apple M3 or later)

```bash
brew install lima
propel setup                       # one-time, a few minutes
propel init my-server --accept-eula && cd my-server && propel build && propel spawn   # as on Linux
```

That is all: Propel manages its Linux runtime for you. Firecracker needs Linux with KVM, so on a Mac
the daemon runs in a small Lima VM (`propel-vm`: Ubuntu 24.04, nested KVM) that you never have to
touch:

- **It starts on demand.** The first `propel build` or `propel spawn` after a break starts it
  (~10–20 s, with a spinner); snapshots come back from its disk.
- **It sleeps when unused.** After 30 minutes with no server, build or command, the daemon shuts
  down cleanly and powers the VM off, so macOS gets all of its memory back. `propel ls` and
  `propel kill` never wake a sleeping VM (nothing can run in it).
- **It stays small.** By default it takes at most 6 GiB of RAM (less on a Mac with under 12 GiB),
  room for two servers at once.
- **It keeps itself current.** A daemon of another `propel` build is upgraded in place once idle.

Commands reach the daemon through Lima's forward of its socket, with no SSH per command. Servers
listen on `127.0.0.1:256xx` on the Mac, and the HTTP API on `127.0.0.1:7171` (token in
`~/.propel/api-token`) while the VM is awake. Nested virtualization costs latency there (warm
restores of ~400 ms are expected); the bridge is for developing and testing on a Mac, not for
latency claims. M1/M2 Macs have no nested virtualization (a gVisor backend is planned for v0.2).

**Advanced: VM settings.** `propel vm config --memory 11GiB` gives more servers room (a spawn
refused for memory says so); `propel vm config --idle-timeout 2h` (or `off`, e.g. for HTTP API
clients) changes when it sleeps; `propel vm stop` puts it to sleep now and `propel vm destroy
--force` deletes it with everything in it. `propel vm status` and `propel doctor` show its state.

## How it works

`propel serve` (root, socket-activated) owns every Firecracker VM, the 2 MiB hugepage pool, the
userfaultfd handlers and one network namespace per slot. `propel build` bakes the server image
inside a VM (Paperclip patches Paper there), boots it read-only with an overlay on guest RAM, runs
the recipe's warmup, waits, and takes a full snapshot. `propel spawn` restores that snapshot into a
pre-built slot, steps the guest's wall clock over vsock (and injects fresh entropy) before any
traffic, and answers once a real Server List Ping does. A VM is never resumed in place: kill and
restore is the only way back to the snapshot, which is what makes rollback exact.

## Layout

| path | what |
|---|---|
| `crates/propel-proto` | wire types shared by host and guest: the host↔guest contract, vsock STEP + control codecs, HTTP API v1 DTOs, error codes |
| `crates/propel-core` | recipe / lock / manifest schemas, host probe and memory-backing decision, runtime assets, the boot, build and restore stacks, the daemon (`propel serve`) |
| `crates/propel-cli` | the `propel` binary, including the macOS Lima bridge |
| `crates/propel-guest-init` | guest PID 1 (static musl): mounts, networking, the STEP and control servers, the JVM and its log |
| `assets/assets.lock.toml` | every pinned runtime input (Firecracker, kernel, Temurin, Debian base image by digest) |
| `guest/` | guest rootfs files, the Gate B guard agent (verbatim sources + committed jar) and the `propel-flush` plugin durable mode loads |
| `lima/` | the macOS bridge's Lima VM template and the daemon install script it (and `xtask lima-dev`) runs |
| `examples/` | [`junit-ci`](examples/junit-ci) (JUnit 5 adapter) and [`api-demo`](examples/api-demo) (curl + CLI) |
| `.github/actions/setup-propel` | the GitHub Action |
| `tests/it/` | the KVM integration suite (spec §7.2), run by `kvm-it.yml` and `kvm-acceptance.yml` |
| `xtask/` | `cargo xtask agent`, `flush-plugin`, `dist`, `lima-dev`, `it --lima` |

## Develop

```bash
cargo test --workspace
cargo run -p propel-cli -- doctor           # what this host supports, with a fix under every failure
cargo xtask dist                            # static guest init + propel with it embedded → target/dist/<triple>/
sudo target/dist/<triple>/propel setup      # Linux: install runtime assets and the daemon from that build
cargo xtask agent --check                   # the guard agent jar rebuilds byte-identically (CI: agent-repro)
cargo xtask flush-plugin --check            # the flush plugin jar too (CI: agent-repro)
```

On a Mac (with `cargo-zigbuild` and `zig` for the Linux cross-build):

```bash
cargo xtask dist --target aarch64-apple-darwin   # the client, with the linux-aarch64 daemon embedded
cargo xtask lima-dev                             # build the daemon and install it into propel-vm
cargo xtask it --lima -- build tests/it          # the KVM integration suite, inside propel-vm
```

No JDK is needed to `cargo build`: the agent jar is committed and verified against
`guest/agent/SHA256` at build time. [`AGENTS.md`](AGENTS.md) has the architecture and invariants.

## License

Propel is open core, split by what you link against:

| part | license |
|---|---|
| the Propel engine, daemon and CLI (`propel-core`, `propel-cli`), the guest init (`propel-guest-init`), the guard agent (`guest/agent/`) and build tooling (`xtask`) | [AGPL-3.0-only](LICENSE) |
| the wire protocol crate (`crates/propel-proto`), `docs/` (including the API and recipe references), the specifications and schemas, the test adapters and examples (`examples/`) and the GitHub Action (`.github/actions/setup-propel`) | [Apache-2.0](LICENSE-APACHE) |

Talking to a Propel daemon over its HTTP API or CLI doesn't make your code a derivative work, and
the Apache-2.0 client-side pieces can be embedded anywhere. Commercial licenses for the engine are
available for organizations that need terms other than the AGPL.
