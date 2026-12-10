# M3b notes: `spawn` / `kill` and memory backing

M3b ships what spec §8 lists for it: the §6.2 backing decision per spawn (with the file-4k and
apple-vz-nested guards), the hugetlb-2m hot tier with dynamic pool growth and worst-case
admission, automatic rehydration of an evicted hot tier from the disk tier, the native
userfaultfd handler behind a `PageSource` seam, and `propel spawn | reset | ls | kill | exec |
logs` over the §6.4 restore sequence: eligibility (`snapshot_stale`, `--rebuild-stale`),
`PUT /snapshot/load` with `resume_vm: true`, the two-phase STEP with host entropy, SLP polled at
1 ms, and the slot forwarder held until ready. `kvm-it.yml`'s `restore` job runs IT-2, 3, 4, 7,
8, 9, 10, 11 and 12 (`tests/it/run.sh`) on two GitHub-hosted KVM runners.

## Where the code differs from the spec text

The spec was updated to match each of these:

- **No daemon yet, so every instance has a holder process.** `propel spawn` starts a detached
  `propel debug hold <instance dir>` per instance. It restores the instance, owns everything the
  daemon will own (VM, slot, forwarder, UFFD thread, cgroup, reservation), holds `holder.lock`
  for its whole life and reports the instance as one JSON line. Liveness is "the lock is held",
  so a holder that died is seen at once: its instance lists as `crashed` and `kill` cleans up
  after it. `kill` sends SIGTERM to the holder (after checking `/proc/<pid>/cmdline` names it and
  the instance dir), waits 10 s for the lock, then SIGKILLs it and cleans up.
- **The backing is decided per spawn** from a quick probe (no pool trial), with the same guards;
  `spawn --memory-backing` overrides it. The daemon decides once at start.
- **The UFFD handler is one thread per instance** that serves its own faults (64 KiB blocks,
  `UFFDIO_ZEROPAGE` for all-zero ones). There is no shared worker pool.
- **`spawn --no-inject-entropy`** turns off the STEP seed, for IT-9's "off" half.
- **Snapshots record where the restore starts:** `stats.snapshot_log_offset` (the Paper log
  offset at the snapshot point, copied into each instance as `log_offset`, so `logs` and IT log
  scans start after the snapshot) and `stats.snapshot_guest_uptime_ms` (the guest's monotonic
  clock just before the pause, for IT-4's nanoTime check).
- **Instances carry more timings:** `load_to_slp` (the acceptance metric), `admit` (slot,
  forwarder, admission and cgroup before the fork) and `warm`; `clock` adds `first_delta_ms` and
  the guest's first post-restore `getrandom` sample `ur0`.

## Decisions M3b made that the spec left open

- **Admission counts promises, not pages.** A hugetlb-2m instance is promised its whole memory in
  2 MiB pages (worst-case private copy-on-write), a uffd-4k one its memory in RAM. What an
  instance still may fault in is its promise minus what it has (anonymous hugepages from
  `/proc/<fc>/numa_maps`, anonymous RAM from `smaps_rollup`). Under `hot.lock` a spawn needs the
  pool (or `MemAvailable − 512 MiB`) to cover its promise plus every live instance's outstanding
  part. Firecracker maps the File backend `MAP_PRIVATE | MAP_NORESERVE`, so the kernel reserves
  nothing for it: without this accounting a burst of spawns could each see a full pool and all
  die faulting later. Pool shrinks (`kill`, hot tier release) keep the outstanding promises.
- **A kill keeps one instance's worth of hugepages.** It hands its reservation back, but the
  pool keeps the departing instance's pages usable for the next spawn instead of shrinking:
  growing the pool by 2 GiB took 250–300 ms of every hugetlb-2m spawn on GHA. At most one
  instance's worth idles after the last kill (the daemon keeps its whole pool until it stops);
  a build's cold boots and `snapshots rm` / `prune` shrink it.
- **A snapshot a live instance restores from is never removed.** `snapshots rm` refuses it
  (`in_use`; `--force` kills its instances first) and `prune` keeps it with a warning.
- **The hot tier follows the backing.** hugetlb-2m needs it on hugetlbfs and file-4k on tmpfs;
  uffd reads either. A hot tier of the other kind is converted (copied, then the old one
  removed) under the snapshot's warm lock; a missing one is rehydrated from the disk tier with
  every chunk verified (a bad chunk is `restore_failed` naming it).
- **`--rebuild-stale`** rebuilds from the stale snapshot's `recipes/<recipe_hash>/recipe.json`
  and `lock.json` (the hash is re-verified), keeping its name, `max_age` and store.
- **`KVM_EXIT_FAIL_ENTRY` is retried once** on a rebuilt slot; `capacity_exhausted` is retried
  only under `--wait-capacity`.

## How the restore ITs work

- **One snapshot** (`tests/it/propel.toml`): Paper 26.3 b273, LuckPerms 5.5.71, PropelProbe,
  `egress = "nat"` with DNS `198.18.0.53`, the probe's `:8123` exposed, and two warmup lines
  (a LuckPerms group, and `probe dns pos.it.test neg.it.test` so the snapshot has a positive and
  a negative lookup behind it).
- **The mock network is on the host**, not in the slot netns: a dummy interface with
  `198.18.0.53` (DNS from `zone.json`, re-read per query; everything outside `it.test` goes to
  1.1.1.1 because the bake resolves through the recipe's nameservers too) and TLS endpoints on
  `.11` / `.12`. A slot reaches it through its NAT route; the test puts an ACCEPT for
  `198.18.0.0/24` ahead of the `PROPEL-INPUT` drop. The zone flips after the build (pos `.10 →
  .14`, neg NXDOMAIN → `.13`), and before each IT-4 restore the leaves are re-issued around the
  restore's target time: the right one valid ±1 h around it, the wrong one expired an hour
  before it.
- **Timer storms** are checked two ways: over each window between samples (excess ≤ 2 runs, min
  gap ≥ 50 ms), and as total runs against the guest's nanoTime since enable, which also catches
  a storm that ended before the first sample.
- **IT-7's steady MSPT** is the median of three 100-tick means taken 10 s after the async chunk
  generation finished; the worst tick is the maximum over every 100-tick window from the bench's
  start. The native baseline runs the same jar, plugins, seed and heap on 2 pinned host CPUs.
