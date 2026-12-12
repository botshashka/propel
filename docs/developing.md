# Developing Propel, macOS VM Tuning & Known Limitations

Licensed under the Apache License, Version 2.0 (see ../LICENSE-APACHE).

## Repository layout

| Path | What |
|---|---|
| `crates/propel-proto` | Wire types shared by host and guest: host↔guest contract, vsock STEP + control codecs, HTTP API v1 DTOs, error codes |
| `crates/propel-core` | Recipe / lock / manifest schemas, host probe and memory-backing decision, runtime assets, boot/build/restore/volume stacks, `propel serve` daemon |
| `crates/propel-cli` | The `propel` binary (`ppl` alias), including the macOS Lima bridge |
| `crates/propel-guest-init` | Guest PID 1 (static musl): mounts, networking, STEP and control servers, JVM lifecycle |
| `assets/assets.lock.toml` | Pinned runtime inputs (Firecracker, guest kernel, Temurin JDK, Debian base layer by SHA-256) |
| `guest/` | Guest rootfs files, the Gate B guard agent (verbatim sources + committed jar), and the durable-mode flush plugin |
| `lima/` | macOS Lima VM template and daemon install script |
| `examples/` | [`junit-ci`](../examples/junit-ci) (JUnit 5 adapter) and [`api-demo`](../examples/api-demo) (curl + CLI) |
| `.github/actions/setup-propel` | GitHub Action for KVM runners |
| `tests/it/` | KVM integration suite (`kvm-it.yml` and `kvm-acceptance.yml`) |
| `xtask/` | `cargo xtask agent`, `flush-plugin`, `dist`, `lima-dev`, `it --lima` |

## Building & testing from source

```bash
cargo test --workspace
cargo run -p propel-cli -- doctor           # what this host supports, with a fix under every failure
cargo xtask dist                            # static guest init + propel with it embedded → target/dist/<triple>/
sudo target/dist/<triple>/propel setup      # Linux: install runtime assets and the daemon from that build
cargo xtask agent --check                   # verify the guard agent jar rebuilds byte-identically
cargo xtask flush-plugin --check            # verify the durable-mode flush plugin jar rebuilds too
```

On macOS (with `cargo-zigbuild` and `zig` for Linux cross-compilation):

```bash
cargo xtask dist --target aarch64-apple-darwin   # macOS client with the linux-aarch64 daemon embedded
cargo xtask lima-dev                             # build the daemon and install it into propel-vm
cargo xtask it --lima -- build tests/it          # run the KVM integration suite inside propel-vm
```

No JDK is needed for `cargo build`: the guard agent jar is committed and verified against `guest/agent/SHA256` at build time. See [`AGENTS.md`](../AGENTS.md) for architecture details and invariants.

Without systemd on Linux, running `propel` as root automatically starts a session daemon (`propel serve --session --idle-exit 10m`).

## macOS VM tuning (`propel vm`)

On Apple M3+, Propel manages a small Ubuntu 24.04 Lima VM (`propel-vm`, nested KVM, 6 GiB RAM default, auto-poweroff after 30 minutes idle, in-place daemon upgrades once idle). Commands talk over the forwarded Unix socket (`~/.propel/lima/propel-vm/sock/propel.sock`) with no SSH per command; game ports forward to `127.0.0.1:256xx` and the HTTP API to `127.0.0.1:7171` (token in `~/.propel/api-token`) while awake. `propel ls`, `propel kill`, and `propel ping` never wake a sleeping VM.

When you want to override defaults:

- `propel vm config --memory 11GiB` — raise the RAM ceiling for more parallel servers
- `propel vm config --idle-timeout 2h` (or `off`) — change when the VM auto-powers off
- `propel vm stop` / `propel vm start` / `propel vm status` — inspect or control the VM directly
- `propel vm destroy --force` — delete the VM and all snapshots/volumes inside it

## Known limitations (pre-release)

- **JDK `DRBG` `SecureRandom` is not reseeded across clones:** A `SecureRandom.getInstance("DRBG")` instantiated before snapshotting repeats across clones. `/dev/urandom`, `NativePRNG` (Java's default `new SecureRandom()`), and `UUID.randomUUID()` are fresh per clone (verified in IT-9).
- **In-flight spawn cancellation:** Disconnecting an HTTP client mid-`POST /v1/instances` does not cancel the in-flight spawn; pass a `name` or run `propel kill --all` at the end of CI jobs.
- **Admission queuing:** Concurrent spawns are admitted sequentially; 4 parallel JUnit tests (8 servers) measured `api_to_ready` p50 560.9 ms / p95 674.7 ms on AWS.
- **CPU SKU variance:** Warm restores measure 60–90 ms median across typical AWS and Azure GHA runners, up to ~120 ms on slower Azure Xeon Platinum 8573C runners ([`docs/acceptance-v0.1.md`](acceptance-v0.1.md)).
- **Scope:** Snapshots are host-local (cross-host migration and remote S3/R2 paging are planned next). Only volume-backed instances survive daemon restarts.
