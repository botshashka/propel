# Propel

Instant, disposable Minecraft (Paper) servers restored from Firecracker microVM snapshots.
`propel build` cold-boots a server from a `propel.toml` recipe and snapshots it; `propel spawn`
restores it in well under 100 ms (load → Server List Ping; median 57–82 ms on GitHub's Azure
runners) with the guest clock stepped to now; `propel kill` throws it away, exactly
rolled back by construction. Built for CI: every test gets its own real server, from the same
snapshot, in parallel.

> **v0.1** (pre-release). Linux with KVM (x86_64 or arm64), and macOS on Apple M3 or later through
> a managed Lima VM. The spec and plan: [`docs/v0.1-spec.md`](docs/v0.1-spec.md). Measured
> acceptance on 4 GitHub-hosted runners: [`docs/acceptance-v0.1.md`](docs/acceptance-v0.1.md).

## Quickstart (Linux)

```bash
sudo propel setup                  # runtime assets (Firecracker, guest kernel and rootfs), the
                                   # socket-activated daemon, and you in group `propel`
                                   # (log in again to use it without sudo)
propel init my-server --accept-eula && cd my-server   # a commented propel.toml (the flag
                                   # accepts the Minecraft EULA; it is never implied)
propel build                       # bake + snapshot → propel.lock
propel spawn                       # an instance id and its server on 127.0.0.1:256xx
propel exec INSTANCE "say hi" --expect hi
propel reset INSTANCE              # a fresh copy on the same port
propel kill --all
```

The whole recipe can be three lines ([`docs/recipe.md`](docs/recipe.md) has every field):

```toml
[server]
paper = "26.3#273"
eula = true
```

`ppl` is the short name (`sudo ln -s "$(command -v propel)" /usr/local/bin/ppl`). Every command
takes `--json` (the API's own objects, stable for scripts) and exits with its error's code (`2`
invalid or in use, `3` daemon unreachable, `6` stale snapshot, `7` no capacity, … — see the
[API reference](docs/api-v1.md#error-codes)). Without systemd, the CLI starts
`propel serve --session --idle-exit 10m` itself the first time it runs as root.

## Measured (v0.1 acceptance)

Run [48551738921](https://github.com/botshashka/propel/actions/runs/48551738921) of
`kvm-acceptance.yml`: 4 GitHub-hosted `ubuntu-latest` runners, all Azure (nested KVM under
Hyper-V, 4 vCPU), full counts. Ranges are across the 4 runners.

| spec §7.3 | bar | measured |
|---|---|---|
| warm restore, load → SLP (50× per runner, `hugetlb-2m`) | median ≤ 100 ms, p95 ≤ 160 ms | median **57.5–81.6 ms**, p95 69.1–93 ms |
| API → ready (`POST /v1/instances` → ready) | median ≤ 120 ms | median **66–90 ms** |
| snapshot critical path (bake cached) | ≤ 45 s | **34.3–43.2 s** |
| full cold prepare (bake uncached) | ≤ 120 s | **57.3–76.2 s** |
| UFFD fallback (forced `uffd-4k`) | IT-8 on ≥ 2 Azure runners | 3 of 4: medians 165.7–238.2 ms, and 253.2 ms on one runner. Across 6 runs, 17 of 22 runners met IT-8's 250 ms bar, so this row isn't reliably green yet |
| correctness, MSPT parity, clock step (20/20), 4 in parallel, crash cleanup | IT-1…IT-7, IT-9…IT-12 | all pass on 4/4 runners |

Every row passed in this run and again on the final code (run 48580169043). In another run, one Xeon Platinum 8573C runner measured a
warm-restore median of 119.2 ms, over the 100 ms bar. The report lists every run.

The JUnit example (4 tests at a time, 8 servers) measured `api_to_ready` p50 260.3 ms / p95
726 ms: spawns that arrive together queue for admission.

Every number comes from `kvm-acceptance.yml` artifacts; the per-runner detail, the AWS/Azure split
and the checks behind each row are in [`docs/acceptance-v0.1.md`](docs/acceptance-v0.1.md).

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
propel setup                       # one-time, a few minutes: creates propel-vm (Lima, Ubuntu
                                   # 24.04, nested KVM), installs the daemon in it, mirrors its
                                   # API token to ~/.propel/api-token
propel init my-server --accept-eula && cd my-server && propel build && propel spawn   # as on Linux
propel vm status                   # also: vm start | stop | shell | config | upgrade | destroy
```

Commands reach the daemon through Lima's forward of its socket
(`~/.propel/lima/propel-vm/sock/propel.sock`), with no SSH per command: a stopped VM is started on
demand, and a daemon of another `propel` build is upgraded in place once it is idle. Servers listen
on `127.0.0.1:256xx` on the Mac and the HTTP API on `127.0.0.1:7171`. Nested virtualization costs
latency there (warm restores of ~400 ms are expected); the bridge is for developing and testing on
a Mac, not for latency claims. M1/M2 Macs have no nested virtualization (a gVisor backend is
planned for v0.2).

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
| `guest/` | guest rootfs files and the Gate B guard agent (verbatim sources + committed jar) |
| `lima/propel-vm.yaml.tmpl` | the Lima VM template of the macOS bridge |
| `examples/` | [`junit-ci`](examples/junit-ci) (JUnit 5 adapter) and [`api-demo`](examples/api-demo) (curl + CLI) |
| `.github/actions/setup-propel` | the GitHub Action |
| `tests/it/` | the KVM integration suite (spec §7.2), run by `kvm-it.yml` and `kvm-acceptance.yml` |
| `xtask/` | `cargo xtask agent`, `dist`, `lima-dev`, `it --lima` |

## Develop

```bash
cargo test --workspace
cargo run -p propel-cli -- doctor           # what this host supports, with a fix under every failure
cargo xtask dist                            # static guest init + propel with it embedded → target/dist/<triple>/
sudo target/dist/<triple>/propel setup      # Linux: install runtime assets and the daemon from that build
cargo xtask agent --check                   # the guard agent jar rebuilds byte-identically (CI: agent-repro)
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
