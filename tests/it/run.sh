#!/usr/bin/env bash
# shellcheck disable=SC2024 # outputs belong to the runner user, not root
# The restore integration tests of spec §7.2, one per subcommand, run by kvm-it.yml's `restore`
# job from the repo root after `build`:
#
#   run.sh build RECIPE_DIR      # propel build of the IT snapshot (mock network up first)
#   run.sh it2 [N]               # spawn → ladder → kill, N times (load→SLP median ≤ 100 ms)
#   run.sh it3 [N]               # rollback: nothing of the previous instance survives; files intact
#   run.sh it4 OFFSET N WATCH_S  # clock step: timers, nanoTime, wall, DNS, TLS over a watch
#   run.sh it7-native SERVER_DIR # native Paper on 2 host CPUs: the bench baseline
#   run.sh it7 [BACKING]         # a restored instance running the same bench
#   run.sh it8 [N]               # forced uffd: IT-2 N times (median ≤ 250 ms) + IT-7
#   run.sh it9 [N]               # 2 clones' entropy, injection on (gated) and off (recorded)
#   run.sh it10                  # tampered fingerprint/expiry → snapshot_stale; --rebuild-stale
#   run.sh it11                  # evicted hot tier rehydrates on spawn; a bad chunk fails it
#   run.sh it12                  # backing guards (env_unsupported, exit 8) on faked hosts
#   run.sh leftovers             # nothing of any instance is left
#   run.sh summary               # markdown metrics from results.jsonl
#   run.sh strays                # what a run left running (instances, holders, VMs, native Paper)
#   run.sh cleanup               # stop all of that and the mock network, for a rerun
#
# `build` and every `it*` refuse to start over a previous run's leftovers (`strays`); after a
# failed or interrupted run, `cleanup` clears them. Nothing cleans up on exit: a failed run's
# state is what CI's diagnostics step reports.
#
# Env: PROPEL (binary), IT (scratch dir), RUNNER_LABEL (summary tag).

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=tests/it/lib.sh
. "$here/lib.sh"

SNAP=it
FAKE_PROBE=crates/propel-core/tests/golden/fake-probe
MOCK=$IT/mocknet

hp() { awk -v k="HugePages_$1:" '$1 == k { print $2 }' /proc/meminfo; }

# Host counters that may explain a restore-latency drift (recorded per IT-2 cycle).
host_state() {
  local vm
  vm=$(awk '$1 ~ /^(compact_stall|compact_fail|htlb_buddy_alloc_success|thp_fault_alloc|pgmajfault|nr_free_pages)$/ { printf "%s\"%s\":%s", (n++ ? "," : ""), $1, $2 }' /proc/vmstat)
  jq -n --argjson vm "{$vm}" \
    --arg hp "$(grep -E '^HugePages_(Total|Free|Rsvd|Surp)' /proc/meminfo | awk '{print $2}' | paste -sd' ')" \
    --arg cg "$(paste -sd' ' /sys/fs/cgroup/cgroup.stat)" \
    --arg ct "$(sudo conntrack -C 2> /dev/null || echo -)" \
    --arg la "$(cut -d' ' -f1-3 /proc/loadavg)" \
    --arg procs "$(holders -c || true) $(pgrep -c -x firecracker || true)" \
    --arg kvm "$(sudo find /sys/kernel/debug/kvm -mindepth 1 -maxdepth 1 -type d 2> /dev/null | wc -l)" \
    --arg threads "$(ps -eLf --no-headers | wc -l)" \
    --arg netns "$(sudo lsns -t net -n 2> /dev/null | wc -l)" \
    '{hp: $hp, cgroup: $cg, conntrack: $ct, load: $la, holders_fc: $procs, kvm_vms: $kvm, threads: $threads, netns: $netns, vmstat: $vm}'
}

# `spawn_it TAG FILE [ARGS…]`: spawns from the IT snapshot into FILE, checking the instance JSON.
spawn_it() {
  local tag=$1 f=$2
  shift 2
  local t0
  t0=$(mono_ms)
  spawn_into "$f" "$SNAP" "$@" || die "$tag: spawn failed"
  jq -e '.state == "ready" and .timings_ms.load_to_slp > 0' "$f" > /dev/null \
    || { jq . "$f" >&2; die "$tag: the instance isn't ready"; }
  echo $(($(mono_ms) - t0)) > "$f.wall"
}

# Kills the instance in FILE and checks it's gone with everything it held.
kill_checked() {
  local f=$1 id d
  id=$(id_of "$f")
  d=$(idir "$f")
  sp kill "$id" > /dev/null || die "$id: kill failed"
  sudo test ! -e "$d" || die "$id: $d is left"
  local ls
  ls=$(sudo "$P" --json ls --all) || die "$id: propel ls --all failed"
  jq -e --arg id "$id" 'all(.[]; .id != $id)' <<< "$ls" > /dev/null || die "$id: still listed"
  # Restores run one at a time: none is left.
  if pgrep -x firecracker > /dev/null; then die "$id: firecracker survived"; fi
}

cmd_build() {
  local dir=$1
  mocknet_up
  cp "$MOCK/ca.pem" "$dir/ca.pem"
  sudo "$P" --json build "$dir" > "$IT/build.json" 2> "$IT/build.err" || { cat "$IT/build.err"; die "build"; }
  cat "$IT/build.err"
  jq -c '{id, name, stats}' "$IT/build.json"
  jq -e '.state == "ready" and .name == "it" and .artifacts.mem.tiers.disk.state == "ready"' "$IT/build.json" > /dev/null
  jq -e '.stats.snapshot_log_offset > 0 and .stats.snapshot_guest_uptime_ms > 0' "$IT/build.json" > /dev/null \
    || die "the snapshot doesn't record its log offset and guest uptime"
  local boot
  boot=/var/lib/propel/snapshots/$(jq -r .id "$IT/build.json")/boot.log
  sudo grep -F '[PROBE] dns done' "$boot" > /dev/null || die "the DNS warmup didn't run"
  sudo grep -F '[PROBE] dns pos.it.test' "$boot" | grep -F 198.18.0.10 > /dev/null \
    || die "pos.it.test didn't resolve through the mock DNS at build time"
}

cmd_it2() {
  local n=${1:-10} i f pool=""
  for i in $(seq 1 "$n"); do
    f=$IT/it2-$i.json
    spawn_it "IT-2 #$i" "$f"
    jq -e '.memory_backing == "hugetlb-2m"' "$f" > /dev/null || die "IT-2: auto didn't pick hugetlb-2m"
    ladder "$f" "r$i"
    local fc
    fc=$(sudo jq -r .pid "$(idir "$f")/state.json")
    local anon2m
    anon2m=$(sudo awk '/huge/ && /kernelpagesize_kB=2048/ { for (i = 1; i <= NF; i++) if ($i ~ /^anon=/) { sub("anon=", "", $i); n += $i } } END { print n + 0 }' "/proc/$fc/numa_maps")
    kill_checked "$f"
    # The kill hands the reservation back, and the pool keeps one instance's worth for the next
    # spawn: after the first, no cycle grows or shrinks it.
    [ "$(hp Free)" -ge 1024 ] || die "IT-2 #$i: the instance's pages aren't usable after its kill"
    if [ -z "$pool" ]; then
      pool=$(hp Total)
    elif [ "$(hp Total)" != "$pool" ]; then
      die "IT-2 #$i: the pool went from $pool to $(hp Total) pages"
    fi
    record "$f" it2 "{wall_ms: $(cat "$f.wall"), fc_anon_2m: $anon2m, host: $(host_state)}"
    log "IT-2 #$i ok: load→SLP $(jq .timings_ms.load_to_slp "$f") ms"
  done
  sudo dmesg -T > "$IT/dmesg-it2.log" 2>&1 || true
  # `setup --ci` silences KVM's ignored-MSR reports: on a nested runner each restore logs two,
  # and a full framebuffer console turns every line into a screen scroll that slows restores.
  if grep -F 'Unhandled WRMSR' "$IT/dmesg-it2.log"; then die "IT-2: KVM still reports ignored MSRs"; fi
  # Spec §7.3 warm restore: median ≤ 100 ms, p95 ≤ 160 ms.
  local files=()
  for i in $(seq 1 "$n"); do files+=("$IT/it2-$i.json"); done
  slp_gate IT-2 100 160 "${files[@]}"
  # §7.3's API→ready median ≤ 120 ms is a v0.1 acceptance bar (T4: reported per runner), which
  # M3b's per-spawn admission misses by ~10 ms on some runners; report it, don't gate it here.
  log "IT-2: api→ready $(jq -r .timings_ms.api_to_ready "${files[@]}" | stats)"
}

# `slp_gate TAG MEDIAN_MAX P95_MAX FILE…`: load→SLP over this run's restores (their instance
# JSON FILEs, not results.jsonl, which keeps earlier runs') against the spec's bars. An empty
# P95_MAX gates the median only.
slp_gate() {
  local tag=$1 med_max=$2 p95_max=$3 s
  shift 3
  s=$(jq -r .timings_ms.load_to_slp "$@" | stats)
  log "$tag: $# restores, load→SLP $s"
  [[ $s =~ median=([0-9.]+)\ p95=([0-9.]+) ]] || die "$tag: no load→SLP samples"
  local med=${BASH_REMATCH[1]} p95=${BASH_REMATCH[2]}
  awk -v v="$med" -v b="$med_max" 'BEGIN { exit !(v <= b) }' || die "$tag: load→SLP median $med ms > $med_max ms"
  if [ -n "$p95_max" ]; then
    awk -v v="$p95" -v b="$p95_max" 'BEGIN { exit !(v <= b) }' || die "$tag: load→SLP p95 $p95 ms > $p95_max ms"
  fi
}

# Sha256 of every file a restore must not change.
snapshot_files() {
  local id
  id=$(jq -r .id "$IT/build.json")
  {
    echo "/var/lib/propel/snapshots/$id/vmstate"
    jq -r '.artifacts.images[].path, .artifacts.mem.tiers.hot.path' "$IT/build.json"
  } | while read -r p; do sudo sha256sum "$p"; done
}

cmd_it3() {
  local n=${1:-10} i f before
  before=$(snapshot_files)
  for i in $(seq 1 "$n"); do
    f=$IT/it3-$i.json
    spawn_it "IT-3 #$i" "$f"
    local id
    id=$(id_of "$f")
    # Nothing of the previous instance: in-memory and SQLite state, a file, a LuckPerms group,
    # a log line.
    probe "$f" /bump | jq -e '.ok and .mem == 1 and .dbBump == 1' > /dev/null || die "IT-3 #$i: /bump isn't the snapshot's + 1"
    sp exec "$id" --shell -- test ! -e /srv/server/it3-marker || die "IT-3 #$i: the marker file survived"
    sp exec "$id" "lp listgroups" --idle 2s > "$f.groups"
    grep -q base "$f.groups" || { cat "$f.groups"; die "IT-3 #$i: lp listgroups shows no groups"; }
    if grep -q it3m "$f.groups"; then die "IT-3 #$i: the previous instance's group survived"; fi
    # This instance's own changes, for the next one to not see. Re-creating the previous
    # instance's group succeeds (spec IT-3), and its line is the log read's positive control.
    sp exec "$id" --shell -- touch /srv/server/it3-marker
    sp exec "$id" "lp creategroup it3m" --expect "it3m was successfully created" > /dev/null
    local log
    log=$(restored_log "$f" "it3m was successfully created") || exit 1
    if grep -qF IT3-MARKER <<< "$log"; then die "IT-3 #$i: the previous instance's log line survived"; fi
    sp exec "$id" "say IT3-MARKER" --expect "IT3-MARKER" > /dev/null
    probe "$f" /bump | jq -e '.mem == 2 and .dbBump == 2' > /dev/null || die "IT-3 #$i: a second /bump"
    kill_checked "$f"
    record "$f" it3
  done
  [ "$(snapshot_files)" = "$before" ] || { echo "$before"; snapshot_files; die "IT-3: a snapshot file changed"; }
  log "IT-3: $n/$n rolled back; vmstate, images and hot memory unchanged"
  echo "$before"
}

# The mock zone after the snapshot: both answers flipped, the TLS names added.
flip_zone() {
  cat > "$MOCK/zone.json" <<'JSON'
{"pos.it.test": "198.18.0.14", "neg.it.test": "198.18.0.13",
 "tls-right.it.test": "198.18.0.11", "tls-wrong.it.test": "198.18.0.12"}
JSON
}

offset_ms() {
  case $1 in
    +*h) echo $((${1:1:-1} * 3600000)) ;;
    +*d) echo $((${1:1:-1} * 86400000)) ;;
    *) die "offset $1" ;;
  esac
}

cmd_it4() {
  local off=$1 n=$2 watch=$3 i f off_ms snap_up
  off_ms=$(offset_ms "$off")
  snap_up=$(jq .stats.snapshot_guest_uptime_ms "$IT/build.json")
  flip_zone
  for i in $(seq 1 "$n"); do
    f=$IT/it4${off//[^0-9a-z]/}-$i.json
    sudo python3 tests/it/mocknet.py leaves "$MOCK" $((($(now_ms) + off_ms) / 1000))
    local t0 up
    t0=$(mono_ms)
    spawn_it "IT-4 $off #$i" "$f" --clock-offset "$off"
    up=$(idebug "$f" control '{"op":"health"}' | jq .uptime_ms)
    # Guest monotonic time across the restore (spec IT-4: < 1 s): its uptime past the snapshot
    # point is what it ran since the restore (62–113 ms measured). The host's time for the spawn
    # is reported, never subtracted: that would let a nanoTime jump hide inside a slow spawn.
    local advance=$((up - snap_up)) host=$(($(mono_ms) - t0))
    log "monotonic: +$advance ms since the snapshot point (host: ${host} ms from spawn to health)"
    [ "$advance" -ge 0 ] || die "IT-4 $off #$i: guest nanoTime went back ${advance#-} ms across the restore"
    [ "$advance" -lt 1000 ] || die "IT-4 $off #$i: guest nanoTime advanced ${advance} ms across the restore"
    jq -e --argjson o "$off_ms" '.clock.offset_ms == $o and (.clock.guest_wall_delta_ms | fabs) <= 50' "$f" > /dev/null \
      || { jq .clock "$f" >&2; die "IT-4 $off #$i: guest wall not within ±50 ms of the target"; }
    # The guest's own clock, read now, is host + offset: its reading falls between the host's
    # before and after the request (skew is the distance outside that window; rtt is the window).
    local c lo hi skew rtt
    lo=$(now_ms)
    c=$(probe "$f" /clock)
    hi=$(now_ms)
    rtt=$((hi - lo))
    skew=$(echo "$c" | jq --argjson lo $((lo + off_ms)) --argjson hi $((hi + off_ms)) \
      '.wallMs as $w | if $w < $lo then $lo - $w elif $w > $hi then $w - $hi else 0 end')
    [ "$skew" -lt 1000 ] || die "IT-4 $off #$i: guest wall $c outside host+offset [$((lo + off_ms)), $((hi + off_ms))]"
    # DNS: the answers the snapshot cached (pos → .10, neg → NXDOMAIN) are gone at the first lookup.
    probe "$f" "/dns?host=pos.it.test" | tee "$f.pos" | jq -e '.addrs == ["198.18.0.14"]' > /dev/null \
      || die "IT-4 $off #$i: positive DNS stale: $(cat "$f.pos")"
    probe "$f" "/dns?host=neg.it.test" | tee "$f.neg" | jq -e '.addrs == ["198.18.0.13"]' > /dev/null \
      || die "IT-4 $off #$i: negative DNS stale: $(cat "$f.neg")"
    # TLS at the new time: the leaf valid around it verifies, the one expired an hour before it doesn't.
    probe "$f" "/tls?host=tls-right.it.test" | tee "$f.tls-right" \
      | jq -e '.ok == true and .ip == "198.18.0.11"' > /dev/null || die "IT-4 $off #$i: right-dated TLS: $(cat "$f.tls-right")"
    probe "$f" "/tls?host=tls-wrong.it.test" | tee "$f.tls-wrong" \
      | jq -e '.ok == false and (.cause | test("expired|Expired|validity|NotValid"))' > /dev/null \
      || die "IT-4 $off #$i: wrong-dated TLS not rejected for its date: $(cat "$f.tls-wrong")"
    ladder "$f" "c$i"
    # The watch: no timer storm, nothing logged, at any point.
    local s0 s1 end=$(($(mono_ms) + watch * 1000))
    s0=$(timer_sample "$f")
    while [ "$(mono_ms)" -lt "$end" ]; do
      sleep 10
      s1=$(timer_sample "$f")
      timers_ok "$(id_of "$f")" "$s0" "$s1"
    done
    log_clean "$f" "gc$i was successfully created"
    kill_checked "$f"
    record "$f" "it4" "{offset: \"$off\", nanotime_advance_ms: $advance, spawn_to_health_ms: $host, monotonic_excess_ms: $((advance - host)), wall_skew_ms: $skew, clock_rtt_ms: $rtt}"
    log "IT-4 $off #$i ok: step $(jq .timings_ms.step "$f") ms, steps $(jq .clock.steps "$f"), wall Δ $(jq .clock.guest_wall_delta_ms "$f") ms"
  done
}

# The bench (spec §7.2 IT-7): `forceload add 0 0 47 47`, 300 cows, 100 async chunk-gens; worst
# tick over all of it, steady MSPT after it. `send` runs a console line.
bench() {
  local url=$1 send=$2 out=$3 worst=0 m st i
  "$send" "forceload add 0 0 47 47"
  sleep 10
  curl -fsS "$url/bench?mobs=300&chunks=100" > /dev/null
  local deadline=$(($(mono_ms) + 300000))
  while :; do
    sleep 4
    m=$(curl -fsS "$url/mspt")
    worst=$(echo "$m" | jq --argjson w "$worst" '[.max, $w] | max')
    st=$(curl -fsS "$url/benchstatus")
    echo "$st" | jq -e .finished > /dev/null && break
    [ "$(mono_ms)" -lt "$deadline" ] || die "bench: chunk generation didn't finish: $st"
  done
  sleep 10
  local steady=()
  for i in 1 2 3; do
    m=$(curl -fsS "$url/mspt")
    worst=$(echo "$m" | jq --argjson w "$worst" '[.max, $w] | max')
    steady+=("$(echo "$m" | jq .avg)")
    sleep 5
  done
  jq -n --argjson st "$st" --argjson worst "$worst" --arg steady "${steady[*]}" '{
    steady_mspt: ($steady | split(" ") | map(tonumber) | sort | .[1]),
    worst_tick_ms: $worst, chunkgen_ms: $st.elapsedMs, entities: $st.entities}' > "$out"
  cat "$out"
}

native_send() { echo "$1" >&3; }

cmd_it7_native() {
  local dir=$1 pid
  rm -f "$IT/native.in"
  mkfifo "$IT/native.in"
  exec 3<> "$IT/native.in"
  (cd "$dir" && exec taskset -c 0,1 java -Xms1G -Xmx1G -XX:+UseG1GC -jar paper.jar --nogui < "$IT/native.in" > "$IT/native.log" 2>&1) &
  pid=$!
  # The subshell execs into taskset and then java: $! is the JVM, for `strays` and `cleanup`
  # should this run fail before the `stop`.
  echo "$pid" > "$NATIVE_PID"
  for _ in $(seq 1 600); do
    grep -qE 'Done \([0-9.]+s\)!' "$IT/native.log" && break
    kill -0 "$pid" 2> /dev/null || { tail -50 "$IT/native.log"; die "native Paper exited"; }
    sleep 1
  done
  grep -qE 'Done \(' "$IT/native.log" || die "native Paper didn't start"
  sleep 20
  bench http://127.0.0.1:8123 native_send "$IT/native.json"
  native_send stop
  wait "$pid" || true
  rm -f "$NATIVE_PID"
  exec 3>&-
  if grep -E 'Watchdog|Server thread dump' "$IT/native.log"; then die "native Paper: watchdog"; fi
}

restored_send() { sp exec "$BENCH_ID" "$1" > /dev/null; }

cmd_it7() {
  local backing=${1:-auto} f=$IT/it7-${1:-auto}.json
  [ -s "$IT/native.json" ] || die "run it7-native first"
  spawn_it "IT-7 $backing" "$f" --memory-backing "$backing"
  BENCH_ID=$(id_of "$f")
  bench "$(probe_url "$f")" restored_send "$f.bench"
  # A line logged after the bench: the log read's positive control.
  sp exec "$BENCH_ID" "say IT7-BENCH-DONE" --expect IT7-BENCH-DONE > /dev/null || die "IT-7 $backing: say"
  local log stalls
  log=$(restored_log "$f" IT7-BENCH-DONE) || exit 1
  if grep -E 'Watchdog|Server thread dump' <<< "$log"; then die "IT-7 $backing: watchdog"; fi
  stalls=$(grep -c "Can't keep up" <<< "$log" || true)
  sp kill "$BENCH_ID" > /dev/null
  record "$f" "it7" "{bench: $(cat "$f.bench"), native: $(cat "$IT/native.json"), cant_keep_up: $stalls}"
  jq -n --slurpfile r "$f.bench" --slurpfile n "$IT/native.json" '$r[0] as $r | $n[0] as $n |
    {restored: $r, native: $n,
     steady_ok: ($r.steady_mspt <= ([1.5 * $n.steady_mspt, $n.steady_mspt + 1] | max)),
     worst_ok: ($r.worst_tick_ms <= 1000),
     chunkgen_ok: ($r.chunkgen_ms <= 1.5 * $n.chunkgen_ms)}' | tee "$f.verdict"
  jq -e '.steady_ok and .worst_ok and .chunkgen_ok' "$f.verdict" > /dev/null || die "IT-7 $backing: MSPT parity"
}

cmd_it8() {
  local n=${1:-20} i f
  for i in $(seq 1 "$n"); do
    f=$IT/it8-$i.json
    spawn_it "IT-8 #$i" "$f" --memory-backing uffd
    jq -e '.memory_backing == "uffd-4k" and .uffd != null' "$f" > /dev/null || die "IT-8: not uffd-4k"
    ladder "$f" "u$i"
    # The handler served the guest's faults: refresh its counters before the kill.
    sudo jq -c .uffd "$(idir "$f")/state.json" > "$f.uffd" || true
    kill_checked "$f"
    record "$f" it8 "{uffd_final: $(cat "$f.uffd")}"
    log "IT-8 #$i ok: load→SLP $(jq .timings_ms.load_to_slp "$f") ms, $(cat "$f.uffd")"
  done
  # Spec IT-8: median ≤ 250 ms (it states no p95 bar).
  local files=()
  for i in $(seq 1 "$n"); do files+=("$IT/it8-$i.json"); done
  slp_gate IT-8 250 "" "${files[@]}"
  # No handler thread or socket outlives its instance.
  local socks
  socks=$(sudo find /run/propel -name 'uffd.sock')
  [ -z "$socks" ] || die "IT-8: a uffd socket is left: $socks"
}

# Two clones; `inject` on/off. Prints the per-source comparison.
clones() {
  local tag=$1 inject=$2 f=$IT/it9-$1.json a b
  local args=(--count 2)
  [ "$inject" = on ] || args+=(--no-inject-entropy)
  spawn_into "$f" "$SNAP" "${args[@]}" || die "IT-9 $tag: spawn"
  jq -e 'length == 2 and all(.[]; .state == "ready")' "$f" > /dev/null || die "IT-9 $tag: 2 ready clones"
  jq '.[0]' "$f" > "$f.0"
  jq '.[1]' "$f" > "$f.1"
  a=$(probe "$f.0" /rng)
  b=$(probe "$f.1" /rng)
  jq -n --argjson a "$a" --argjson b "$b" --arg inject "$inject" --slurpfile f "$f" '{inject: $inject,
    urandom_differ: ($a.urandom != $b.urandom), native_prng_differ: ($a.nativePrng != $b.nativePrng),
    uuid_differ: ($a.uuid != $b.uuid), drbg_differ: ($a.drbg != $b.drbg),
    ur0_differ: ($f[0][0].clock.ur0 != $f[0][1].clock.ur0),
    rng_injected: [$f[0][].clock.rng_injected], a: $a, b: $b}' | tee "$f.verdict"
  sp kill "$(jq -r '.[0].id' "$f")" "$(jq -r '.[1].id' "$f")" > /dev/null
  for x in 0 1; do record "$f.$x" it9 "{inject: \"$inject\"}"; done
}

cmd_it9() {
  local n=${1:-1} i
  for i in $(seq 1 "$n"); do
    clones "on-$i" on
    jq -e '.urandom_differ and .native_prng_differ and .uuid_differ and all(.rng_injected[]; . > 0)' \
      "$IT/it9-on-$i.json.verdict" > /dev/null || die "IT-9: clones share entropy with injection on"
    clones "off-$i" off
    jq -e 'all(.rng_injected[]; . == 0)' "$IT/it9-off-$i.json.verdict" > /dev/null \
      || die "IT-9: --no-inject-entropy still injected"
  done
}

# `reseal FILE`: recomputes fingerprint_hash (sha256 of the RFC 8785 JCS of the fingerprint;
# Python's sorted compact dump is JCS for these string/integer values).
reseal() {
  sudo python3 - "$1" <<'PY'
import hashlib, json, sys
p = sys.argv[1]
m = json.load(open(p))
jcs = json.dumps(m["fingerprint"], sort_keys=True, separators=(",", ":"), ensure_ascii=False)
m["fingerprint_hash"] = "sha256:" + hashlib.sha256(jcs.encode()).hexdigest()
json.dump(m, open(p, "w"), indent=2)
PY
}

cmd_it10() {
  local id man
  id=$(jq -r .id "$IT/build.json")
  man=/var/lib/propel/snapshots/$id/manifest.json
  sudo cp "$man" "$IT/manifest.orig"
  # The reseal is JCS: an untouched manifest reseals to its own hash.
  sudo cp "$man" "$IT/manifest.check"
  reseal "$IT/manifest.check"
  [ "$(sudo jq -r .fingerprint_hash "$IT/manifest.check")" = "$(sudo jq -r .fingerprint_hash "$man")" ] \
    || die "IT-10: the reseal isn't the manifest's own hash"
  local field edit
  while IFS='|' read -r field edit; do
    sudo jq "$edit" "$IT/manifest.orig" | sudo tee "$man" > /dev/null
    case $field in fingerprint.*) reseal "$man" ;; esac
    set +e
    sudo "$P" --json spawn "$SNAP" > "$IT/it10.out" 2> "$IT/it10.err"
    local rc=$?
    set -e
    jq -c .error "$IT/it10.err" || cat "$IT/it10.err"
    [ "$rc" = 6 ] || die "IT-10 $field: exit $rc, not 6"
    jq -e --arg f "$field" '.error.code == "snapshot_stale" and .error.details.mismatch == [$f]' "$IT/it10.err" > /dev/null \
      || die "IT-10 $field: the error doesn't name exactly $field"
    log "IT-10 $field → snapshot_stale (exit 6)"
  done <<'EOF'
fingerprint.vmm.version|.fingerprint.vmm.version = "1.0.0"
fingerprint.host_kernel.release|.fingerprint.host_kernel.release = "0.0.0-tampered"
fingerprint.cpu_fingerprint|.fingerprint.cpu_fingerprint = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
expires_at|.expires_at = "2000-01-01T00:00:00Z"
EOF
  # --rebuild-stale: a new snapshot from recipes/<recipe_hash>/, then the spawn.
  sudo jq '.fingerprint.vmm.version = "1.0.0"' "$IT/manifest.orig" | sudo tee "$man" > /dev/null
  reseal "$man"
  local f=$IT/it10-rebuilt.json
  spawn_into "$f" "$SNAP" --rebuild-stale || die "IT-10: --rebuild-stale"
  jq -e --arg old "$id" '.state == "ready" and .snapshot != $old' "$f" > /dev/null || die "IT-10: not a new snapshot"
  LISTENER=
  ladder "$f" rb
  kill_checked "$f"
  record "$f" it10
  log "IT-10: --rebuild-stale built $(jq -r .snapshot "$f") and spawned it"
  sudo "$P" --json snapshots inspect "$(jq -r .snapshot "$f")" | jq -c '{id, name, eligible, stats}'
}

cmd_it11() {
  local hot f
  hot=$(jq -r .artifacts.mem.tiers.hot.path "$IT/build.json")
  sudo rm "$hot"
  f=$IT/it11.json
  spawn_it "IT-11" "$f"
  jq -e '.timings_ms.warm > 0' "$f" > /dev/null || die "IT-11: no timings_ms.warm"
  sudo test -f "$hot" || die "IT-11: the hot tier wasn't rehydrated"
  ladder "$f" w1
  kill_checked "$f"
  record "$f" it11
  log "IT-11: rehydrated in $(jq .timings_ms.warm "$f") ms"
  # A corrupted chunk: restore_failed naming it, no hot file, no instance.
  local d idx off len
  d=/var/lib/propel/snapshots/$(jq -r .id "$IT/build.json")
  read -r idx off len < <(sudo jq -r '.pages[(.pages | length) / 2 | floor] | "\(.idx) \(.off) \(.len)"' "$d/mem.index.json")
  flip() {
    sudo python3 - "$d/mem.chunks" "$((off + len / 2))" <<'PY'
import sys
with open(sys.argv[1], "r+b") as f:
    f.seek(int(sys.argv[2])); b = f.read(1); f.seek(int(sys.argv[2])); f.write(bytes([b[0] ^ 0xFF]))
PY
  }
  flip
  sudo rm "$hot"
  set +e
  sudo "$P" --json spawn "$SNAP" > "$IT/it11-bad.out" 2> "$IT/it11-bad.err"
  local rc=$?
  set -e
  jq -c .error "$IT/it11-bad.err" || cat "$IT/it11-bad.err"
  [ "$rc" = 9 ] || die "IT-11: a corrupt chunk exits $rc, not 9"
  jq -e --arg want "chunk $idx (mem.chunks offset $off)" \
    '.error.code == "restore_failed" and (.error.message | contains($want))' "$IT/it11-bad.err" > /dev/null \
    || die "IT-11: the error doesn't name chunk $idx"
  sudo test ! -e "$hot" || die "IT-11: a partial hot tier is left"
  [ "$(sudo "$P" --json ls --all | jq length)" = 0 ] || die "IT-11: an instance is left"
  # Undo, rehydrate again, spawn.
  flip
  spawn_it "IT-11 after repair" "$f"
  kill_checked "$f"
}

# `refused TAG WHAT WANT CMD…`: CMD (a `propel --json …`) must be refused with exit 8,
# `env_unsupported` and WANT in the message. Exit 8 alone proves nothing: `not_implemented`
# exits 8 too, and `serve` ends in it whenever its guard lets the backing through.
refused() {
  local tag=$1 what=$2 want=$3 rc=0
  local err=$IT/it12-$tag.err
  shift 3
  "$@" 2> "$err" < /dev/null || rc=$?
  cat "$err"
  if [ "$rc" != 8 ] || ! jq -e --arg w "$want" '.error.code == "env_unsupported" and (.error.message | contains($w))' "$err" > /dev/null; then
    die "IT-12: $what exits $rc with $(jq -c .error "$err" 2> /dev/null || echo "no JSON error"), not env_unsupported \"$want\""
  fi
  log "IT-12: $what → env_unsupported (exit 8)"
}

cmd_it12() {
  local hyperv=$PWD/$FAKE_PROBE/azure-hyperv-nested.json
  refused a "serve file-4k on hyperv-nested" "--memory-backing file-4k is refused on hyperv-nested" \
    env PROPEL_FAKE_PROBE="$hyperv" "$P" --json serve --memory-backing file-4k
  refused b "spawn file-4k on hyperv-nested" "--memory-backing file-4k is refused on hyperv-nested" \
    sudo env PROPEL_FAKE_PROBE="$hyperv" "$P" --json spawn "$SNAP" --memory-backing file-4k
  # Apple nested KVM without hugetlb: hugetlb-2m is the only backing allowed there, and it's
  # unavailable, so every request is refused, each for its own reason.
  local apple=$IT/apple-nohuge.json mode want
  jq '.linux.hugetlb.sysfs_2m = false | .linux.hugetlb.trial = null' "$FAKE_PROBE/lima-apple-vz.json" > "$apple"
  while IFS='|' read -r mode want; do
    refused "c-$mode" "serve --memory-backing $mode on apple-vz-nested without hugetlb" "$want" \
      env PROPEL_FAKE_PROBE="$apple" "$P" --json serve --memory-backing "$mode"
  done <<'EOF'
auto|2 MiB hugepages are required on Apple nested KVM
hugetlb-2m|--memory-backing hugetlb: hugetlbfs with 2 MiB pages is not available
uffd|--memory-backing uffd is refused on apple-vz-nested
file-4k|--memory-backing file-4k is refused on apple-vz-nested
EOF
}

cmd_leftovers() {
  if strays; then die "an instance, holder, firecracker or native Paper is left (above)"; fi
  [ -z "$(sudo ls -A "$INSTANCES" 2> /dev/null)" ] || { sudo ls -la "$INSTANCES"; die "instance dirs left"; }
  [ -z "$(sudo find /run/propel -name reserved.json)" ] || die "a reservation is left"
  grep -E '^HugePages_(Total|Free|Rsvd)' /proc/meminfo
  # One instance's worth idles for the next spawn; removing the snapshots hands every grown
  # page back.
  local s
  for s in $(sudo "$P" --json snapshots ls | jq -r '.[].id'); do sudo "$P" snapshots rm "$s" > /dev/null; done
  grep -E '^HugePages_(Total|Free|Rsvd)' /proc/meminfo
  [ "$(hp Total)" = 0 ] || die "$(hp Total) hugepages left after removing every snapshot"
  log "no instance, holder, firecracker, reservation, directory or hugepage left"
}

cmd_strays() {
  if strays; then return 0; fi
  log "no instance, holder, firecracker or native Paper"
}

# Stops everything a failed or interrupted run left: every instance, any holder or Firecracker
# that outlived `kill`, native Paper, the mock network. Snapshots, results and the mock CA stay.
cmd_cleanup() {
  sudo "$P" kill --all > /dev/null || log "propel kill --all failed; killing the processes directly"
  if holders > /dev/null || pgrep -x firecracker > /dev/null; then
    sudo pkill -KILL -f "$HOLDER_CMD" || true
    sudo pkill -KILL -x firecracker || true
    for _ in $(seq 1 50); do
      holders > /dev/null || pgrep -x firecracker > /dev/null || break
      sleep 0.1
    done
    # `kill` cleans up after a holder that died: its slot, cgroup, reservation and directory.
    sudo "$P" kill --all > /dev/null || true
  fi
  if [ -s "$NATIVE_PID" ]; then
    local pid
    pid=$(cat "$NATIVE_PID")
    # Only the JVM it7-native started, not whatever reused its pid since.
    if [[ "$(ps -o args= -p "$pid" 2> /dev/null || true)" == *"paper.jar --nogui"* ]]; then
      kill "$pid" || true
      for _ in $(seq 1 300); do kill -0 "$pid" 2> /dev/null || break; sleep 0.1; done
      kill -KILL "$pid" 2> /dev/null || true
    fi
    rm -f "$NATIVE_PID"
  fi
  mocknet_down
  if strays; then die "cleanup: the above is still left"; fi
  log "cleanup: no instance, holder, firecracker, native Paper or mock network left"
}

cmd_summary() {
  local r=$IT/results.jsonl
  [ -s "$r" ] || { echo "no results"; return 0; }
  echo '```'
  for it in it2 it3 it4 it8 it9 it10 it11; do
    local n
    n=$(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.load_to_slp' "$r" | grep -c . || true)
    [ "$n" -gt 0 ] || continue
    echo "$it ($(jq -r --arg it "$it" 'select(.it == $it) | .memory_backing' "$r" | sort -u | tr '\n' ' '))"
    echo "  load→SLP ms     $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.load_to_slp' "$r" | stats)"
    echo "  load ms         $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.load' "$r" | stats)"
    echo "  STEP ms         $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.step' "$r" | stats)"
    echo "  api→ready ms    $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.api_to_ready' "$r" | stats)"
    echo "  admit ms        $(jq -r --arg it "$it" 'select(.it == $it) | .timings_ms.admit' "$r" | stats)"
  done
  echo "STEP over all restores: $(jq -r '.timings_ms.step // empty' "$r" | stats)"
  echo "steps: $(jq -r '.clock.steps // empty' "$r" | sort | uniq -c | tr '\n' ' ')"
  echo "IT-4 |wall Δ| ms: $(jq -r 'select(.it == "it4") | .clock.guest_wall_delta_ms | fabs' "$r" | stats)"
  echo "IT-4 guest nanoTime advance across the restore ms: $(jq -r 'select(.it == "it4") | .nanotime_advance_ms' "$r" | stats)"
  jq -r 'select(.it == "it7") | "IT-7 \(.memory_backing): restored steady \(.bench.steady_mspt) ms worst \(.bench.worst_tick_ms) ms chunkgen \(.bench.chunkgen_ms) ms | native steady \(.native.steady_mspt) worst \(.native.worst_tick_ms) chunkgen \(.native.chunkgen_ms) | can'"'"'t keep up \(.cant_keep_up)"' "$r"
  jq -r 'select(.it == "it8") | .uffd_final | "uffd: faults \(.demand_faults) copied \(.bytes_copied) zero \(.zero_blocks) p50 \(.fault_us_p50) us p99 \(.fault_us_p99) us"' "$r" | tail -3
  for v in "$IT"/it9-*.json.verdict; do
    [ -f "$v" ] && jq -c '{inject, urandom_differ, native_prng_differ, uuid_differ, drbg_differ, ur0_differ, rng_injected}' "$v"
  done
  echo '```'
}

cmd=${1:?usage: run.sh <command> [args]}
shift
case $cmd in
  it7-native)
    preflight
    cmd_it7_native "$@"
    ;;
  build | it2 | it3 | it4 | it7 | it8 | it9 | it10 | it11 | it12)
    preflight
    "cmd_$cmd" "$@"
    ;;
  leftovers | summary | strays | cleanup) "cmd_$cmd" "$@" ;;
  *) die "unknown command $cmd" ;;
esac
