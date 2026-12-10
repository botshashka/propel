# shellcheck shell=bash disable=SC2024 # outputs belong to the runner user, not root
# Shared helpers of the restore integration tests (spec §7.2), sourced by tests/it/run.sh.
#
# Needs: root via sudo, /dev/kvm, jq, curl, python3; PROPEL = the propel binary; IT = a scratch
# directory (results land in $IT/results.jsonl, one JSON object per measured restore).

set -euo pipefail

P=${PROPEL:?set PROPEL to the propel binary}
IT=${IT:?set IT to a scratch directory}
mkdir -p "$IT"
INSTANCES=/run/propel/instances
# The ladder's log scan (spec §7.2 ladder row 7).
BAD_LOG='ERROR|Exception|Watchdog|Can.t keep up|netty|SQLITE_IOERR|DO NOT REPORT'

log() { printf '[%s] %s\n' "$(date +%T.%3N)" "$*" >&2; }
die() { log "FAIL: $*"; exit 1; }
sp() { sudo "$P" "$@"; }
# Wall-clock ms, only for comparisons with a wall clock: the runner's clock can be stepped
# (hypervisor time sync), so intervals use `mono_ms` (/proc/uptime, 10 ms resolution).
now_ms() { date +%s%3N; }
mono_ms() {
  local up
  read -r up _ < /proc/uptime
  echo $((10#${up/./} * 10))
}
strip_ansi() { sed 's/\x1b\[[0-9;]*m//g'; }

# `spawn_into FILE ARGS…`: `propel --json spawn ARGS…` into FILE (stderr kept next to it).
spawn_into() {
  local out=$1
  shift
  if ! sudo "$P" --json spawn "$@" > "$out" 2> "$out.err"; then
    cat "$out.err" >&2
    return 1
  fi
}

# Fields of the instance JSON in FILE.
id_of() { jq -r .id "$1"; }
game_host() { jq -r '.ports[0].host' "$1"; }
probe_url() { echo "http://$(jq -r '.ports[] | select(.guest == 8123) | .direct' "$1")"; }
idir() { echo "$INSTANCES/$(id_of "$1")"; }
# `propel debug …` against the instance in FILE.
idebug() {
  local f=$1
  shift
  sudo env PROPEL_INSTANCE_DIR="$(idir "$f")" "$P" debug "$@"
}
gsh() { idebug "$1" exec --shell -- sh -c "$2"; }
probe() { curl -fsS --max-time 10 "$(probe_url "$1")$2"; }

kill_inst() { sp kill "$(id_of "$1")" > /dev/null; }

# Records one measured restore: the instance JSON plus `extra` (a jq object expression).
record() {
  local f=$1 it=$2 extra=${3:-'{}'}
  jq -c --arg it "$it" --arg runner "${RUNNER_LABEL:-local}" "{it: \$it, runner: \$runner, id, memory_backing, timings_ms, clock, uffd} + $extra" "$f" >> "$IT/results.jsonl"
}

# Median and p95 of numbers on stdin.
stats() {
  sort -g | awk '{a[NR]=$1} END {
    if (NR == 0) { print "n=0"; exit }
    m = (NR % 2) ? a[(NR + 1) / 2] : (a[NR / 2] + a[NR / 2 + 1]) / 2
    p = a[int(NR * 0.95 + 0.999999)]; if (p == "") p = a[NR]
    printf "n=%d median=%.1f p95=%.1f min=%.1f max=%.1f\n", NR, m, p, a[1], a[NR]
  }'
}
median() { stats | sed -E 's/.*median=([0-9.]+).*/\1/'; }

# The timers' counters now: `<sched> <timer> <schedMinGapMs> <timerMinGapMs> <host ms>
# <guest nanoTime ms since the probe's enable>`.
timer_sample() {
  probe "$1" /state | jq -r '"\(.sched) \(.timer) \(.schedMinGapMs) \(.timerMinGapMs) \(.nanosSinceEnableMs)"'
}

# Ladder row 8: over the window between two samples, neither the SES nor the Timer bursts
# (excess ≤ 2 runs, min gap ≥ 50 ms). Both run every 500 ms from 500 ms after enable, so their
# counts against guest nanoTime also catch a storm that ended before the first sample (a
# wall-clock Timer catching up a +24 h step runs 172,800 times). Windows are guest nanoTime,
# read with the counts: the clock the timers run on, which no host clock step moves.
timers_ok() {
  local a b
  read -r -a a <<< "$2"
  read -r -a b <<< "$3"
  local dt=$((b[4] - a[4]))
  local expect=$(((dt + 250) / 500))
  local ds=$((b[0] - a[0])) dtm=$((b[1] - a[1]))
  log "timers over ${dt} ms: sched +$ds timer +$dtm (expected ~$expect), min gaps ${b[2]} / ${b[3]} ms"
  [ $((ds - expect)) -le 2 ] || die "$1: SES burst (+$ds in ${dt} ms)"
  [ $((dtm - expect)) -le 2 ] || die "$1: Timer burst (+$dtm in ${dt} ms)"
  awk -v s="${b[2]}" -v t="${b[3]}" 'BEGIN { exit !((s < 0 || s >= 50) && (t < 0 || t >= 50)) }' \
    || die "$1: a timer ran twice within 50 ms (catch-up storm)"
  local due=$((b[4] / 500))
  [ "${b[0]}" -le $((due + 2)) ] && [ "${b[1]}" -le $((due + 2)) ] \
    || die "$1: sched ${b[0]} / timer ${b[1]} runs in ${b[4]} ms of guest nanoTime (≤ $((due + 2)) due)"
}

# The Paper log since the restore, ANSI-stripped.
restored_log() { sp logs "$(id_of "$1")" | strip_ansi; }

# Ladder row 7: nothing bad logged since the snapshot point.
log_clean() {
  local f=$1 bad
  bad=$(restored_log "$f" | grep -E "$BAD_LOG" || true)
  if [ -n "$bad" ]; then
    printf '%s\n' "$bad" >&2
    die "$(id_of "$f"): the log since the restore has error lines"
  fi
}

# Ladder row 6: LuckPerms' watch-files covers a new directory's inode (inotify wd in the JVM's
# fdinfo), and the probe's own WatchService sees events.
watch_ok() {
  local f=$1 tag=$2 pid before
  pid=$(idebug "$f" control '{"op":"health"}' | jq -r .java.pid)
  before=$(probe "$f" /state | jq .watchEvents)
  gsh "$f" "D=/srv/server/plugins/LuckPerms/wt-$tag; mkdir \$D; touch /srv/server/plugins/LuckPerms/touch-$tag
    INO=\$(printf '%x' \$(stat -c %i \$D)); ok=0
    for i in \$(seq 1 300); do
      for fd in /proc/$pid/fd/*; do case \"\$(readlink \$fd 2>/dev/null)\" in *inotify*) grep -q \"ino:\$INO \" /proc/$pid/fdinfo/\${fd##*/} && ok=1;; esac; done
      [ \$ok = 1 ] && break; sleep 0.01
    done
    [ \$ok = 1 ]" > /dev/null || die "$(id_of "$f"): LuckPerms' watch didn't cover a new directory"
  for _ in $(seq 1 50); do
    [ "$(probe "$f" /state | jq .watchEvents)" -ge $((before + 2)) ] && return 0
    sleep 0.1
  done
  die "$(id_of "$f"): the probe's WatchService saw < 2 events"
}

# The per-restore ladder (spec §7.2): SLP, /bump, /state, /spark, exec --expect, WatchService,
# log scan, timers. `bump` is the dbBump the first /bump must return (snapshot + 1 = 1).
ladder() {
  local f=$1 tag=$2 bump=${3:-1} id s1 s2 st
  id=$(id_of "$f")
  "$P" ping "$(game_host "$f")" --json --timeout 5s | jq -e '.version == "Paper 26.3"' > /dev/null \
    || die "$id: SLP"
  s1=$(timer_sample "$f")
  probe "$f" /bump | jq -e --argjson b "$bump" '.ok == true and .err == "" and .dbBump == $b' > /dev/null \
    || die "$id: /bump: $(probe "$f" /state)"
  st=$(probe "$f" /state)
  echo "$st" | jq -e '.binds == 1 and .listenerClosed == false and .dbErrors == 0' > /dev/null \
    || die "$id: /state $st"
  if [ -z "${LISTENER:-}" ]; then
    LISTENER=$(echo "$st" | jq .listenerId)
  fi
  echo "$st" | jq -e --argjson l "$LISTENER" '.listenerId == $l' > /dev/null \
    || die "$id: the listener isn't the snapshot's"
  probe "$f" /spark | jq -e '.api == true' > /dev/null || die "$id: /spark"
  sp exec "$id" "lp creategroup g$tag" --expect "g$tag was successfully created" --timeout 10s > /dev/null \
    || die "$id: exec --expect"
  watch_ok "$f" "$tag"
  sleep 1
  s2=$(timer_sample "$f")
  timers_ok "$id" "$s1" "$s2"
  log_clean "$f"
}

# The setup every job shares: the mock network of IT-4 and its zone at build time.
mocknet_up() {
  local dir=$IT/mocknet
  mkdir -p "$dir"
  sudo ip link add pit0 type dummy 2> /dev/null || true
  sudo ip link set pit0 up
  for a in 53 10 11 12 13 14; do sudo ip addr replace "198.18.0.$a/32" dev pit0; done
  # Slots reach it through the host's INPUT, which Propel's chain closes to them: the test's
  # ACCEPT goes first in that chain (Propel re-creates the chain only when its own rules are
  # missing, and this lays them down exactly).
  if ! sudo iptables -w -C PROPEL-INPUT -i 'pvh+' -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP 2> /dev/null; then
    sudo iptables -w -N PROPEL-INPUT 2> /dev/null || true
    sudo iptables -w -F PROPEL-INPUT
    sudo iptables -w -A PROPEL-INPUT -i 'pvh+' -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP
  fi
  sudo iptables -w -C INPUT -j PROPEL-INPUT 2> /dev/null || sudo iptables -w -I INPUT -j PROPEL-INPUT
  sudo iptables -w -C PROPEL-INPUT -i 'pvh+' -d 198.18.0.0/24 -j ACCEPT 2> /dev/null \
    || sudo iptables -w -I PROPEL-INPUT 1 -i 'pvh+' -d 198.18.0.0/24 -j ACCEPT
  [ -f "$dir/ca.pem" ] || python3 tests/it/mocknet.py ca "$dir"
  echo '{"pos.it.test": "198.18.0.10"}' > "$dir/zone.json"
  if ! pgrep -f "mocknet.py serve" > /dev/null; then
    sudo setsid nohup python3 tests/it/mocknet.py serve "$dir" > "$dir/serve.log" 2>&1 < /dev/null &
    for _ in $(seq 1 50); do grep -q serving "$dir/serve.log" 2> /dev/null && break; sleep 0.1; done
    grep -q serving "$dir/serve.log" || { cat "$dir/serve.log"; die "mocknet didn't start"; }
  fi
}
