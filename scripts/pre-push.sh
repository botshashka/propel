#!/usr/bin/env bash
# The checks CI runs on every push, run locally before pushing (any host with a Rust toolchain).
#
#   scripts/pre-push.sh            # everything this host can run; missing tools are skipped
#   scripts/pre-push.sh --fast     # fmt, host clippy, tests, privacy (no cross-target clippy)
#   scripts/pre-push.sh --strict   # a skipped check fails the run (all tools required)
#
# As a git hook (git passes the remote's name and URL, which are ignored):
#   ln -s ../../scripts/pre-push.sh .git/hooks/pre-push
#
# What it runs, mirroring .github/workflows:
#   privacy      scripts/privacy-check.sh on tracked files and on every commit in HEAD (ci.yml)
#   fmt          cargo fmt --all --check (ci.yml, macos.yml)
#   clippy       cargo clippy --workspace --all-targets -D warnings, on this host (ci.yml, …)
#   test         cargo test --workspace (ci.yml, macos.yml; windows.yml's on a Windows host)
#   cross        clippy for aarch64/x86_64-unknown-linux-musl and x86_64-pc-windows-gnu through
#                cargo-zigbuild (needs cargo-zigbuild, zig and the rustup targets)
#   shell        bash -n and shellcheck -x on the IT and helper scripts (kvm-acceptance.yml)
#
# Not covered (CI or a KVM host only): the KVM integration tests (kvm-it.yml: dispatch the
# affected ones with `gh workflow run kvm-it.yml --ref BRANCH -f only="it15w it17"`), the
# root-only `--ignored` tests, tests on real Windows and macOS, and the reproducible jar builds
# (`cargo xtask agent --check`, also `flush-plugin` and `renew-agent`; they need the pinned JDK).
set -uo pipefail

fast=0
strict=0
for a in "$@"; do
  case $a in
    --fast) fast=1 ;;
    --strict) strict=1 ;;
    -h | --help)
      sed -n '2,/^set -uo/p' "$0" | sed '$d; s/^# \{0,1\}//'
      exit 0
      ;;
    --*)
      echo "pre-push: unknown option $a (see --help)" >&2
      exit 2
      ;;
    *) ;; # a git hook's remote name and URL
  esac
done

cd "$(git rev-parse --show-toplevel)" || exit 2
cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
case ":$PATH:" in *":$cargo_bin:"*) ;; *) [ -d "$cargo_bin" ] && PATH="$cargo_bin:$PATH" ;; esac

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) host=windows ;;
  Darwin) host=macos ;;
  *) host=linux ;;
esac

results=()
failed=0
skipped=0

# `step NAME COMMAND…`: runs COMMAND, recording pass or fail with its time.
step() {
  local name=$1 t0 rc
  shift
  printf '\n\033[1m== %s\033[0m: %s\n' "$name" "$*"
  t0=$(date +%s)
  "$@"
  rc=$?
  if [ "$rc" = 0 ]; then
    results+=("ok    $name ($(($(date +%s) - t0)) s)")
  else
    results+=("FAIL  $name (exit $rc)")
    failed=$((failed + 1))
  fi
}

# `skip NAME WHY`: records a check this host can't run.
skip() {
  printf '\n\033[1m== %s\033[0m: skipped: %s\n' "$1" "$2"
  results+=("skip  $1: $2")
  skipped=$((skipped + 1))
}

have() { command -v "$1" > /dev/null 2>&1; }

step "privacy (files)" scripts/privacy-check.sh
step "privacy (commits)" scripts/privacy-check.sh --commits HEAD
step fmt cargo fmt --all --check
if [ "$host" = windows ]; then
  step clippy cargo clippy --workspace --exclude propel-guest-init --all-targets -- -D warnings
  step test cargo test --workspace --exclude propel-guest-init --no-fail-fast
else
  step clippy cargo clippy --workspace --all-targets -- -D warnings
  step test cargo test --workspace
fi

if [ "$fast" = 1 ]; then
  skip cross "--fast"
elif ! have cargo-zigbuild || ! have zig; then
  skip cross "needs cargo-zigbuild and zig on PATH (cargo install cargo-zigbuild; zig from ziglang.org)"
else
  installed=$(rustup target list --installed 2> /dev/null || true)
  for t in aarch64-unknown-linux-musl x86_64-unknown-linux-musl x86_64-pc-windows-gnu; do
    if ! grep -qx "$t" <<< "$installed"; then
      skip "cross $t" "rustup target add $t"
    elif [ "$t" = x86_64-pc-windows-gnu ]; then
      step "cross $t" cargo-zigbuild clippy --workspace --exclude propel-guest-init --all-targets --target "$t" -- -D warnings
    else
      step "cross $t" cargo-zigbuild clippy --workspace --all-targets --target "$t" -- -D warnings
    fi
  done
fi

scripts=(tests/it/*.sh scripts/*.sh examples/*/*.sh .github/actions/*/*.sh)
# shellcheck disable=SC2016 # expanded by the inner bash
step "shell syntax" bash -c 'for f in "$@"; do bash -n "$f" || exit 1; done' _ "${scripts[@]}"
if have shellcheck; then
  step shellcheck shellcheck -x "${scripts[@]}"
else
  skip shellcheck "install shellcheck"
fi

printf '\n\033[1m== summary\033[0m\n'
printf '  %s\n' "${results[@]}"
if [ "$failed" -gt 0 ]; then
  echo "pre-push: $failed check(s) failed"
  exit 1
fi
if [ "$strict" = 1 ] && [ "$skipped" -gt 0 ]; then
  echo "pre-push: $skipped check(s) skipped (--strict)"
  exit 1
fi
if [ "$skipped" -gt 0 ]; then
  echo "pre-push: all run checks passed ($skipped skipped)"
else
  echo "pre-push: all checks passed"
fi
