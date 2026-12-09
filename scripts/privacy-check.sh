#!/usr/bin/env bash
# Fails if any tracked file carries personal data (CLAUDE.md "Public-Repo Privacy Hygiene").
# Every occurrence is checked on its own, so an allowed match can't hide a real one on the same
# line. The patterns use bracket classes so this script never matches itself.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

fail=0
# check WHAT REGEX [ALLOWED]: ALLOWED is matched against the whole occurrence text.
check() {
  local what=$1 re=$2 allowed=${3:-} hits
  hits=$(git grep -noIiE "$re" -- . || true)
  if [ -n "$allowed" ]; then
    hits=$(printf '%s\n' "$hits" | awk -v ok="$allowed" '{ m = $0; sub(/^[^:]*:[0-9]+:/, "", m); if (tolower(m) !~ ok) print }')
  fi
  hits=$(printf '%s\n' "$hits" | sed '/^$/d')
  if [ -n "$hits" ]; then
    echo "privacy: $what"
    printf '%s\n' "$hits" | sed 's/^/  /'
    fail=1
  fi
}

check "macOS home path"   '[/]Users[/][A-Za-z0-9._-]+'
check "Windows home path" '[A-Z]:[\\]+Users[\\]+[A-Za-z0-9._-]+'
check "Linux home path"   '[/]home[/][A-Za-z0-9._-]+' '^[/]home[/](u|runner|user)$'
check "private notes dir" '[a-z0-9]+[-]local[-]docs'
# Every email must be a GitHub noreply address or a reserved example domain.
check "email address"     '[A-Za-z0-9._%+-]+[@][A-Za-z0-9-]+([.][A-Za-z0-9-]+)*[.][a-z]{2,}' \
                          '[@](users[.]noreply[.]github[.]com|example[.](com|org|net))$'

if [ "$fail" -ne 0 ]; then
  echo "privacy check failed: remove the personal data above (see CLAUDE.md)" >&2
  exit 1
fi
echo "privacy check: clean ($(git ls-files | wc -l | tr -d ' ') tracked files)"
