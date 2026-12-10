# Propel v0.1 acceptance report

Licensed under Apache-2.0, like the rest of `docs/`.

This report covers spec §7.3, measured by [`kvm-acceptance.yml`](../.github/workflows/kvm-acceptance.yml)
on 4 GitHub-hosted `ubuntu-latest` runners at the same time. **Every number below comes from that
workflow's downloaded artifacts:**

- `acceptance-runner-N/meta.txt` and `acceptance.json`;
- `acceptance-gate/gate.json`;
- `examples-output/`.

Times are in milliseconds unless marked otherwise. The tables round them to 0.1 ms, or 0.1 s for
seconds. MSPT values are shown exactly as recorded. The tables were generated from the artifacts by
script, not typed in by hand.

## Result: §7.3 passed on two runs, and is not reliably green yet

**Run 48551738921, the run this report is built on, passes every §7.3 row on 4 runners.** So does
run [48580169043](https://github.com/botshashka/propel/actions/runs/48580169043), on `699dc84`:
the PR's last code change, with the daemon token fix and the setup-propel changes.

The other runs on this PR are covered [below](#all-runs-on-this-pr). Two rows sit at their bars on
some GitHub hosts:

- **warm restore**: a Xeon Platinum 8573C runner measured a **119.2 ms** median in one run, over
  the 100 ms bar, and 98.6 ms in another;
- **UFFD fallback**: IT-8 met its 250 ms median on 17 of 22 runner-runs.


| | |
|---|---|
| run | [**48551738921**](https://github.com/botshashka/propel/actions/runs/48551738921) (`pull_request`, full counts), conclusion **success**, `gate` job included |
| commit | PR #3 head **`b53f6c39202e3dfe1088dd42b531978082a95fa9`**, built and tested as GitHub's merge commit `e668ead8236f0fb5fe34e9cf00ac57c133ea19d2` onto `main` |
| binary | `propel 0.1.0 build e668ead8236f`, `x86_64-unknown-linux-musl`, built once by the `build` job and installed on every runner through `./.github/actions/setup-propel` (`binary-path`) |
| `assets_hash` | `sha256:92b2ce33b4ec91c9546adb718f203348eb2f608a9f4c4698e96329e9522bbb25` (the same on all 4 runners) |
| earlier run | [48544930287](https://github.com/botshashka/propel/actions/runs/48544930287) on `2b56ef3` (merge `e2142c19`, build `e2142c19d0e0`, same `assets_hash`). Its result is under [Earlier run](#earlier-run-48544930287) |

### The cloud split

**All 4 runners were Azure, in both runs reported here.** DMI reported
`sys_vendor: Microsoft Corporation` and `product_name: Virtual Machine`, and `lscpu` reported
hypervisor vendor `Microsoft`. GitHub decides where `ubuntu-latest` runs, so these numbers describe
Azure's nested KVM under Hyper-V. **They say nothing measured about AWS.**

One later run drew an AWS runner. It installed Propel, but never measured anything
([below](#run-48559119398-f26e9cc)).

The runners came from three CPU models in this run, plus a Xeon in the earlier run:

- AMD EPYC 9V74 and EPYC 9V45, one runner each;
- AMD EPYC 7763, two runners;
- Intel Xeon Platinum 8573C, in the earlier run.

All had 4 vCPU and a `MemTotal` of about 16.4 GB.

### §7.3, row by row

The ranges below span the 4 runners of run 48551738921. `tests/it/gate.sh` checks each row from
the runners' `acceptance.json` (artifact `acceptance-gate`).

| criterion | bar | measured | verdict |
|---|---|---|---|
| Correctness | IT-1…IT-6, IT-9…IT-12 green on every runner | all of them passed on 4/4 runners, as did "nothing left" after the suite | ✅ |
| **Warm restore** (`hugetlb-2m`, 50×) | load→SLP median ≤ 100 ms per runner, p95 ≤ 160 ms | median **57.5–81.6 ms**, p95 69.1–93 ms, 50 restores per runner, every one ladder-clean. One Xeon 8573C runner measured 119.2 ms in a later run ([below](#warm-restore-on-a-xeon-platinum-8573c)) | ✅ here, ⚠️ across runs |
| API → ready | median ≤ 120 ms per runner | median **66–90 ms** (p95 80.4–102.5 ms) | ✅ |
| Tick stability | IT-7 on every runner | 4/4 on hugetlb-2m; also 4/4 on uffd-4k | ✅ |
| Clock | IT-4 20/20 on ≥ 1 runner | runner 1: 10 × +24h and 10 × +30d, each with a 60 s watch. Runners 2–4 ran 3 + 3 with 20 s watches | ✅ |
| Parallel | IT-5 on every runner | 4/4: 4 concurrent instances ladder-clean, then the chunk-gen bench, and a 5th spawn refused with `capacity_exhausted` | ✅ |
| Prepare | snapshot critical path ≤ 45 s; full cold prepare (bake uncached, assets cached) ≤ 120 s | critical path **34.3–43.2 s**; cold prepare **57.3–76.2 s** | ✅ |
| UFFD fallback | IT-8 on ≥ 2 Azure runners | passed on **3** Azure runners (medians 165.7, 185.7 and 238.2 ms). It missed its 250 ms bar on runner 2 (EPYC 7763) at **253.2 ms**. **Not reliably green:** 17 of 22 runner-runs across 6 runs ([below](#it-8-the-forced-uffd-daemon-sits-at-its-250-ms-bar)) | ✅ here, ⚠️ across runs |
| macOS bridge (manual, a maintainer's Apple M3) | `propel setup` from scratch → `prepare` → 20 × `spawn`/`ping` → `kill`; 0 new `ssh`; warm spawn median recorded | **Pending:** the maintainer verifies this before tagging ([below](#macos-bridge-manual-row)) | ⏳ |

## Per-runner results (run 48551738921)

### Runners

| runner | cloud (DMI) | CPU | vCPU | RAM | kernel | image |
|---|---|---|---|---|---|---|
| 1 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | AMD EPYC 9V74 80-Core Processor | 4 | 16366632 kB | 7.0.0-1020-azure | ubuntu26 20261129.15.1 |
| 2 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | AMD EPYC 7763 64-Core Processor | 4 | 16366596 kB | 7.0.0-1024-azure | ubuntu26 20261207.23.1 |
| 3 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | AMD EPYC 7763 64-Core Processor | 4 | 16366632 kB | 7.0.0-1020-azure | ubuntu26 20261129.15.1 |
| 4 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | AMD EPYC 9V45 96-Core Processor | 4 | 16366600 kB | 7.0.0-1024-azure | ubuntu26 20261207.23.1 |

### Warm restore and API → ready (IT-2, hugetlb-2m)

| runner | n | load→SLP median | p95 | min | max | API→ready median | p95 | load | STEP | admit (median) |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | 50 | **65.1** | 79 | 55.6 | 83.5 | **72.3** | 87.2 | 7.8 | 13.7 | 0.1 |
| 2 | 50 | **81.6** | 93 | 66.4 | 94.9 | **90** | 102.5 | 8.1 | 6 | 0.1 |
| 3 | 50 | **73.5** | 81.9 | 68 | 96 | **80.9** | 90.1 | 8.6 | 7.3 | 0.1 |
| 4 | 50 | **57.5** | 69.1 | 52.4 | 77.3 | **66** | 80.4 | 6.7 | 4.4 | 0.1 |

### Prepare (IT-1: the junit-ci recipe, Paper + LuckPerms + a warmup)

| runner | full cold prepare (wall) | its bake | critical path, bake cached (`--force`) | boot→ready | settle | snapshot create |
|---|---|---|---|---|---|---|
| 1 | **64 s** | 26.3 s | **36.7 s** | 14.5 s | 20 s | 750.4 ms |
| 2 | **76.2 s** | 33.4 s | **43.2 s** | 19.9 s | 20 s | 898.9 ms |
| 3 | **74.4 s** | 32.3 s | **42 s** | 18.8 s | 20 s | 904.3 ms |
| 4 | **57.3 s** | 22.1 s | **34.3 s** | 12.3 s | 20 s | 777 ms |

### Rollback, clock, parallel, disk tier, stale (IT-3, IT-4, IT-5, IT-11, IT-10)

| runner | IT-3 restores (load→SLP median) | IT-4 restores (+24h / +30d) | IT-4 guest wall − target at ready, max \|Δ\| | IT-4 nanoTime advance, max | IT-5 load→SLP median / max | IT-5 API→ready median / max | IT-11 rehydrate (`warm`) | IT-10 `--rebuild-stale` API→ready |
|---|---|---|---|---|---|---|---|---|
| 1 | 10 (66.7 ms) | 10 / 10 | 6 ms | 110 ms | 158.5 / 196.8 ms | 487.2 / 563.7 ms | 1937.2 ms | 37.8 s |
| 2 | 10 (70.5 ms) | 3 / 3 | 2 ms | 111 ms | 116.3 / 134.4 ms | 603.2 / 804.3 ms | 2708.4 ms | 43.1 s |
| 3 | 10 (71.9 ms) | 3 / 3 | 4 ms | 113 ms | 111.8 / 121.2 ms | 529.2 / 713.7 ms | 2746.8 ms | 42.5 s |
| 4 | 10 (55.1 ms) | 3 / 3 | 12 ms | 85 ms | 88.1 / 97.4 ms | 401.5 / 534.1 ms | 1607.6 ms | 36 s |

### Tick stability (IT-7) and UFFD (IT-8)

| runner | native MSPT / worst tick / chunk-gen | hugetlb-2m restored | uffd-4k restored | IT-8 load→SLP median (bar 250) | p95 | min / max | fault p50 / p99 (µs, medians) | IT-8 |
|---|---|---|---|---|---|---|---|---|
| 1 | 0.372 ms / 232.9 ms / 6244.6 ms | 0.513 ms / 115.2 ms / 4246.6 ms | 0.520 ms / 154.2 ms / 4438.8 ms | **185.7** | 196.7 | 167.1 / 264 | 25 / 93.5 | pass |
| 2 | 0.338 ms / 283.3 ms / 8431.4 ms | 0.301 ms / 154 ms / 5220.5 ms | 0.626 ms / 255.6 ms / 5965.3 ms | **253.2** | 270.9 | 228.8 / 297.6 | 30.5 / 108.5 | **miss** |
| 3 | 0.261 ms / 288.3 ms / 7854.9 ms | 0.287 ms / 149.7 ms / 5115.9 ms | 0.615 ms / 430.5 ms / 5792.2 ms | **238.2** | 254.5 | 224 / 274 | 29.5 / 111.5 | pass |
| 4 | 0.398 ms / 187.3 ms / 5067 ms | 0.502 ms / 99.9 ms / 3182.5 ms | 0.626 ms / 133.2 ms / 3801.6 ms | **165.7** | 172.5 | 150.1 / 236.6 | 20 / 83.5 | pass |

### Crash & cleanup (IT-6) and clone entropy (IT-9)

| runner | IT-6a/b: firecracker gone after SIGKILL (bake, boot, settle, snapshot, 4 ready) | IT-6b reconcile orphans_killed | IT-6c SIGTERM → exit | IT-6d | IT-6e | IT-9 differ: urandom / NativePRNG / UUID (inject off; on) | DRBG differ |
|---|---|---|---|---|---|---|---|
| 1 | 50, 50, 180, 190, 40 ms | 0 | 130 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |
| 2 | 50, 50, 230, 230, 50 ms | 0 | 150 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |
| 3 | 20, 50, 220, 210, 60 ms | 0 | 160 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |
| 4 | 50, 50, 210, 190, 50 ms | 0 | 140 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |

The IT-7 bars:

- restored steady MSPT ≤ max(1.5 × native, native + 1 ms);
- worst tick ≤ 1,000 ms;
- chunk-gen ≤ 1.5 × native;
- 0 watchdog.

Every restored run in either run passed IT-7, with 0 "Can't keep up" lines. The native server is
pinned to 2 CPUs (`taskset -c 0,1`) on the same runner.

Other evidence from the artifacts:

- **IT-1**:
  - the cold build's bake is uncached (`bake_ms` > 0);
  - the guard agent logged `rewrote sites=8 {java/util/Timer=6, java/util/TimerTask=1, java/util/TimerThread=1}`;
  - the warmup's `[LP] base was successfully created.` is in the boot log (`it1-boot.log`);
  - `--locked` was `cached` with the same snapshot id.
- **IT-4**: every restore needed exactly 1 clock step.
- **IT-10**: each of `vmm.version`, `host_kernel`, `cpu_fingerprint` and `expires_at` was tampered
  with in turn, and each gave exit 6 with the right `mismatch`. For example, `it10.err` holds
  `{"code":"snapshot_stale","mismatch":["expires_at"], …}`.
- **IT-11**: a corrupted chunk gave `restore_failed: chunk 445 (mem.chunks offset 182903932) is
  corrupt: sha256 ef40…8d7d, index says 4e2f…7b88` (runner 1).
- **IT-12**: with fake probes, the daemon refused `file-4k` on `hyperv-nested` and each
  `apple-vz-nested` case with `env_unsupported` (exit 8).
- **IT-6e**: `snapshots rm` of a snapshot with a queued spawn and 4 live instances answered
  `in_use`. `--force` killed the 4 instances; that admitted the queued spawn, so it answered
  `in_use` too, and the queued spawn came up `ready`.

## What to know

### IT-8: the forced-uffd daemon sits at its 250 ms bar

The 4 KiB userfaultfd backing (`--memory-backing uffd`) is the fallback for hosts without 2 MiB
hugepages. Across the 6 runs on this PR, 22 runners measured it. **17 passed IT-8's 250 ms
load→SLP median bar and 5 missed it.**

The misses were not tied to one CPU:

| CPU | measured | misses |
|---|---|---|
| EPYC 7763 | 6 | 4 |
| EPYC 9V74 | 9 | 1 (262.9 ms; every other one was ≤ 212.5 ms) |
| EPYC 9V45 | 5 | 0 |
| Xeon 8573C | 2 | 0 |

| run | runner | CPU | IT-8 load→SLP median | p95 | fault p50 (µs) | result |
|---|---|---|---|---|---|---|
| 48544930287 | 1 | AMD EPYC 7763 64-Core Processor | 269.1 | 291.8 | 28 | **miss** |
| 48544930287 | 2 | AMD EPYC 9V74 80-Core Processor | 198 | 218.2 | 26 | pass |
| 48544930287 | 3 | AMD EPYC 9V45 96-Core Processor | 151.9 | 188.5 | 21 | pass |
| 48544930287 | 4 | INTEL(R) XEON(R) PLATINUM 8573C | 191.4 | 220.8 | 24 | pass |
| 48551738921 | 1 | AMD EPYC 9V74 80-Core Processor | 185.7 | 196.7 | 25 | pass |
| 48551738921 | 2 | AMD EPYC 7763 64-Core Processor | 253.2 | 270.9 | 30.5 | **miss** |
| 48551738921 | 3 | AMD EPYC 7763 64-Core Processor | 238.2 | 254.5 | 29.5 | pass |
| 48551738921 | 4 | AMD EPYC 9V45 96-Core Processor | 165.7 | 172.5 | 20 | pass |
| 48559119398 | 1 | AMD EPYC 7763 64-Core Processor | 286.9 | 315.7 | 29.5 | **miss** |
| 48559119398 | 2 | AMD EPYC 9V45 96-Core Processor | 197.2 | 216.1 | 21 | pass |
| 48559119398 | 4 | AMD EPYC 9V74 80-Core Processor | 195.7 | 211.2 | 24.5 | pass |
| 48566774980 | 2 | AMD EPYC 9V74 80-Core Processor | 262.9 | 287.9 | 32 | **miss** |
| 48566774980 | 3 | AMD EPYC 7763 64-Core Processor | 254.1 | 277.8 | 31 | **miss** |
| 48566774980 | 4 | AMD EPYC 7763 64-Core Processor | 222.8 | 236.5 | 29 | pass |
| 48571632353 | 1 | INTEL(R) XEON(R) PLATINUM 8573C | 236.6 | 274.5 | 25 | pass |
| 48571632353 | 2 | AMD EPYC 9V74 80-Core Processor | 174.7 | 185.6 | 23 | pass |
| 48571632353 | 3 | AMD EPYC 9V74 80-Core Processor | 174.5 | 189.5 | 25 | pass |
| 48571632353 | 4 | AMD EPYC 9V74 80-Core Processor | 197.6 | 215.2 | 24.5 | pass |
| 48580169043 | 1 | AMD EPYC 9V45 96-Core Processor | 180.3 | 203.4 | 20.5 | pass |
| 48580169043 | 2 | AMD EPYC 9V74 80-Core Processor | 212.5 | 224 | 25 | pass |
| 48580169043 | 3 | AMD EPYC 9V45 96-Core Processor | 156.3 | 168.7 | 20 | pass |
| 48580169043 | 4 | AMD EPYC 9V74 80-Core Processor | 171.5 | 196 | 24 | pass |

The handler's own fault service time stayed between 20 and 32 µs (p50) throughout. The variance is
in the rest of the restore, on shared Azure hosts. Every IT-8 restore passed the whole per-restore
ladder; only the median bar was missed.

**§7.3's "IT-8 on ≥ 2 Azure runners" row is therefore not reliably green.** Measured runners
passing IT-8, per run: 3 of 4, 3 of 4, 2 of 3, 1 of 3, 4 of 4 and 4 of 4. The first run gated IT-8 on
every runner. Commit `b53f6c3` aligned the workflow with §7.3: an IT-8 miss now fails its own
step, but not its runner's job. IT-7 on uffd still runs after a median miss, and the `gate` job
checks the §7.3 table as written.

Default backing is unaffected. On Azure `auto` picks `hugetlb-2m`, whose medians stayed at
55–98.6 ms in every run except the Xeon miss below. **Before tagging, decide** on one of these:

1. Keep the 250 ms uffd bar, and make the handler faster first.
2. Restate the bar from these measurements.
3. Treat the nightly UFFD row as advisory.

### Warm restore on a Xeon Platinum 8573C

In run 48571632353, runner 1 (Azure, Intel Xeon Platinum 8573C, kernel `7.0.0-1020-azure`) failed
IT-2 against §7.3's warm-restore bars:

| | measured | bar |
|---|---|---|
| load→SLP median | **119.2** ms | ≤ 100 ms |
| load→SLP p95 | 131.3 ms | ≤ 160 ms (passed) |
| load→SLP range | 107.1–138.5 ms | |
| API→ready median | **126.1** ms | ≤ 120 ms |

Its STEP median was 17.5 ms and its snapshot load median 8.7 ms; its admission median, 0.1 ms,
played no part. Every one of the 50 restores was ladder-clean, and every other IT on that runner
passed.

The only other Xeon 8573C runner, in run 48544930287, measured a 98.6 ms median (STEP 12.9 ms).
Every AMD runner in every run measured 55–83.4 ms. **This model sits at the 100 ms bar**: it
passed by 1.4 ms once and missed by 19.2 ms once. That is a release decision for the maintainer,
like IT-8.

### Admission under parallel load

**A single restore** reaches ready in 66–90 ms. That is API→ready; admission (`admit_ms`) is
about 0.1 ms of it, because the daemon keeps pre-built slots.

**Spawns that arrive together wait for admission one after another.** Each one checks the hugepage
pool under `hot.lock` and may grow it:

- IT-5's `spawn --count 4` saw API→ready medians of 401.5–603.2 ms. Each instance's own load→SLP
  stayed at 88.1–158.5 ms.
- The JUnit example starts 4 tests at once. It measured an `api_to_ready` p50 of 260.3 ms and a
  p95 of 726 ms ([below](#examplesjunit-ci)).

§7.3 sets no latency bar for parallel spawns. Shortening this queue is a v0.2 item, not
something v0.1 claims.

### IT-9: what differs across clones

Two clones of one snapshot were compared, with entropy injection on and off. `/dev/urandom`,
`NativePRNG` and `UUID.randomUUID()` differed in every pair on every runner (6 pairs per runner),
which is what the spec gates.

With injection **off** they still differed. So these x86 hosts reseed the guest kernel's RNG on
restore by themselves (VMGenID); the spec records this but does not gate it.

The JDK's **DRBG `SecureRandom` did not differ** in any pair. A DRBG instance seeded before the
snapshot is copied, state and all, into every clone. Neither kernel reseeding nor Propel's
injection reaches it, because the instance doesn't read the kernel's RNG again on each call. The spec's IT-9 doesn't gate
DRBG. Code that needs per-clone randomness from `SecureRandom.getInstance("DRBG")` should create
the instance after the restore. **This is worth a line in the v0.1 release notes.**

## Examples, run live against the daemon

### `examples/junit-ci`

These numbers come from the `examples` job of run 48551738921 (Azure, AMD EPYC 7763, 4 vCPU).
`mvn -B -ntp -Dpropel.required=true test` ran 23 tests with 0 failures, 0 errors and 0 skipped;
8 of them are live tests, each on its own server. The workflow checks
`.spawns == 8 and .max_concurrent == 4`.

```
Propel spawns: 8 in 5.5 s
api_to_ready  p50   260.3 ms  p95   726.0 ms  (n=8)
load_to_slp   p50   117.5 ms  p95   142.6 ms  (n=8)
client        p50   266.4 ms  p95   743.5 ms  (n=8)
max concurrent instances: 4
```

`client` is the wall time of the adapter's `spawn` call, measured in the JVM. The earlier run's
`examples` job (also an EPYC 7763) measured:

- `api_to_ready` p50 287.6 / p95 716.4 ms;
- `load_to_slp` p50 159.0 / p95 265.3 ms;
- `client` p50 299.9 / p95 730.7 ms;
- 8 spawns, 4 at once.

### `examples/api-demo`

This is `demo.sh` from the same job. It ran as the runner user, through the socket and token that
`setup-propel` granted it:

```
[commit] snp_01M9G0XNYVCW7YA4CBGRZ99DQ9            (cold build: "cached": false, "critical_path_ms": 40069.599)
api_to_ready: 178.978245 ms (load→SLP 59.711 ms); Minecraft on 127.0.0.1:25600
without the token: HTTP 401
{"id":"ins_01M9G0YX3J06CMDG13EQZPTDKH","state":"ready","slot":0}
127.0.0.1:25600  Paper 26.3 (protocol 777)  0/20 players  "A Minecraft Server"  0.6 ms
[13:05:55 INFO]: [Not Secure] [Server] hello from the api demo
{"matched":false,"lines":["[13:05:55 INFO]: System chat: There are 0 of a max of 20 players online: "]}
reset → ins_01M9G0YXZPY2GTMA3B7127TPD8, "host": "127.0.0.1:25600", "api_to_ready": 136.720169
127.0.0.1:25600  Paper 26.3 (protocol 777)  0/20 players  "A Minecraft Server"  0.7 ms
Killed ins_01M9G0YXZPY2GTMA3B7127TPD8
```

This was the job's first spawn of the snapshot, so its `admit` was 104.389 ms while the hugepage
pool grew. That `admit` is part of the 178.978245 ms `api_to_ready`. The `reset` reused the same
slot and port; its `admit` was 0.104 ms.

## macOS bridge (manual row)

§7.3's macOS row is a manual release-checklist item, run on a maintainer's Apple M3. **It hasn't
been run for this report. It's pending the maintainer's verification before `v0.1.0` is tagged.**
The checklist:

1. `propel setup` from scratch;
2. `prepare`;
3. 20 × `spawn` / `ping` from macOS `127.0.0.1`;
4. `kill`;
5. 0 new `ssh` processes during the spawns;
6. record the warm spawn median (about 400 ms is expected).

What CI covers:

- [`macos.yml` run 48540972572](https://github.com/botshashka/propel/actions/runs/48540972572)
  passed on `main` at `913e50d` (M5 merged). It covers fmt, clippy, tests, and a smoke test of
  `cargo xtask dist --target aarch64-apple-darwin`.
- M6 changes no Rust, Lima or asset code. `git diff main..m6` touches only docs, examples,
  workflows, the action and `tests/it`, so the darwin client under test is the same code.

## Earlier run 48544930287

Run [48544930287](https://github.com/botshashka/propel/actions/runs/48544930287) on `2b56ef3`:

- its runners were EPYC 7763, EPYC 9V74, EPYC 9V45 and Xeon Platinum 8573C, all Azure;
- `build`, `examples` and runners 2–4 passed;
- runner 1 (EPYC 7763) failed **only** the IT-8 step: median 269.1 ms > 250 ms. Under that
  revision's workflow, this also skipped runner 1's IT-7 on uffd.

Run over its artifacts after the fact, `tests/it/gate.sh --full` passes all §7.3 rows. The
tightest number was runner 4's (Xeon 8573C) warm-restore median of 98.6 ms, against the 100 ms
bar.

<details>
<summary>Its per-runner tables</summary>

#### Runners

| runner | cloud (DMI) | CPU | vCPU | RAM | kernel | image |
|---|---|---|---|---|---|---|
| 1 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | AMD EPYC 7763 64-Core Processor | 4 | 16366632 kB | 7.0.0-1020-azure | ubuntu26 20261129.15.1 |
| 2 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | AMD EPYC 9V74 80-Core Processor | 4 | 16366636 kB | 7.0.0-1020-azure | ubuntu26 20261129.15.1 |
| 3 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | AMD EPYC 9V45 96-Core Processor | 4 | 16366632 kB | 7.0.0-1020-azure | ubuntu26 20261129.15.1 |
| 4 | Microsoft Corporation / Virtual Machine (`hypervisor: Microsoft`) | INTEL(R) XEON(R) PLATINUM 8573C | 4 |  16365616 kB | 7.0.0-1020-azure | ubuntu26 20261129.15.1 |

#### Warm restore and API → ready (IT-2, hugetlb-2m)

| runner | n | load→SLP median | p95 | min | max | API→ready median | p95 | load | STEP | admit (median) |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | 50 | **72.1** | 81.6 | 63.5 | 83.7 | **79.8** | 89.7 | 9 | 8.3 | 0.1 |
| 2 | 50 | **78** | 85.6 | 68.4 | 87.1 | **83.8** | 92.3 | 8 | 6.1 | 0.1 |
| 3 | 50 | **55** | 62.3 | 50 | 75.2 | **61.8** | 71.3 | 6.9 | 5.3 | 0.1 |
| 4 | 50 | **98.6** | 108.1 | 82.4 | 109.7 | **105.2** | 115.2 | 8.6 | 12.9 | 0.1 |

#### Prepare (IT-1: the junit-ci recipe, Paper + LuckPerms + a warmup)

| runner | full cold prepare (wall) | its bake | critical path, bake cached (`--force`) | boot→ready | settle | snapshot create |
|---|---|---|---|---|---|---|
| 1 | **74.8 s** | 33 s | **42.7 s** | 19.4 s | 20 s | 915.6 ms |
| 2 | **63.5 s** | 25.9 s | **36.8 s** | 14.6 s | 20 s | 778.4 ms |
| 3 | **60 s** | 23.8 s | **35.9 s** | 13.8 s | 20 s | 751.5 ms |
| 4 | **71 s** | 31.1 s | **38.5 s** | 16 s | 20 s | 765.6 ms |

#### Rollback, clock, parallel, disk tier, stale (IT-3, IT-4, IT-5, IT-11, IT-10)

| runner | IT-3 restores (load→SLP median) | IT-4 restores (+24h / +30d) | IT-4 guest wall − target at ready, max \|Δ\| | IT-4 nanoTime advance, max | IT-5 load→SLP median / max | IT-5 API→ready median / max | IT-11 rehydrate (`warm`) | IT-10 `--rebuild-stale` API→ready |
|---|---|---|---|---|---|---|---|---|
| 1 | 10 (71 ms) | 10 / 10 | 9 ms | 100 ms | 111.4 / 117.3 ms | 521.6 / 698.3 ms | 2678.5 ms | 42.6 s |
| 2 | 10 (80.6 ms) | 3 / 3 | 18 ms | 105 ms | 155.3 / 204.9 ms | 519.6 / 611.2 ms | 1938.7 ms | 37.9 s |
| 3 | 10 (54.8 ms) | 3 / 3 | 3 ms | 84 ms | 82.1 / 85.8 ms | 421.8 / 596.4 ms | 1615.3 ms | 35.4 s |
| 4 | 10 (104 ms) | 3 / 3 | 13 ms | 124 ms | 123 / 131.6 ms | 805 / 1189 ms | 2691.3 ms | 40.1 s |

#### Tick stability (IT-7) and UFFD (IT-8)

| runner | native MSPT / worst tick / chunk-gen | hugetlb-2m restored | uffd-4k restored | IT-8 load→SLP median (bar 250) | p95 | min / max | fault p50 / p99 (µs, medians) | IT-8 |
|---|---|---|---|---|---|---|---|---|
| 1 | 0.316 ms / 267.7 ms / 8023.2 ms | 0.287 ms / 220.3 ms / 5108 ms | not run | **269.1** | 291.8 | 248.2 / 292.5 | 28 / 113.5 | **miss** |
| 2 | 0.337 ms / 249.9 ms / 6174.1 ms | 0.436 ms / 119.5 ms / 4112.1 ms | 0.582 ms / 150 ms / 4485.2 ms | **198** | 218.2 | 176.8 / 220.6 | 26 / 124 | pass |
| 3 | 0.441 ms / 224 ms / 5167.8 ms | 0.538 ms / 95.4 ms / 3435.9 ms | 0.520 ms / 128 ms / 3296.4 ms | **151.9** | 188.5 | 137.3 / 189.3 | 21 / 85 | pass |
| 4 | 0.299 ms / 322.9 ms / 7581 ms | 0.464 ms / 194.4 ms / 4791.3 ms | 0.850 ms / 428.8 ms / 5182.8 ms | **191.4** | 220.8 | 169.6 / 243.4 | 24 / 89.5 | pass |

#### Crash & cleanup (IT-6) and clone entropy (IT-9)

| runner | IT-6a/b: firecracker gone after SIGKILL (bake, boot, settle, snapshot, 4 ready) | IT-6b reconcile orphans_killed | IT-6c SIGTERM → exit | IT-6d | IT-6e | IT-9 differ: urandom / NativePRNG / UUID (inject off; on) | DRBG differ |
|---|---|---|---|---|---|---|---|
| 1 | 50, 50, 220, 210, 60 ms | 0 | 150 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |
| 2 | 50, 50, 210, 180, 60 ms | 0 | 120 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |
| 3 | 50, 50, 210, 200, 50 ms | 0 | 140 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |
| 4 | 40, 40, 130, 20, 50 ms | 0 | 130 ms | `crashed` (`guest_crashed`) | rm → `in_use` | true/true/true ; true/true/true (6 pairs) | false |

</details>

## All runs on this PR

| run | head | result |
|---|---|---|
| 48544930287 | `2b56ef3` | 4 runners. IT-8 was still gated per runner, so the 7763 miss failed the run; the §7.3 gate passes over its artifacts |
| **48551738921** | `b53f6c3` | **§7.3 passes on 4 runners** (this report) |
| 48559119398 | `f26e9cc` | an AWS runner stopped by an HTTP 429 before any IT, so only 3 runners measured |
| 48566774980 | `235de8a` | a daemon race in setup on runner 1; the AWS `examples` runner had no `conntrack`; IT-8 passed on 1 of 3 |
| 48571632353 | `4e3bd25` | the Xeon 8573C warm-restore miss; the AWS `examples` runner again had no `conntrack` |
| **48580169043** | `699dc84` | **§7.3 passes on 4 runners** (below) |


### Run 48559119398 (`f26e9cc`)

Run [48559119398](https://github.com/botshashka/propel/actions/runs/48559119398) gave runner 3 to
AWS: `Amazon EC2` `m8id.xlarge`, Intel Xeon 6975P-C, kernel `7.0.0-1021-aws`.

- `setup-propel`, `propel setup --ci` and `propel doctor` all passed there. The doctor reported
  `env: kvm-nested` from the evidence `CPUID hypervisor "KVMKVMKVM", DMI "Amazon EC2"`.
- The suite's first step then failed. Fetching the Paper jar from `fill-data.papermc.io` got
  HTTP 429 six times in a row, so **no IT ran** and the AWS runner reported no numbers.
- That run also exposed a gate bug. A missing API→ready median compared as `null <= 120`, which
  jq evaluates as true.

Commit `beef2f7` fixed both:

- the payload downloads now back off exponentially for up to 10 minutes;
- a missing number now fails its bar.

### Run 48566774980 (`235de8a`)

Run [48566774980](https://github.com/botshashka/propel/actions/runs/48566774980) failed in two
places:

- **The `examples` runner never got its host tools.** On runner image `ubuntu-26.04`
  `20261207.23.1`, apt answered `E: Package 'conntrack' has no installation candidate` in all 3
  attempts, 20 s apart. Other runners on the same image version installed it. `setup-propel` now
  tries 5 times over about 2.5 minutes, each attempt with a fresh index.
- **Runner 1 found a real daemon race.** `propel setup --ci` passed and `/v1/health` answered on
  the socket, but `/var/lib/propel/api-token` did not exist yet, so the action's check failed.

  The cause: `propel serve` started serving the Unix socket before it created the API token, whose
  write is fsynced. Since commit `a4d5ad9`, the daemon creates the token before either listener
  serves, and `setup-propel` also waits up to 10 s for it.

  This is the one Propel code change in M6. The race did not reproduce locally: the new unit test
  failed 0 times in 15 runs against the old ordering. So that test covers the path where the token
  can't be made, and checks the ordering only as a smoke test.

### Run 48571632353 (`4e3bd25`)

Run [48571632353](https://github.com/botshashka/propel/actions/runs/48571632353) included the daemon
fix.

- **Runner 1 (Xeon 8573C) missed the warm-restore bar.** Its median was 119.2 ms, over 100
  ([above](#warm-restore-on-a-xeon-platinum-8573c)).
- **IT-8 passed on all 4 runners**: 236.6, 174.7, 174.5 and 197.6 ms.
- **Prepare** stayed at 37.3–40.1 s (critical path) and 64.9–73.2 s (cold).
- **The `examples` job failed again in setup.** Like run 48566774980's `examples` job, it ran on
  an AWS runner in region `us-west-2`, with image `20261207.23.1`. All 5 apt attempts answered
  `E: Package 'conntrack' has no installation candidate`. An AWS `us-east-1` runner on the same
  image (run 48559119398) installed it.

Propel treats `conntrack` as best-effort: it only flushes a kept slot's connection table between
leases. Since commit `55fd469`, setup-propel installs the required tools strictly, and
`conntrack` only when the mirror has it, with a warning otherwise.

### Run 48580169043 (`699dc84`)

Run [48580169043](https://github.com/botshashka/propel/actions/runs/48580169043) passed in full,
`gate` included. It ran on `propel 0.1.0 build 1c5596ecab21` with the same `assets_hash`, on 4
Azure runners: 2 × EPYC 9V45 and 2 × EPYC 9V74.

| measure | range across the 4 runners |
|---|---|
| warm restore load→SLP median | 59.5–78.9 ms |
| warm restore p95 | 67.5–88.2 ms |
| API→ready median | 67.4–86.1 ms |
| critical path | 36–38.4 s |
| cold prepare | 59.9–67.7 s |
| IT-8 median | 156.3–212.5 ms, on all 4 runners |

IT-4 ran 20/20 on runner 1.

Its `examples` job ran on Azure (EPYC 7763):

- `junit-ci` had 8 spawns, 4 at once: `api_to_ready` p50 298.9 / p95 697.1 ms, `load_to_slp`
  p50 136.9 / p95 151.7 ms;
- `api-demo` printed `api_to_ready: 192.326791 ms (load→SLP 76.306 ms)`.

**An AWS measurement of §7.3 is still outstanding.** No run here gave one.

## Reproduce

```bash
gh workflow run kvm-acceptance.yml -f full=true           # or wait for the nightly 04:00 UTC run
gh run watch <run-id> --exit-status
gh run download <run-id> -D acceptance
tests/it/gate.sh --full acceptance/acceptance-runner-*    # the §7.3 table from the artifacts
```
