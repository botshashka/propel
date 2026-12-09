# M1 notes: host probe, assets, `setup` / `doctor`

M1 ships what spec §8 lists for it: the §6.1 host classification, the §6.2 memory-backing
decision, `assets/assets.lock.toml` with every input pinned, `LocalBuildProvider` (Firecracker
v1.18.0, kernel 6.1.155, the trixie-slim OCI pull, Temurin 25.0.5.1+2, and a rootfs built with
`mke2fs -d`), `propel setup [--ci]` (group, udev rule, systemd units, with the daemon stubbed until
M4), `propel doctor [--json]`, and the `GitHubReleaseProvider` stub with its Option 1 docs.
`.github/workflows/m1-verify.yml` checks the exit criteria on two GitHub-hosted KVM runners.

## Where the code differs from the spec text

The spec was updated to match each of these:

- **`AssetProvider` is synchronous.** Nothing in core runs an async runtime yet. Downloads use
  blocking `ureq`, and `setup` runs them on the CLI thread. The M4 daemon will call `ensure` from a
  blocking task. `ensure` takes the resolved `AssetPlan` (the lock for one arch plus the embedded
  guest payload) and returns `(RuntimeAssets, DownloadStats)`. The stats are how the "second run
  downloads nothing" check gets its numbers.
- **The rootfs is named `rootfs/sha256-<hex>.ext4`**, where `<hex>` is the `assets_hash` digest.
  This avoids a `:` in a filename and matches `images/sha256-<hex>.ext4`.
- **What `assets_hash` covers:** the JCS digest of the inputs, which are:
  - every input sha256;
  - the base index, manifest and layer digests;
  - the guest-init, agent and `guest/rootfs/` file digests;
  - the arch;
  - `rootfs_build`.

  URLs, mirrors and the provider id are left out, so adding a mirror or switching to Option 1
  doesn't invalidate any snapshot.
- **The aarch64 kernel pin** comes from the same Firecracker CI S3 object as the x86_64 one
  (`e3544b10…c591`). The cross-check against the Lima `/srv/fc/vmlinux` moves to M5, along with
  the Lima run of the M1 criteria.
- **The OCI base has two sources:** Docker Hub first, then the ECR Public mirror of
  `docker/library/debian`. Both use anonymous Bearer tokens. A digest mismatch fails at once and
  never falls through to the next source.

## Decisions M1 made that the spec left open

- `setup` needs root. It extracts layers as root, so ownership and setuid bits survive without
  fakeroot (for example, `/usr/bin/su` stays `04755 0:0`). Run without root, it exits 8 and names
  the `sudo` command.
- A dev build refuses to install assets before it downloads anything: `env_unsupported: dev build
  without guest init; use cargo xtask dist`. `doctor` shows that state as a warning.
- If `groupadd`, `udevadm` or `systemctl` is missing, setup exits 8 with `env_unsupported`, not an
  internal error.
- `PROPEL_FAKE_PROBE=<json>` swaps the probe for a recorded `HostSnapshot`. This is the IT-12 fake
  probe. The golden files are `crates/propel-core/tests/golden/fake-probe/*.json`, serialized from
  the unit-test fixtures (Azure Hyper-V, AWS KVM, Lima Apple VZ).
- `doctor` grows the hugepage pool only as root, with SIGINT/SIGTERM deferred while it does. It
  needs `2·1024 + 64 = 2112` *free* pages (one hot snapshot plus one 2 GiB instance): pages other
  users already hold don't count, so it grows the pool to `in use + 2112`, reads how many came
  free, and restores the old size. A trial that fails is reported as such, never as "unmeasured".
- `--memory-backing file-4k` is allowed only on `bare-metal` and `kvm-nested` hosts without the
  Hyper-V remote-TLB-flush bit; it is refused everywhere else. `auto` never picks it.

## GitHub-hosted runners (`m1-verify.yml`, commit `9446c8e`)

Two private-repo `ubuntu-latest` runners, each with 2 vCPUs and 7.7 GiB: an Azure AMD EPYC 9V45
on kernel `7.0.0-1020-azure`. Every M1 exit criterion passed on both:

| criterion | runner 1 | runner 2 |
|---|---|---|
| `sudo propel setup --ci` from scratch | 12.25 s wall: 4 downloads, 213 MiB | 12.25 s, same |
| second run (≤ 2 s, no downloads) | 17 ms, 0 downloads, everything `unchanged` | 15 ms, same |
| corrupted kernel pin | exit 10 `download_failed`: "sha256 mismatch … the file was discarded"; the install is untouched | same |
| `doctor --json` vs DMI | `Microsoft Corporation` → `hyperv-nested` | same |
| memory backing (`auto`) | `hugetlb-2m`: the pool grew to 2112/2112 pages and was restored to 0 | same |
| `serve --memory-backing file-4k` | refused, exit 8 | refused, exit 8 |
| unprivileged `doctor` | ok: KVM opens through the udev rule; hugepages and userfaultfd skipped (root only) | same |

`assets_hash` was `sha256:c22478b25382d60debe7012a907e934e49f0f3fef11d7d78c05c888e746e1938` on
both runners, and it matched what `doctor` expects from the binary.

**[VERIFY M1] closed:**
- On both runners, CPUID `0x40000004` EAX = `0x9c0e24` with bit 2 (remote TLB flush recommended)
  set.
- The kernel log agrees: `[0.000000] Hyper-V: Using hypercall for remote TLB flush`.
- This adds a third real EAX value to the two from the earlier gates (`0x140c2c` AMD, `0x1e4e24`
  Intel), and bit 2 is set in all three. The unit tests now include it.
- So GitHub's Azure runners are exactly the [CF] stall host. `auto` picks 2 MiB hugepages there,
  and `file-4k` is refused.

## Local end-to-end (aarch64, Docker, fake Lima probe)

These numbers come from a real `propel setup --ci --json` in `rust:1-trixie`, as root, with the
`lima-apple-vz` fake probe. Docker has no KVM.

| | |
|---|---|
| first run | 23.2 s wall: 4 downloads, 186 MiB (Firecracker tgz, kernel, Temurin, 1 Debian layer) |
| second run | 0.054 s, 0 downloads, `fresh: false`; group, udev rule and units `unchanged`, nothing reloaded |
| rootfs | 619 MiB sparse image, 404 MiB used, `e2fsck -fn` clean; `/sbin/propel-guest-init` 0755, `/etc/resolv.conf` → `/run/resolv.conf`, `java.security.override` holds both TTL=0 lines |
| `doctor` | `apple-vz-nested`, THP `always`, memory backing `hugetlb-2m`, assets `installed` |

## Coverage

`cargo llvm-cov` on Linux, as root, without KVM. Line coverage of the new modules:

| module | lines |
|---|---|
| `backing.rs`, `probe.rs`, `assets/oci.rs`, `assets/github.rs` | 100% |
| `doctor.rs`, `assets.rs`, `assets/download.rs`, `assets/installed.rs`, `setup.rs`, `propel-cli/src/host.rs` | 99% |
| `assets/local.rs` | 92% |
| `assets/rootfs.rs` | 89% |
| `macos.rs` | 89% |
| `probe/linux.rs` | 53% |

These lines are not covered by unit tests, on purpose:

- **`probe/linux.rs`:**
  - the KVM ioctl, CPUID and hugepage-trial branches need `/dev/kvm` and a real hypervisor;
  - `m1-verify.yml` runs them on the GitHub KVM runners;
  - the unit tests cover everything that interprets the probe's results (`classify`, `decide`,
    the doctor checks) through fixtures taken from real runner values.
- **`macos.rs` `collect()`:** shells out to `sysctl`, `sw_vers` and `limactl`, so it runs on macOS
  only, in the darwin CI job. The parsers it feeds are fully tested.
- **I/O-failure `?` arms** in `local.rs`, `rootfs.rs`, `installed.rs` and `setup.rs`: a failing
  `open`, `flock`, `lchown` or `write` on a path the test itself created. Reaching them would need
  fault injection on the filesystem.
