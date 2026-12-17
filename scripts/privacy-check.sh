#!/usr/bin/env bash
# Fails if personal data (AGENTS.md "Public-Repo Privacy Hygiene") is in any tracked file, binaries
# included; with `--cached`, in the index (what a commit would record: the pre-commit hook); with
# `--commits <rev-range>`, in any commit's author, committer or message.
# Every occurrence is checked on its own, so an allowed match can't hide a real one on the same
# line. The patterns use bracket classes so this script never matches itself.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

mode=files range=''
cached=()
case "${1:-}" in
  "") ;;
  --cached) cached=(--cached) ;;
  --commits) mode=commits range=${2:?--commits needs a revision range} ;;
  *) echo "usage: $0 [--cached | --commits <rev-range>]" >&2; exit 2 ;;
esac
if [ "$mode" = commits ]; then
  # Read once up front so a bad range fails here instead of looking like "no matches".
  log=$(git log --format='commit %H%nauthor %an <%ae>%ncommitter %cn <%ce>%n%B' "$range")
fi

# Matches as `<where>:<line>:<occurrence>`. grep/git grep exit 1 means "no match"; anything above
# is a real failure (a broken pattern, a bad range) and must not read as "clean".
matches() {
  local re=$1 rc=0
  if [ "$mode" = files ]; then
    git grep ${cached[@]+"${cached[@]}"} -noaiE "$re" -- . || rc=$?
  else
    printf '%s\n' "$log" | grep -noaiE "$re" | sed 's/^/log:/' || rc=$?
  fi
  if [ "$rc" -gt 1 ]; then
    echo "privacy check: search for /$re/ failed (exit $rc)" >&2
    exit 2
  fi
}

fail=0
# check WHAT REGEX [ALLOWED [EXACT]]: ALLOWED is matched against the whole occurrence text in
# lower case, EXACT against it as written (the search itself ignores case).
check() {
  local what=$1 re=$2 allowed=${3:-} exact=${4:-} hits
  hits=$(matches "$re")
  if [ -n "$allowed$exact" ]; then
    hits=$(printf '%s\n' "$hits" | awk -v ok="$allowed" -v cs="$exact" '{
      m = $0; sub(/^[^:]*:[0-9]+:/, "", m)
      if (!((ok != "" && tolower(m) ~ ok) || (cs != "" && m ~ cs))) print
    }')
  fi
  hits=$(printf '%s\n' "$hits" | sed '/^$/d')
  if [ -n "$hits" ]; then
    echo "privacy: $what"
    printf '%s\n' "$hits" | sed 's/^/  /'
    fail=1
  fi
}

# Mojang's public endpoint, all lower case as Mojang spells it (in the captured discovery document
# IT-18's mock serves), is no home; a macOS home is `/Users/<name>`, so any capital is flagged.
check "macOS home path"   '[/]Users[/][A-Za-z0-9._-]+' '' '^[/]users[/]profiles$'
check "Windows home path" '[A-Z]:[\\]+Users[\\]+[A-Za-z0-9._-]+'
check "Linux home path"   '[/]home[/][A-Za-z0-9._-]+' '^[/]home[/](u|runner|user)$'
check "private notes dir" '[a-z0-9]+[-]local[-]docs'
# Every email must be a GitHub noreply address, GitHub's own web-flow committer (the merge commit
# a `pull_request` checkout builds, a merge from the web UI) or a reserved example domain.
check "email address"     '[A-Za-z0-9._%+-]+[@][A-Za-z0-9-]+([.][A-Za-z0-9-]+)*[.][a-z]{2,}' \
                          '^(.*[@](users[.]noreply[.]github[.]com|example[.](com|org|net))|noreply[@]github[.]com)$'

if [ "$fail" -ne 0 ]; then
  echo "privacy check failed: remove the personal data above (see AGENTS.md)" >&2
  exit 1
fi
if [ "$mode" = files ]; then
  echo "privacy check: clean ($(git ls-files | wc -l | tr -d ' ') tracked files)"
else
  echo "privacy check: clean ($(git rev-list --count "$range") commits in $range)"
fi
