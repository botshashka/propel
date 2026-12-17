#!/usr/bin/env bash
# Points this clone's git hooks at .githooks/ (once per clone).
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
git config core.hooksPath .githooks
echo "git hooks: .githooks (pre-commit, commit-msg, pre-push)"
