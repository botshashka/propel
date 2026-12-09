# Propel

Instant, disposable Minecraft (Paper) servers restored from Firecracker microVM snapshots.
`propel build` cold-boots a server from a `propel.toml` recipe and snapshots it; `propel spawn`
restores it in ~100 ms with the guest clock stepped to now; `propel kill` throws it away, exactly
rolled back by construction.

> Pre-release. Status: **M2** (guest init, network slots, cold boot) — `propel doctor` checks a
> host, `sudo propel setup` installs Firecracker, the guest kernel and a guest root filesystem,
> the hidden `sudo propel debug boot <server-dir>` cold-boots a Paper server in a microVM (Linux
> with KVM), `propel ping HOST:PORT` speaks Server List Ping, `propel version` / `init` work and
> `propel build` validates recipes locally; everything else reports the milestone that ships it.
> The spec and plan live in [`docs/v0.1-spec.md`](docs/v0.1-spec.md).

## Layout

| path | what |
|---|---|
| `crates/propel-proto` | wire types shared by host and guest: the host↔guest contract (identity, paths, `launch.json`), vsock STEP + control NDJSON codecs, HTTP API v1 DTOs, error codes |
| `crates/propel-core` | recipe / lock / manifest schemas, `recipe_hash` (RFC 8785 JCS), eligibility, `PropelError`, `propel.chunks/v1`, embedded artefacts; host probe, memory-backing decision, runtime assets (`AssetProvider`), `setup` / `doctor` logic; the boot stack (Firecracker API + spawner, netns slots + forwarder, vsock clients, Server List Ping, cold boot) |
| `crates/propel-cli` | the `propel` binary |
| `crates/propel-guest-init` | guest PID 1 (static musl): mounts, networking, the STEP and control servers, the JVM and its log, the reaper |
| `assets/assets.lock.toml` | every pinned runtime input (Firecracker, kernel, Temurin, Debian base image by digest), embedded into `propel` |
| `guest/rootfs/` | files copied verbatim into the guest root filesystem |
| `guest/agent/` | Gate B guard agent sources (verbatim) + pinned JDK; `guest/propel-guard-agent.jar` is the committed build |
| `xtask/` | `cargo xtask agent`, `cargo xtask dist` |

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
