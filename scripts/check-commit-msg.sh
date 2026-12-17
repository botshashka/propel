#!/usr/bin/env bash
# Conventional Commits (AGENTS.md "Commit Convention"): `<type>[(scope)][!]: <description>`.
#
#   scripts/check-commit-msg.sh FILE           # a commit message file (the commit-msg hook)
#   scripts/check-commit-msg.sh --title TEXT   # a PR title, which becomes the squash commit
#
# A message file's first line that isn't a `#` comment is its subject. git's own subjects
# (`Merge …`, `Revert "…"`, `Reapply "…"`, `fixup!` / `squash!` / `amend!`) pass there; a PR
# title must be conventional. Tested in xtask/src/policy.rs.
set -uo pipefail

types='feat|fix|perf|refactor|docs|test|chore|ci|build'
re="^($types)(\([A-Za-z0-9._/,-]+\))?!?: [^[:space:]]"

case ${1-} in
  --title)
    subject=${2-}
    git_own=0
    ;;
  '' | -*)
    echo "usage: $0 FILE | --title TEXT" >&2
    exit 2
    ;;
  *)
    if [ ! -r "$1" ]; then
      echo "check-commit-msg: cannot read $1" >&2
      exit 2
    fi
    subject=$(grep -v '^#' "$1" | grep -m1 -v '^[[:space:]]*$')
    git_own=1
    ;;
esac

if [[ $subject =~ $re ]]; then
  exit 0
fi
if [ "$git_own" = 1 ] && [[ $subject =~ ^(Merge\ |Revert\ \"|Reapply\ \"|fixup!\ |squash!\ |amend!\ ) ]]; then
  exit 0
fi
{
  echo "not a Conventional Commit subject: \"$subject\""
  echo "  expected <type>[(scope)][!]: <description>, with type one of: ${types//|/, }"
} >&2
exit 1
