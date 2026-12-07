#!/usr/bin/env bash
# Prints the etcd version the image is built on: the newest upstream patch
# release of the minor line that the Dockerfile's ETCD_VERSION default names.
#
# Upstream publishes exact tags only (v3.6.17, never a floating v3.6), so a
# version written down stands still until someone edits it. The build
# workflow, the e2e workflow and the local harness all ask this script, and
# the fleet's etcd members follow the published image by digest: a patch
# release reaches them the night after upstream ships it.
#
# The Dockerfile default is both the line and the floor: the answer is never
# older than it. Moving to another minor line is an edit of that default.
#
# This file lives outside etcd/ on purpose: the build workflow's content key
# hashes that directory, and a change in it re-mints the image and restarts
# every etcd member in the fleet.
#
#   etcd-latest-version.sh          newest patch upstream (fails if quay cannot be listed)
#   etcd-latest-version.sh --pick   the same choice over tag names read from stdin
set -uo pipefail

dockerfile="$(cd "$(dirname "$0")/../.." && pwd)/etcd/Dockerfile"
floor=$(sed -n 's/^ARG ETCD_VERSION=\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)$/\1/p' "$dockerfile" | head -1)
if [ -z "$floor" ]; then
  echo "etcd-latest-version.sh: no ETCD_VERSION=X.Y.Z default in $dockerfile" >&2
  exit 1
fi
line=${floor%.*}
line_re="^v${line//./\\.}\\.[0-9]+\$"

# Release tags of the line only: v3.6.18, not v3.6.18-arm64 or v3.6.18-rc.0.
pick() {
  { grep -E "$line_re" | sed 's/^v//'; echo "$floor"; } | sort -V | tail -1
}

if [ "${1:-}" = "--pick" ]; then
  pick
  exit 0
fi

# quay.io serves 100 tags a page; follow the Link header to the end.
list_tags() {
  local url="https://quay.io/v2/coreos/etcd/tags/list?n=100" headers page next
  headers=$(mktemp) || return 1
  while [ -n "$url" ]; do
    if ! page=$(curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 -D "$headers" "$url"); then
      rm -f "$headers"
      return 1
    fi
    printf '%s\n' "$page" | jq -r '.tags[]?' || { rm -f "$headers"; return 1; }
    next=$(grep -i '^link:' "$headers" | tr -d '\r' | sed -n 's/.*<\([^>]*\)>; *rel="next".*/\1/p' || true)
    url=${next:+https://quay.io${next}}
  done
  rm -f "$headers"
}

if ! tags=$(list_tags); then
  echo "etcd-latest-version.sh: could not list quay.io/coreos/etcd tags" >&2
  exit 1
fi
# A listing without a single release of the line is a broken listing, not news.
if ! printf '%s\n' "$tags" | grep -qE "$line_re"; then
  echo "etcd-latest-version.sh: quay.io lists no v${line}.N tag" >&2
  exit 1
fi
printf '%s\n' "$tags" | pick
