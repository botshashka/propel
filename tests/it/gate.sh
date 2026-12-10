#!/usr/bin/env bash
# Spec §7.3's acceptance table over every runner's acceptance.json (tests/it/run.sh acceptance).
#
#   tests/it/gate.sh [--full] RUNNER_DIR...   → gate.json and a Markdown table on stdout; exit 1
#                                               when a row fails
#
# Every runner must pass IT-1…IT-7 and IT-9…IT-12 with the warm-restore (load→SLP median
# ≤ 130 ms, p95 ≤ 180 ms), API→ready (median ≤ 150 ms) and prepare bars; IT-8 (forced uffd,
# median ≤ 300 ms) must pass on ≥ 2 Azure runners (its result on the others is reported, not
# gated); with --full, IT-4 must have run 10 × +24h and 10 × +30d with 60 s watches on ≥ 1
# runner and IT-2 must have 50 restores per runner. GATE_OUT names the gate.json (default
# ./gate.json).
set -euo pipefail

full=false
if [ "${1:-}" = --full ]; then
  full=true
  shift
fi
[ $# -gt 0 ] || {
  echo "usage: $0 [--full] RUNNER_DIR..." >&2
  exit 2
}

files=()
for d in "$@"; do
  [ -s "$d/acceptance.json" ] || {
    echo "gate: $d/acceptance.json is missing" >&2
    exit 1
  }
  files+=("$d/acceptance.json")
done

out=${GATE_OUT:-gate.json}
jq -s --argjson full "$full" '
  def ran($cmd; $args): any(.passed[]; .cmd == $cmd and ($args == null or .args == $args));
  def azure: .runner | test("Microsoft");
  # The CI regression gates (spec §7.3). A missing number (the IT never ran) fails its bar: in
  # jq, null <= 130 is true.
  def le($x; $bar): $x != null and $x <= $bar;
  map({
    runner,
    cloud: (if azure then "azure" elif (.runner | test("Amazon")) then "aws" else "other" end),
    correctness: (ran("it1"; null) and ran("it2"; null) and ran("it3"; null)
      and ([.passed[] | select(.cmd == "it4")] | length) >= 2
      and ran("it5"; null) and ran("it6"; null) and ran("it9"; null) and ran("it10"; null)
      and ran("it11"; null) and ran("it12"; null)),
    warm_median_ms: .it2.load_to_slp_ms.median,
    warm_p95_ms: .it2.load_to_slp_ms.p95,
    warm_n: .it2.restores,
    warm_ok: (le(.it2.load_to_slp_ms.median; 130) and le(.it2.load_to_slp_ms.p95; 180)
      and (($full | not) or .it2.restores == 50)),
    api_median_ms: .it2.api_to_ready_ms.median,
    api_ok: le(.it2.api_to_ready_ms.median; 150),
    tick_ok: ran("it7"; "hugetlb-2m"),
    clock_20: (ran("it4"; "+24h 10 60") and ran("it4"; "+30d 10 60")),
    parallel_ok: ran("it5"; null),
    critical_path_ms: .it1.forced_stats.critical_path_ms,
    cold_build_ms: .it1.cold_build_wall_ms,
    prepare_ok: ((.it1.cold_ok // false) and (.it1.critical_path_ok // false)),
    uffd_median_ms: .it8.load_to_slp_ms.median,
    uffd_ok: (ran("it8"; null) and ran("it7"; "uffd") and le(.it8.load_to_slp_ms.median; 300)),
    azure: azure
  }) as $r
  | {runners: $r,
     uffd_azure_passed: ([$r[] | select(.azure and .uffd_ok)] | length),
     clock_20_runners: ([$r[] | select(.clock_20)] | length),
     split: ($r | group_by(.cloud) | map({(.[0].cloud): length}) | add)}
  | .rows = {
      correctness: all($r[]; .correctness),
      warm_restore: all($r[]; .warm_ok),
      api_to_ready: all($r[]; .api_ok),
      tick_stability: all($r[]; .tick_ok),
      clock: (($full | not) or .clock_20_runners >= 1),
      parallel: all($r[]; .parallel_ok),
      prepare: all($r[]; .prepare_ok),
      uffd_fallback: (.uffd_azure_passed >= 2),
      runners: (($r | length) >= 4)
    }
  | .pass = all(.rows[]; .)' "${files[@]}" > "$out"

yn() { if [ "$1" = true ]; then echo "✅"; else echo "❌"; fi; }
echo "| runner | correctness | warm median / p95 (n) | API→ready median | IT-7 | prepare (critical path / cold) | IT-8 uffd median |"
echo "|---|---|---|---|---|---|---|"
jq -r 'def r: if . == null then null else . * 10 | round / 10 end;
  .runners[] | [
    .runner,
    (if .correctness then "✅" else "❌" end),
    "\(.warm_median_ms | r) / \(.warm_p95_ms | r) ms (\(.warm_n)) \(if .warm_ok then "✅" else "❌" end)",
    "\(.api_median_ms | r) ms \(if .api_ok then "✅" else "❌" end)",
    (if .tick_ok then "✅" else "❌" end),
    "\(.critical_path_ms | r) / \(.cold_build_ms | r) ms \(if .prepare_ok then "✅" else "❌" end)",
    "\(.uffd_median_ms | r) ms \(if .uffd_ok then "✅" else "❌ (not gated per runner)" end)"
  ] | "| " + join(" | ") + " |"' "$out"
echo
jq -r '"runners: \(.split | to_entries | map("\(.value) \(.key)") | join(", ")); IT-8 passed on \(.uffd_azure_passed) Azure runner(s) (bar: ≥ 2); IT-4 20/20 on \(.clock_20_runners) runner(s)"' "$out"
jq -r '.rows | to_entries[] | "- \(.key): \(if .value then "pass" else "FAIL" end)"' "$out"
pass=$(jq -r .pass "$out")
echo
echo "§7.3: $(yn "$pass") $([ "$pass" = true ] && echo pass || echo FAIL)"
[ "$pass" = true ]
