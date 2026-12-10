# Propel

Instant, disposable Minecraft (Paper) servers restored from Firecracker microVM snapshots.
`propel build` cold-boots a server from a `propel.toml` recipe and snapshots it; `propel spawn`
restores it in ~100 ms with the guest clock stepped to now; `propel kill` throws it away, exactly
rolled back by construction.

> Pre-release. Status: **M5** (the macOS Lima bridge). On a Linux KVM host, `sudo propel setup`
> installs Firecracker, the guest kernel, a guest root filesystem and systemd's `propel.socket`,
> which starts the root daemon (`propel serve`) on the first request; `propel build` snapshots a
> recipe, `propel spawn` / `reset` / `ls` / `exec` / `logs` / `kill` and `propel snapshots …`
> drive it over `/run/propel/propel.sock` (group `propel`), or over `--host http://HOST:7171`
> with `PROPEL_API_TOKEN`. On an Apple M3 or later (macOS 15+, Lima 2.0+), `propel setup` creates
> the `propel-vm` Lima VM and installs the same daemon inside it; every command then works
> unchanged from macOS. The spec and plan live in [`docs/v0.1-spec.md`](docs/v0.1-spec.md).

## Use

```bash
sudo propel setup                  # runtime assets, propel.socket + propel.service, and you in
                                   # group propel (log in again to use it without sudo)
propel init my-server && cd my-server
propel build                       # bake + snapshot → propel.lock
propel spawn                       # ✓ Spawned … : Minecraft on 127.0.0.1:25600
propel ls; propel exec INSTANCE "say hi" --expect hi; propel kill --all
```

On macOS (`brew install lima` first):

```bash
propel setup                       # one-time, a few minutes: creates propel-vm (Lima, Ubuntu 24.04,
                                   # nested KVM), installs the daemon in it, mirrors its API token
propel init my-server && cd my-server && propel build && propel spawn   # same as on Linux
propel vm status                   # also: vm start | stop | shell | config --cpus/--memory/--disk |
                                   # upgrade | destroy --force
```

Commands reach the daemon through Lima's forward of its socket (`~/.propel/lima/propel-vm/sock/
propel.sock`), with no SSH per command: a stopped VM is started on demand, and a daemon of another
`propel` build is upgraded in place once it is idle. Servers listen on `127.0.0.1:256xx` on the
Mac; the HTTP API is on `127.0.0.1:7171` with the token in `~/.propel/api-token`.

`ppl` is the short name: `sudo ln -s "$(command -v propel)" /usr/local/bin/ppl` (or
`alias ppl=propel`). Every command takes `--json` (the API's own objects, stable for scripts) and
exits with the error's code (`2` in use, `3` daemon unreachable, `7` no capacity, … — see
§5.1 of the spec). Without systemd, the CLI starts `propel serve --session --idle-exit 10m`
itself the first time it is run as root.

## Layout

| path | what |
|---|---|
| `crates/propel-proto` | wire types shared by host and guest: the host↔guest contract (identity, paths, `launch.json`), vsock STEP + control NDJSON codecs, HTTP API v1 DTOs, error codes |
| `crates/propel-core` | recipe / lock / manifest schemas, `recipe_hash` (RFC 8785 JCS), eligibility, `PropelError`, `propel.chunks/v1`, embedded artefacts; host probe, memory-backing decision, runtime assets (`AssetProvider`), `setup` / `doctor` logic; the boot stack (Firecracker API + spawner, netns slots + forwarder, vsock clients, Server List Ping, cold boot) |
| `crates/propel-cli` | the `propel` binary, including the macOS Lima bridge |
| `lima/propel-vm.yaml.tmpl` | the Lima VM template the macOS bridge creates `propel-vm` from (embedded) |
| `crates/propel-guest-init` | guest PID 1 (static musl): mounts, networking, the STEP and control servers, the JVM and its log, the reaper |
| `assets/assets.lock.toml` | every pinned runtime input (Firecracker, kernel, Temurin, Debian base image by digest), embedded into `propel` |
| `guest/rootfs/` | files copied verbatim into the guest root filesystem |
| `guest/agent/` | Gate B guard agent sources (verbatim) + pinned JDK; `guest/propel-guard-agent.jar` is the committed build |
| `xtask/` | `cargo xtask agent`, `cargo xtask dist`, `cargo xtask lima-dev`, `cargo xtask it --lima` |

## Develop

```bash
cargo test --workspace
cargo run -p propel-cli -- version --json
cargo run -p propel-cli -- init my-server
cargo run -p propel-cli -- doctor           # what this host supports, with a fix under every failure
sudo target/dist/<triple>/propel setup      # Linux: install runtime assets (needs a `cargo xtask dist` build)

cargo xtask agent           # rebuild guest/propel-guard-agent.jar with the pinned Temurin (downloaded to .xtask/)
cargo xtask agent --check   # require a byte-identical rebuild (CI: agent-repro)
cargo xtask dist            # static guest init + propel with it embedded → target/dist/<triple>/
```

On a Mac (with `cargo-zigbuild` and `zig` for the Linux cross-build):

```bash
cargo xtask dist --target aarch64-apple-darwin   # the client, with the linux-aarch64 daemon embedded
cargo xtask lima-dev                             # build the daemon and install it into propel-vm
cargo run -p propel-cli -- spawn …               # then talk to it from macOS
cargo xtask it --lima -- build tests/it          # the KVM integration suite, inside propel-vm
```

No JDK is needed to `cargo build`: the agent jar is committed and verified against
`guest/agent/SHA256` at build time.

## License

Propel is open core, split by what you link against:

| part | license |
|---|---|
| the Propel engine, daemon and CLI (`propel-core`, `propel-cli`), the guest init (`propel-guest-init`), the guard agent (`guest/agent/`) and build tooling (`xtask`) | [AGPL-3.0-only](LICENSE) |
| the wire protocol crate (`crates/propel-proto`), `docs/`, the specifications and schemas, and future standalone SDKs, test adapters and GitHub Actions | [Apache-2.0](LICENSE-APACHE) |

Talking to a Propel daemon over its HTTP API or CLI doesn't make your code a derivative work, and
the Apache-2.0 client-side pieces can be embedded anywhere. Commercial licenses for the engine are
available for organizations that need terms other than the AGPL.
