#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Installs `propel-engine` as /usr/local/bin/propel-engine for setup-engine's action.yml:
# BINARY_PATH if set, else the release VERSION (a tag or `latest`) of propelmc/engine,
# verified against the release's SHA256SUMS. Outputs `binary`, `version` and `build-id` to
# $GITHUB_OUTPUT when it is set.
#
# Release assets: `propel-engine-<target>` (the static binary, e.g.
# propel-engine-x86_64-unknown-linux-musl) and `SHA256SUMS` (`sha256sum` lines for every
# binary). PROPEL_RELEASE_BASE replaces https://github.com/propelmc/engine/releases (a mirror,
# or a test).
set -euo pipefail

VERSION=${VERSION:-latest}
BINARY_PATH=${BINARY_PATH:-}
BASE=${PROPEL_RELEASE_BASE:-https://github.com/propelmc/engine/releases}
DEST=${PROPEL_INSTALL_DIR:-/usr/local/bin}

err() {
  echo "::error::$*" >&2
  exit 1
}

# `fetch URL FILE`: retries transient failures (429, 5xx, timeouts, refused connections), not 404.
fetch() {
  curl -fsSL --retry 6 --retry-delay 5 --retry-max-time 300 --retry-connrefused \
    --connect-timeout 20 -o "$2" "$1"
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if [ -n "$BINARY_PATH" ]; then
  [ -f "$BINARY_PATH" ] || err "binary-path: $BINARY_PATH is not a file"
  src=$BINARY_PATH
  echo "installing $BINARY_PATH"
else
  case "$(uname -m)" in
    x86_64 | amd64) target=x86_64-unknown-linux-musl ;;
    aarch64 | arm64) target=aarch64-unknown-linux-musl ;;
    *) err "no propel-engine release for $(uname -m)" ;;
  esac
  [[ $VERSION =~ ^(latest|v?[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.+-]+)?)$ ]] \
    || err "version: \"$VERSION\" is neither \`latest\` nor a release tag such as v0.1.0"
  if [ "$VERSION" = latest ]; then
    url=$BASE/latest/download
  else
    url=$BASE/download/v${VERSION#v}
  fi
  asset=propel-engine-$target
  echo "downloading $asset from $url"
  fetch "$url/$asset" "$tmp/$asset" || err "download of $url/$asset failed"
  fetch "$url/SHA256SUMS" "$tmp/SHA256SUMS" || err "download of $url/SHA256SUMS failed"
  want=$(awk -v a="$asset" '$2 == a || $2 == "*" a { print $1 }' "$tmp/SHA256SUMS")
  [ -n "$want" ] || err "SHA256SUMS of $VERSION lists no $asset"
  got=$(sha256sum "$tmp/$asset" | cut -d' ' -f1)
  [ "$got" = "$want" ] || err "$asset: sha256 $got, but SHA256SUMS says $want"
  echo "sha256 $got verified"
  src=$tmp/$asset
fi

bin=$DEST/propel-engine
sudo install -D -m 0755 "$src" "$bin"
v=$("$bin" version --json) || err "$bin doesn't run"
echo "$v"
version=$(jq -r .version <<< "$v")
build_id=$(jq -r .build_id <<< "$v")
# A dev build embeds a zero-byte guest init stub, which `propel-engine setup` refuses.
if [ "$(jq -r .guest_init_sha256 <<< "$v")" = null ]; then
  echo "::warning::$bin is a dev build without the guest init (build it with \`cargo xtask dist\`); \`propel-engine setup\` will refuse it"
fi
if [ -n "${GITHUB_OUTPUT:-}" ]; then
  {
    echo "binary=$bin"
    echo "version=$version"
    echo "build-id=$build_id"
  } >> "$GITHUB_OUTPUT"
fi
echo "installed propel-engine $version ($build_id) as $bin"
