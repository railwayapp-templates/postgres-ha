#!/usr/bin/env bash
# .github/scripts/etcd-latest-version.sh picks the newest release of the Dockerfile's minor
# line and never answers with something older than the Dockerfile default.
set -euo pipefail
cd "$(dirname "$0")/.."

floor=$(sed -n 's/^ARG ETCD_VERSION=\(.*\)$/\1/p' etcd/Dockerfile)
line=${floor%.*}
major=${line%.*}
pick() { printf '%s\n' "$@" | ./.github/scripts/etcd-latest-version.sh --pick; }
expect() { # $1 want, $2 what, rest: tags
  local want="$1" what="$2" got; shift 2
  got=$(pick "$@")
  [ "$got" = "$want" ] || { echo "FAIL: $what: want $want, got $got" >&2; exit 1; }
}

expect "${line}.999" "newest release of the line" \
  "v${line}.20" "v${line}.999" "v${line}.100"
expect "${line}.999" "arch and pre-release tags are not releases" \
  "v${line}.999" "v${line}.1000-arm64" "v${line}.1000-rc.0" "v${line}.1000-amd64"
expect "${line}.999" "other minor lines are ignored" \
  "v${line}.999" "v${major}.999.1" "v${line}0.5" "v$((major + 1)).0.0" "latest"
expect "$floor" "never older than the Dockerfile default" \
  "v${line}.0" "v${major}.0.9"
expect "$floor" "nothing to choose from" ""

echo "PASS: etcd version resolver"
