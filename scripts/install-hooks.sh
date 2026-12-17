#!/usr/bin/env bash
# Points this clone's git hooks at .githooks/ (once per clone): privacy and rustfmt before a
# commit, Conventional Commits for its message, CI's push gates before a push.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
git config core.hooksPath .githooks
echo "git hooks: .githooks (pre-commit, commit-msg, pre-push)"
