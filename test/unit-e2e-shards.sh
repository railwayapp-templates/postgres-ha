#!/usr/bin/env bash
# The e2e workflow runs test/e2e-ha.sh as parallel shards (E2E_SHARD=K/N).
# Nothing but this check would notice a test that no shard runs: the shards
# of any N must run every test exactly once, and the workflow's matrix must
# name every shard of its total.
set -euo pipefail
cd "$(dirname "$0")/.."

fail() { echo "FAIL: $*" >&2; exit 1; }
list() { ./test/e2e-ha.sh --list; }

# What the workflow's e2e job excludes (those tests run in a job of their own).
wf=.github/workflows/e2e.yml
EXCLUDE=$(sed -n 's/^ *E2E_EXCLUDE: \(.*\)$/\1/p' "$wf")
[ -n "$EXCLUDE" ] || fail "$wf: no E2E_EXCLUDE to check the shards with"

for exclude in "" "$EXCLUDE"; do
  want=$(E2E_EXCLUDE="$exclude" list)
  [ -n "$want" ] || fail "the unsharded list is empty"
  [ -z "$(sort <<<"$want" | uniq -d)" ] || fail "ALL_TESTS names a test twice"
  for n in 1 2 3 4 5 7; do
    got=""
    for k in $(seq 1 "$n"); do
      shard=$(E2E_EXCLUDE="$exclude" E2E_SHARD="$k/$n" list) && [ -n "$shard" ] \
        || fail "shard $k/$n has nothing to run"
      got+="$shard"$'\n'
    done
    [ "$(sort <<<"$want")" = "$(sed '/^$/d' <<<"$got" | sort)" ] \
      || fail "shards 1/$n .. $n/$n do not run every test exactly once (E2E_EXCLUDE='$exclude')"
  done
done

excluded=$(E2E_EXCLUDE="$EXCLUDE" list)
for t in $EXCLUDE; do
  ! grep -qx "$t" <<<"$excluded" || fail "E2E_EXCLUDE left $t in the list"
done

# A shard the harness cannot run must stop it, not run nothing or everything.
count=$(list | wc -l)
for bad in 0/4 5/4 1/0 4 a/b 1/4/2 "$((count + 1))/$((count + 1))"; do
  if E2E_SHARD="$bad" list >/dev/null 2>&1; then
    fail "E2E_SHARD=$bad was accepted"
  fi
done

# Tests named on the command line run whatever the shard is.
[ "$(E2E_SHARD=2/4 ./test/e2e-ha.sh --list t_vanilla_boot)" = "t_vanilla_boot" ] \
  || fail "a named test did not survive E2E_SHARD"

# The workflow's matrix: `shard` is exactly 1 .. shard_total, and the job
# hands both to the harness.
total=$(sed -n 's/^ *shard_total: \[\([0-9]*\)\] *$/\1/p' "$wf")
shards=$(sed -n 's/^ *shard: \[\(.*\)\] *$/\1/p' "$wf" | tr -d ' ')
[[ "$total" =~ ^[1-9][0-9]*$ ]] || fail "$wf: no single shard_total: [N]"
[ "$shards" = "$(seq -s, 1 "$total" | sed 's/,$//')" ] \
  || fail "$wf: shard is [$shards], want 1 .. $total"
grep -qF 'E2E_SHARD: ${{ matrix.shard }}/${{ matrix.shard_total }}' "$wf" \
  || fail "$wf: the e2e job does not pass matrix.shard/matrix.shard_total as E2E_SHARD"

echo "PASS: e2e shards ($(wc -l <<<"$excluded" | tr -d ' ') tests over $total shards in $wf)"
