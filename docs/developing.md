# Developing Propel, macOS & Windows VM Tuning & Known Limitations

Licensed under the Apache License, Version 2.0 (see ../LICENSE-APACHE).

## Repository layout

| Path | What |
|---|---|
| `crates/propel-proto` | Wire types shared by host and guest: host↔guest contract, vsock STEP + control codecs, HTTP API v1 DTOs, error codes |
| `crates/propel-core` | Recipe / lock / manifest schemas, host probe and memory-backing decision, runtime assets, boot/build/restore/volume stacks, `propel serve` daemon |
| `crates/propel-cli` | The `propel` binary (`ppl` alias), including the macOS Lima and Windows WSL2 bridges |
| `crates/propel-guest-init` | Guest PID 1 (static musl): mounts, networking, STEP and control servers, JVM lifecycle |
| `assets/assets.lock.toml` | Pinned runtime inputs (Firecracker, guest kernel, Temurin JDK, Debian base layer by SHA-256) |
| `guest/` | Guest rootfs files, the Gate B guard agent (verbatim sources + committed jar), the durable-mode flush plugin, and the [random renewal agent](../guest/renew/README.md) |
| `lima/` | macOS Lima VM template and daemon install script |
| `wsl/` | The Windows distro's daemon install script (`lima/install.sh` with WSL's idle drop-in) |
| `examples/` | [`junit-ci`](../examples/junit-ci) (JUnit 5 adapter) and [`api-demo`](../examples/api-demo) (curl + CLI) |
| `.github/actions/setup-propel` | GitHub Action for KVM runners |
| `tests/it/` | KVM integration suite (`kvm-it.yml` and `kvm-acceptance.yml`) |
| `xtask/` | `cargo xtask agent`, `flush-plugin`, `renew-agent`, `dist`, `lima-dev`, `it --lima` |

## Building & testing from source

```bash
scripts/install-hooks.sh                    # once per clone: the git hooks in .githooks/ (below)
scripts/pre-push.sh                         # what CI checks on a push: privacy, fmt, clippy (+ cross targets), tests, shellcheck
cargo test --workspace
cargo run -p propel-cli -- doctor           # what this host supports, with a fix under every failure
cargo xtask dist                            # static guest init + propel with it embedded → target/dist/<triple>/
sudo target/dist/<triple>/propel setup      # Linux: install runtime assets and the daemon from that build
cargo xtask agent --check                   # verify the guard agent jar rebuilds byte-identically
cargo xtask flush-plugin --check            # verify the durable-mode flush plugin jar rebuilds too
cargo xtask renew-agent --check             # the same for the random renewal agent, and try it out in its JDK
```

On macOS (with `cargo-zigbuild` and `zig` for Linux cross-compilation):

```bash
cargo xtask dist --target aarch64-apple-darwin   # macOS client with the linux-aarch64 daemon embedded
cargo xtask lima-dev                             # build the daemon and install it into propel-vm
cargo xtask it --lima -- build tests/it          # run the KVM integration suite inside propel-vm
```

On Windows the client is built from the Linux daemon it embeds: build the `x86_64-unknown-linux-musl` dist on Linux (the guest init only builds there), then hand it over with the same build id:

```bash
cargo xtask dist --target x86_64-unknown-linux-musl                     # on Linux
PROPEL_LINUX_X86_64=path/to/propel PROPEL_BUILD_ID=<the same id> \
  cargo xtask dist --target x86_64-pc-windows-msvc                      # on Windows → propel.exe
cargo test --workspace --exclude propel-guest-init                      # on Windows
```

From Linux, `cargo-zigbuild clippy --workspace --exclude propel-guest-init --all-targets --target x86_64-pc-windows-gnu -- -D warnings` cross-checks the Windows build (`windows.yml` runs the tests on `windows-latest`).

`scripts/pre-push.sh` runs the checks CI runs on a push, as far as the host can: install `cargo-zigbuild`, `zig`, `shellcheck` and the rustup targets `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl` and `x86_64-pc-windows-gnu` for the cross-target clippy, or pass `--fast` to skip it (`--strict` fails on anything skipped). `scripts/install-hooks.sh` sets `core.hooksPath` to `.githooks/`: before a commit, the privacy check and (when it stages Rust) rustfmt; its message must be a [Conventional Commit](https://www.conventionalcommits.org/) (`scripts/check-commit-msg.sh`, which CI also runs on PR titles); before a push, `pre-push.sh --hook`, which skips the Rust checks when the push changes nothing cargo builds or tests (docs, workflows, scripts). With a warm cache a full run takes under a minute, mostly `cargo test`; `PROPEL_PRE_PUSH_FAST=1` drops the cross-target clippy, and `git push --no-verify` skips the hook once. On Windows the hooks run in Git Bash, and `windows.yml` runs `pre-push.sh` itself. The KVM integration tests aren't in it: run them on a KVM host (`tests/it/run.sh`), or dispatch the affected ones with `gh workflow run kvm-it.yml --ref BRANCH -f only="it15w it17"`.

No JDK is needed for `cargo build`: the jars in `guest/` are committed, each verified against its `SHA256` at build time. Architecture lives in each module's `//!` doc; [`AGENTS.md`](../AGENTS.md) lists the invariants.

Without systemd on Linux, running `propel` as root automatically starts a session daemon (`propel serve --session --idle-exit 10m`).

## Plugins

`propel NAME ARGS…` with a `NAME` that isn't a built-in command runs the program `propel-NAME` with `ARGS` exactly as typed, `--help` and `--json` included. It is looked up next to the `propel` executable first, then on `PATH` (relative entries are skipped). On Windows it is a `.exe`, `.cmd` or `.bat`. Names take ASCII letters, digits, `-` and `_`. `propel dev`, `propel create` and `propel new` run Propel Dev: `propel-dev dev`, `propel-dev create` and `propel-dev create`.

The plugin replaces the `propel` process on Unix, so signals and the exit status are its own; on Windows `propel` waits and exits with its code. Its environment is `propel`'s own plus:

| Variable | Set to |
|---|---|
| `PROPEL_BIN` | The `propel` that started it, to call back into |
| `PROPEL_HOST` | The daemon address, when `--host` (or `PROPEL_HOST`) gave one |
| `PROPEL_JSON`, `PROPEL_QUIET` | `1` when `--json` or `--quiet` came before `NAME`, else unset |
| `PROPEL_VERBOSE` | How many `-v` came before `NAME`, else unset |

## macOS VM tuning (`propel vm`)

On Apple M3+, Propel manages a small Ubuntu 24.04 Lima VM (`propel-vm`, nested KVM, 6 GiB RAM default, auto-poweroff after 30 minutes idle, in-place daemon upgrades once idle). Commands talk over the forwarded Unix socket (`~/.propel/lima/propel-vm/sock/propel.sock`) with no SSH per command; game ports forward to `127.0.0.1:256xx` and the HTTP API to `127.0.0.1:7171` (token in `~/.propel/api-token`) while awake. `propel ls`, `propel kill`, and `propel ping` never wake a sleeping VM.

When you want to override defaults:

- `propel vm config --memory 8GiB` (or more) — raise the RAM ceiling for more parallel servers
- `propel vm config --idle-timeout 2h` (or `off`) — change when the VM auto-powers off
- `propel vm stop` / `propel vm start` / `propel vm status` — inspect or control the VM directly
- `propel vm destroy --force` — delete the VM and all snapshots/volumes inside it

## Windows distro tuning (`propel vm`)

On Windows 11, Propel imports its own WSL 2 distro (`propel`: Canonical's Ubuntu 24.04 WSL rootfs, pinned by SHA-256, cached in `%LOCALAPPDATA%\propel\cache`, its disk in `%LOCALAPPDATA%\propel\wsl`), turns systemd on in its `/etc/wsl.conf`, pipes the embedded Linux daemon in over `wsl.exe`'s stdin and runs `propel setup` there (Firecracker when the distro has `/dev/kvm`, else gVisor). Commands talk to the daemon's TCP listener on `127.0.0.1:7171` (WSL's localhost forwarding) with the token mirrored to `%LOCALAPPDATA%\propel\api-token`. WSL stops a distro nothing holds, so starting it spawns a detached `wsl.exe` session that starts the daemon and lasts exactly as long as it runs: after 30 minutes idle the daemon exits and the distro stops with it. `propel ls`, `propel kill`, and `propel ping` never wake a stopped distro.

- `nestedVirtualization=true` under `[wsl2]` in `%UserProfile%\.wslconfig`, then `wsl --shutdown` — Firecracker instead of gVisor (`propel doctor` shows which runs)
- `memory=12GB` / `processors=8` in the same section — WSL 2 sizes the VM all its distros share (`propel vm config --cpus/--memory/--disk` is refused on Windows)
- `propel vm config --idle-timeout 2h` (or `off`) — change when the distro stops
- `propel vm stop` / `start` / `status` / `shell` — `wsl --terminate propel` and friends, through the bridge
- `propel vm destroy --force` — `wsl --unregister propel` (every snapshot and volume in it) and its directory

## Known limitations (pre-release)

- **Some random generators still repeat across clones:** A restore gives the JVM's generators new seeds (`Random`, `SecureRandom`, `ThreadLocalRandom`, Paper's own; verified in IT-9), and leaves alone those that were given a seed. Not reached are a `SplittableRandom` or another `RandomGenerator` held since before the snapshot, a virtual thread parked then, and Fabric's worlds ([`guest/renew`](../guest/renew/README.md)).
- **In-flight spawn cancellation:** Disconnecting an HTTP client mid-`POST /v1/instances` does not cancel the in-flight spawn; pass a `name` or run `propel kill --all` at the end of CI jobs.
- **Admission queuing:** Concurrent spawns are admitted sequentially; 4 parallel JUnit tests (8 servers) measured `api_to_ready` p50 560.9 ms / p95 674.7 ms on AWS.
- **CPU SKU variance:** Warm restores measure 60–90 ms median across typical AWS and Azure GHA runners, up to ~120 ms on slower Azure Xeon Platinum 8573C runners ([`docs/acceptance-v0.1.md`](acceptance-v0.1.md)).
- **Windows is a preview:** the WSL 2 bridge is tested in CI against a scripted `wsl.exe` and a fake daemon (hosted Windows runners have no WSL 2); its run on real Windows 11 hardware (setup, Firecracker under nested virtualization, idle stop; spec §7.3's M-WSL row) is still pending.
- **Windows is single-user:** the client reaches its daemon on `127.0.0.1:7171`, which on a PC shared by several Windows users any of them can bind while the `propel` distro is stopped (and so receive the API token). Use it on your own PC. Windows on Arm isn't supported (its WSL 2 runs arm64 Linux).
- **Recipes use `/`:** `files[].dest` and `seed_files[].dest` are paths in the Linux server dir, `/`-separated on every host (a `\` is refused, even on Windows). Git for Windows may check text files out with CRLF line ends, which changes their hashes (and `propel.lock`) from a Linux checkout's: a `.gitattributes` with `* -text` (or `eol=lf`) next to a recipe keeps them identical.
- **Scope:** Snapshots are host-local (cross-host migration and remote S3/R2 paging are planned next). Only volume-backed instances survive daemon restarts.
