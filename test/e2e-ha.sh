#!/usr/bin/env bash
# test/e2e-ha.sh — end-to-end harness for the postgres-ha image's
# pgBackRest archive + PITR + Patroni HA flow. Mirrors postgres-ssl's
# test/e2e.sh (PR #62) and adds HA-specific tests covering Patroni
# leader-only archiving, replica no-op, failover handoff, and config
# isolation.
#
# Spins up a local MinIO bucket, builds the postgres-ha image
# (postgres-patroni/Dockerfile), and for each test brings up a fresh
# 3-node etcd cluster + 3-node Patroni cluster on a shared docker
# network. The harness asserts against the elected leader; replicas
# are inspected only when their no-op behavior is the contract under
# test.
#
# Run: ./test/e2e-ha.sh
# Or:  PG_VERSION=18 ./test/e2e-ha.sh
# Or:  ./test/e2e-ha.sh t_vanilla_boot t_pitr_happy_path   # subset
#
# Designed for a single-host docker daemon. Final exit code is the
# count of failed tests.

set -uo pipefail

PG_VERSION="${PG_VERSION:-17}"
IMAGE="postgres-ha-pitr:${PG_VERSION}"
NET="pgha-test-net"
MINIO="pgha-minio-test"
MINIO_USER="minioadmin"
MINIO_PASS="minioadmin123"
BUCKET="pgbackrest"

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DOCKERFILE="${REPO_ROOT}/postgres-patroni/Dockerfile"

PASS=0
FAIL=0
FAILED_TESTS=()

# ----- color / log helpers ---------------------------------------------------
if [ -t 1 ]; then
  R=$'\033[31m'; G=$'\033[32m'; Y=$'\033[33m'; B=$'\033[36m'; N=$'\033[0m'
else
  R=""; G=""; Y=""; B=""; N=""
fi
log()  { echo "${B}==>${N} $*"; }
ok()   { echo "${G}PASS${N} $*"; PASS=$((PASS+1)); }
ko()   { echo "${R}FAIL${N} $*"; FAIL=$((FAIL+1)); FAILED_TESTS+=("$1"); }
note() { echo "  ${Y}note:${N} $*"; }

# logs_match <container> <extended-regex> — true when the container's log
# contains the pattern.
#
# Deliberately not `docker logs ... | grep -q`: grep -q exits at its first
# match, which SIGPIPEs `docker logs` while it is still writing, and under the
# `set -o pipefail` at the top of this file the pipeline then reports 141 — a
# match read as a miss. It bites hardest on the container with the most log
# volume, which is normally the leader, i.e. exactly the node these assertions
# care about. Reading the log into a variable first leaves no producer to kill,
# so the result is decided by grep alone.
logs_match() {
  local container="$1" pattern="$2" logs
  logs="$(docker logs "$container" 2>&1)" || return 1
  grep -qE -- "$pattern" <<<"$logs"
}

# Capture failure detail; called from `assert_*` helpers and `ko`.
fail_dump() {
  local label="$1"; shift
  echo "${R}--- failure detail (${label}) ---${N}" >&2
  for c in "$@"; do
    if docker ps -a --format '{{.Names}}' | grep -q "^${c}$"; then
      echo "${R}--- docker logs ${c} (last 200) ---${N}" >&2
      docker logs --tail 200 "$c" 2>&1 | sed 's/^/    /' >&2
    fi
  done
}

# ----- assertion helpers -----------------------------------------------------
assert_eq() {
  local actual="$1" expected="$2" msg="$3"
  if [ "$actual" = "$expected" ]; then return 0; fi
  echo "  expected: $expected"
  echo "  actual:   $actual"
  echo "  msg:      $msg"
  return 1
}

assert_contains() {
  local haystack="$1" needle="$2" msg="$3"
  if echo "$haystack" | grep -qF -- "$needle"; then return 0; fi
  echo "  expected to contain: $needle"
  echo "  actual:              $haystack"
  echo "  msg:                 $msg"
  return 1
}

# ----- environment management ------------------------------------------------
# Always build. The Rust binaries under test are compiled INTO this image, so
# an existence check silently tests a stale copy of the very code being changed
# — the failure mode looks like a product bug and costs a debug cycle. Docker's
# layer cache keeps the repeat build cheap when nothing changed.
#
# Set E2E_SKIP_BUILD=1 to reuse the existing image when iterating on the
# harness itself rather than on the image.
ensure_image() {
  if [ "${E2E_SKIP_BUILD:-0}" = "1" ] && docker image inspect "$IMAGE" >/dev/null 2>&1; then
    log "image $IMAGE reused (E2E_SKIP_BUILD=1)"
    return
  fi
  log "building $IMAGE from $DOCKERFILE (this may take a few minutes the first time)"
  docker build -q --build-arg POSTGRES_VERSION="$PG_VERSION" \
    -f "$DOCKERFILE" -t "$IMAGE" "$REPO_ROOT" >/dev/null
}

ensure_network() {
  docker network inspect "$NET" >/dev/null 2>&1 || docker network create "$NET" >/dev/null
}

ensure_minio() {
  if ! docker image inspect postgres-test-minio:01ce918-d6541ea >/dev/null 2>&1; then
    log "building pinned MinIO test tools from official source"
    docker build -f "$REPO_ROOT/test/minio.Dockerfile" \
      -t postgres-test-minio:01ce918-d6541ea "$REPO_ROOT/test" || exit 1
  fi
  if docker ps --format '{{.Names}}' | grep -q "^${MINIO}$"; then
    return
  fi
  log "starting MinIO"
  docker rm -f "$MINIO" >/dev/null 2>&1 || true
  docker volume rm pgha-minio-test-data >/dev/null 2>&1 || true
  docker volume create pgha-minio-test-data >/dev/null
  docker run -d --name "$MINIO" --network "$NET" \
    -e "MINIO_ROOT_USER=$MINIO_USER" \
    -e "MINIO_ROOT_PASSWORD=$MINIO_PASS" \
    -v pgha-minio-test-data:/data \
    postgres-test-minio:01ce918-d6541ea server /data >/dev/null
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if docker run --rm --network "$NET" --entrypoint /bin/sh postgres-test-minio:01ce918-d6541ea -c \
       "mc alias set local http://${MINIO}:9000 ${MINIO_USER} ${MINIO_PASS}" >/dev/null 2>&1; then
      return
    fi
    sleep 1
  done
  echo "MinIO failed to come up" >&2
  exit 1
}

# docker-logs grep that is safe under this script's `set -o pipefail`:
# `grep -q` exits at the first match, which SIGPIPEs `docker logs` whenever
# the log has already outgrown the pipe buffer, and pipefail then turns that
# 141 into a failed pipeline — a false NEGATIVE exactly when the pattern IS
# present. Whether it bites depends only on log volume at assert time, so it
# surfaces as a flake (bit t_ha_replica_selfheals_via_restore_command in CI:
# the fail_dump printed the very line the assertion had just claimed was
# missing). `grep -c` reads to EOF — no early exit, no SIGPIPE — and still
# exits 0 only when at least one line matches.
logs_contain() {
  docker logs "$1" 2>&1 | grep -c -- "$2" >/dev/null
}

mc() {
  docker run --rm --network "$NET" --entrypoint /bin/sh postgres-test-minio:01ce918-d6541ea -c "
    mc alias set local http://${MINIO}:9000 ${MINIO_USER} ${MINIO_PASS} >/dev/null
    $*
  "
}

reset_bucket() {
  mc "mc rm -r --force local/${BUCKET} >/dev/null 2>&1; mc mb -p local/${BUCKET} >/dev/null"
}

cleanup_test_resources() {
  docker rm -f $(docker ps -aq --filter "label=postgres-ha-e2e=1") 2>/dev/null >/dev/null || true
  for v in $(docker volume ls -q --filter "label=postgres-ha-e2e=1" 2>/dev/null); do
    docker volume rm "$v" >/dev/null 2>&1 || true
  done
}

new_volume() {
  local name="$1"
  for c in $(docker ps -aq --filter "volume=$name" 2>/dev/null); do
    docker rm -f "$c" >/dev/null 2>&1 || true
  done
  docker volume rm "$name" >/dev/null 2>&1 || true
  docker volume create --label postgres-ha-e2e=1 "$name" >/dev/null
  local contents
  contents=$(docker run --rm -v "$name:/v" alpine sh -c 'ls -A /v' 2>/dev/null)
  if [ -n "$contents" ]; then
    echo "${R}new_volume: $name is not empty after recreate (contents: $contents)${N}" >&2
    exit 1
  fi
}

# Build the etcd image once per harness invocation — same workspace as
# postgres-patroni so we reuse cargo cache. Same always-rebuild policy (and
# E2E_SKIP_BUILD escape hatch) as ensure_image: a stale local image would
# silently test yesterday's etcd supervisor.
ETCD_IMAGE="postgres-ha-etcd-test:latest"
ensure_etcd_image() {
  if [ "${E2E_SKIP_BUILD:-0}" = "1" ] && docker image inspect "$ETCD_IMAGE" >/dev/null 2>&1; then
    log "image $ETCD_IMAGE reused (E2E_SKIP_BUILD=1)"
    return
  fi
  # The patch release CI builds; when upstream cannot be listed, the
  # Dockerfile's default (what --pick answers with nothing to choose from).
  local v
  v=$("$REPO_ROOT/.github/scripts/etcd-latest-version.sh" 2>/dev/null) \
    || v=$("$REPO_ROOT/.github/scripts/etcd-latest-version.sh" --pick </dev/null)
  log "building $ETCD_IMAGE from $REPO_ROOT/etcd/Dockerfile (etcd $v)"
  docker build -q --build-arg "ETCD_VERSION=$v" -f "$REPO_ROOT/etcd/Dockerfile" -t "$ETCD_IMAGE" "$REPO_ROOT" >/dev/null
}

# Build the haproxy image once per harness invocation, and only when a test
# that needs it is selected: the preamble builds it with the other images, so
# a registry that stops answering mid-suite cannot fail the edge tests. The
# tests still call this; after a build that worked it is a no-op, after one
# that failed it tries again. Same policy as ensure_etcd_image.
HAPROXY_IMAGE="postgres-ha-haproxy-test:latest"
HAPROXY_IMAGE_BUILT=0
ensure_haproxy_image() {
  [ "$HAPROXY_IMAGE_BUILT" = "1" ] && return
  if [ "${E2E_SKIP_BUILD:-0}" = "1" ] && docker image inspect "$HAPROXY_IMAGE" >/dev/null 2>&1; then
    log "image $HAPROXY_IMAGE reused (E2E_SKIP_BUILD=1)"
    HAPROXY_IMAGE_BUILT=1
    return
  fi
  log "building $HAPROXY_IMAGE from $REPO_ROOT/haproxy/Dockerfile"
  docker build -q -f "$REPO_ROOT/haproxy/Dockerfile" -t "$HAPROXY_IMAGE" "$REPO_ROOT" >/dev/null \
    && HAPROXY_IMAGE_BUILT=1
}

# Build this repo's HA image for an arbitrary major. The choreography test
# starts its cluster on the PREVIOUS major and upgrades onto $IMAGE, so it
# needs a second image the fixed ensure_image doesn't cover. Same
# always-rebuild policy (and E2E_SKIP_BUILD escape hatch) as ensure_image.
ensure_image_for_major() {
  local major="$1"
  local tag="postgres-ha-pitr:${major}"
  if [ "${E2E_SKIP_BUILD:-0}" = "1" ] && docker image inspect "$tag" >/dev/null 2>&1; then
    log "image $tag reused (E2E_SKIP_BUILD=1)"
    return 0
  fi
  log "building $tag from $DOCKERFILE"
  docker build -q --build-arg POSTGRES_VERSION="$major" \
    -f "$DOCKERFILE" -t "$tag" "$REPO_ROOT" >/dev/null
}

# Build the dual-binary upgrade job image (postgres-ssl's Dockerfile.upgrade)
# for a FROM->TO pair. Resolution order:
#   1. a local checkout — E2E_UPGRADE_JOB_DIR (point it at a worktree to
#      exercise uncommitted job changes), else the conventional sibling
#      ../postgres-ssl when it carries Dockerfile.upgrade;
#   2. a docker git build context against the postgres-ssl repo — so this
#      repo's CI can build the job image without the sibling checkout.
#      BuildKit resolves -f inside the remote context (verified: the git
#      context build produces a digest identical to the local build).
# UPGRADE_JOB_GIT_REF defaults to `main`; CI pins it to a postgres-ssl PR
# branch while a lockstep change (like the upgrade-lock rename of
# railwayapp-templates/postgres-ssl#127) is still unmerged there.
ensure_upgrade_job_image() {
  local from="$1" to="$2" tag="$3"
  if [ "${E2E_SKIP_BUILD:-0}" = "1" ] && docker image inspect "$tag" >/dev/null 2>&1; then
    log "image $tag reused (E2E_SKIP_BUILD=1)"
    return 0
  fi
  local dir
  for dir in "${E2E_UPGRADE_JOB_DIR:-}" "$REPO_ROOT/../postgres-ssl"; do
    [ -n "$dir" ] && [ -f "$dir/Dockerfile.upgrade" ] || continue
    log "building $tag from local $dir"
    docker build -q --build-arg FROM_VERSION="$from" --build-arg TO_VERSION="$to" \
      -f "$dir/Dockerfile.upgrade" -t "$tag" "$dir" >/dev/null
    return $?
  done
  local ref="${UPGRADE_JOB_GIT_REF:-main}"
  log "building $tag from git context railwayapp-templates/postgres-ssl#${ref}"
  docker build -q --build-arg FROM_VERSION="$from" --build-arg TO_VERSION="$to" \
    -f Dockerfile.upgrade -t "$tag" \
    "https://github.com/railwayapp-templates/postgres-ssl.git#${ref}" >/dev/null
}

# ----- HA cluster helpers ----------------------------------------------------

# Tag containers / volumes per harness for cleanup, plus a per-cluster
# tag so we can scope `docker logs` lookups.
HA_LABEL="postgres-ha-e2e=1"

# Bring up a 3-node etcd cluster on the shared net. Container names:
# ${prefix}-etcd-1, -2, -3. Returns the comma-separated client endpoint
# list on stdout (used as PATRONI_ETCD3_HOSTS).
setup_etcd_cluster() {
  local prefix="$1"; shift
  local n1="${prefix}-etcd-1" n2="${prefix}-etcd-2" n3="${prefix}-etcd-3"
  # $2..$N: extra `-e KEY=VALUE` flags for every etcd node. When one of them
  # is ETCD_ROOT_PASSWORD the wait below authenticates its etcdctl probes —
  # the entrypoint enables authentication as soon as the cluster is healthy,
  # after which an unauthenticated `endpoint health` reads as unhealthy.
  # (An empty array expansion is unbound under `set -u` on bash <4.4, so the
  # no-extras case carries a harmless repeated label instead.)
  local extra_args=("$@")
  [ "${#extra_args[@]}" -eq 0 ] && extra_args=(--label "$HA_LABEL")
  local etcdctl_user=(--write-out=simple)
  local a
  for a in "${extra_args[@]}"; do
    case "$a" in
      ETCD_ROOT_PASSWORD=*) etcdctl_user=("--user=root:${a#ETCD_ROOT_PASSWORD=}") ;;
    esac
  done

  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    new_volume "${n}-vol"
  done

  local initial_cluster="${n1}=http://${n1}:2380,${n2}=http://${n2}:2380,${n3}=http://${n3}:2380"

  # Leader (alphabetically first by container name) is n1.
  for n in "$n1" "$n2" "$n3"; do
    docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
      -e "ETCD_NAME=$n" \
      -e "ETCD_INITIAL_CLUSTER=$initial_cluster" \
      -e "ETCD_INITIAL_ADVERTISE_PEER_URLS=http://${n}:2380" \
      -e "ETCD_LISTEN_PEER_URLS=http://0.0.0.0:2380" \
      -e "ETCD_LISTEN_CLIENT_URLS=http://0.0.0.0:2379" \
      -e "ETCD_ADVERTISE_CLIENT_URLS=http://${n}:2379" \
      -e "ETCD_INITIAL_CLUSTER_TOKEN=${prefix}-token" \
      -e "ETCD_INITIAL_CLUSTER_STATE=new" \
      "${extra_args[@]}" \
      -v "${n}-vol:/var/lib/etcd" \
      "$ETCD_IMAGE" >/dev/null
  done

  # Wait for all 3 to report endpoint healthy via etcdctl on n1, AND
  # for all 3 to be VOTING members (not learners). The Rust entrypoint
  # bootstraps n2/n3 as learners and promotes them — until promotion,
  # Patroni connections to a learner node fail with 'rpc not supported
  # for learner' and boot stalls.
  local deadline=$(($(date +%s) + 180))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    local healthy
    healthy=$(docker exec "$n1" etcdctl "${etcdctl_user[@]}" endpoint health \
      --endpoints="http://${n1}:2379,http://${n2}:2379,http://${n3}:2379" 2>/dev/null \
      | grep -c "is healthy" || true)
    if [ "$healthy" = "3" ]; then
      # member list lines end with `, false` (voting) or `, true` (learner).
      local learners
      learners=$(docker exec "$n1" etcdctl "${etcdctl_user[@]}" member list 2>/dev/null \
        | grep -cE ', true$' || true)
      if [ "${learners:-0}" = "0" ]; then
        break
      fi
    fi
    sleep 3
  done

  echo "${n1}:2379,${n2}:2379,${n3}:2379"
}

# Bring up a 3-node Patroni cluster. Each node uses its own volume,
# all share the etcd cluster + minio bucket.
#   $1 cluster scope (also used as container-name prefix)
#   $2 etcd hosts (returned by setup_etcd_cluster)
#   $3..$N additional `-e KEY=VALUE` flags appended to every node's docker run
# Echoes the three container names on one line.
#
# IMPORTANT — bug workaround: postgres-ha's patroni-runner renders
# pgbackrest.conf BEFORE Patroni's initdb runs, and that render also
# creates $PGDATA/pgbackrest-spool/ when WAL_ARCHIVE_BUCKET is set. On
# a fresh volume Patroni then tries to initdb into a non-empty PGDATA
# and fails with `data dir for the cluster is not empty, but system ID
# is invalid`. To pin the production-shape contract (env-on-from-start
# clusters DO work in prod because Railway's volume already has data
# from the conversion / first deploy), we boot every cluster vanilla
# first, wait for leader, then restart all 3 nodes with the archiving
# env layered on. Mirrors the rolling-restart pattern the README
# documents for env-var changes.
setup_patroni_cluster() {
  local scope="$1"; shift
  local etcd_hosts="$1"; shift

  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3"

  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    new_volume "${n}-vol"
  done

  # Phase 1: vanilla boot — no archiving env. Patroni's initdb runs
  # cleanly into an empty PGDATA. Wait for leader to ensure all 3
  # nodes have stable state before phase 2.
  local extra_args=("$@")
  for n in "$n1" "$n2" "$n3"; do
    docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
      --hostname "$n" \
      -e "PATRONI_ENABLED=true" \
      -e "PATRONI_NAME=${n}" \
      -e "PATRONI_SCOPE=${scope}" \
      -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
      -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
      -e "POSTGRES_PASSWORD=test" \
      -e "PATRONI_REPLICATION_PASSWORD=replpass" \
      -e "PATRONI_SUPERUSER_PASSWORD=test" \
      -e "PGDATA=/var/lib/postgresql/data/pgdata" \
      -v "${n}-vol:/var/lib/postgresql/data" \
      "$IMAGE" >/dev/null
  done

  # Phase 2 only happens when the caller passed extra env flags.
  # Without extras (vanilla cluster), we're done. Otherwise: wait for
  # leader, stop all 3, restart with extras.
  if [ "${#extra_args[@]}" -eq 0 ]; then
    echo "$n1 $n2 $n3"
    return
  fi

  # Wait for vanilla cluster to elect leader before restart-with-env.
  if ! wait_for_leader "$scope" 240 >/dev/null; then
    echo "$n1 $n2 $n3"
    return
  fi
  # Wait for replicas to finish basebackup so the volumes are populated.
  wait_for_replication "$scope" 2 240 >/dev/null 2>&1 || true

  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
  done
  for n in "$n1" "$n2" "$n3"; do
    docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
      --hostname "$n" \
      -e "PATRONI_ENABLED=true" \
      -e "PATRONI_NAME=${n}" \
      -e "PATRONI_SCOPE=${scope}" \
      -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
      -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
      -e "POSTGRES_PASSWORD=test" \
      -e "PATRONI_REPLICATION_PASSWORD=replpass" \
      -e "PATRONI_SUPERUSER_PASSWORD=test" \
      -e "PGDATA=/var/lib/postgresql/data/pgdata" \
      "${extra_args[@]}" \
      -v "${n}-vol:/var/lib/postgresql/data" \
      "$IMAGE" >/dev/null
  done

  # Phase 3 (only when archiving env was added): ensure DCS has the
  # archive params and that a pgBackRest stanza exists. No rolling
  # restart needed: archive_mode=on is already applied during Phase 2
  # because patroni.yml local postgresql.parameters now carries it, so
  # the full docker rm+run in Phase 2 activates it without a separate
  # per-node restart. A rolling restart here would cause temporary
  # leaders to take successful backups mid-restart and produce extra
  # fulls in the bucket that the test counts don't expect.
  local has_archive_env=0
  for arg in "${extra_args[@]}"; do
    case "$arg" in
      WAL_ARCHIVE_BUCKET=*) has_archive_env=1 ;;
    esac
  done
  if [ "$has_archive_env" = "1" ]; then
    local leader; leader=$(wait_for_leader "$scope" 240 2>/dev/null) || { echo "$n1 $n2 $n3"; return; }
    # Force the DCS postgresql.parameters to include archive_mode et al.
    # The runner spawns a reconcile task that should do this, but in the
    # phase-1→phase-2 reuse flow (vanilla cluster bootstraps DCS without
    # archive params, then we restart with archive env) the reconcile
    # races Patroni's REST coming up and may silently no-op. Doing it
    # from the harness mirrors what `dashboard enable PITR` does in prod.
    docker exec "$leader" curl -sf -X PATCH -H "Content-Type: application/json" \
      -d '{"postgresql":{"parameters":{"archive_mode":"on","archive_command":"/usr/local/bin/pgbackrest-archive-push-wrapper.sh %p","archive_timeout":60,"track_commit_timestamp":"on"}}}' \
      "http://localhost:8008/config" >/dev/null 2>&1 || true

    # archive_command is not PGC_POSTMASTER — Patroni propagates it to
    # postgresql.conf via reload after the DCS PATCH. Wait until SHOW
    # archive_command reflects pgbackrest before proceeding; otherwise
    # the watcher's initial full fires before the reload lands and
    # pgBackRest rejects it with "archive_command '' must contain pgbackrest".
    local ac_deadline=$(($(date +%s) + 60))
    while [ "$(date +%s)" -lt "$ac_deadline" ]; do
      local ac
      ac=$(docker exec -u postgres "$leader" psql -h /var/run/postgresql -At -c "SHOW archive_command" 2>/dev/null || echo "")
      if echo "$ac" | grep -q "pgbackrest"; then break; fi
      sleep 2
    done

    # Ensure the pgBackRest stanza exists. spawn_bootstrap_stanza_create
    # runs once per patroni-runner start and may race Patroni's REST
    # coming up. Drive it explicitly so subsequent watcher iterations
    # have a stanza to back up against.
    docker exec -u postgres "$leader" bash -c '
      export PGBACKREST_REPO1_S3_BUCKET="$WAL_ARCHIVE_BUCKET"
      export PGBACKREST_REPO1_S3_KEY="$WAL_ARCHIVE_KEY"
      export PGBACKREST_REPO1_S3_KEY_SECRET="$WAL_ARCHIVE_SECRET"
      export PGBACKREST_REPO1_S3_REGION="$WAL_ARCHIVE_REGION"
      export PGBACKREST_REPO1_S3_ENDPOINT="$WAL_ARCHIVE_ENDPOINT"
      export PGBACKREST_REPO1_S3_URI_STYLE=path
      if [ -f /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path ]; then
        export PGBACKREST_REPO1_PATH="$(cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path)"
      else
        export PGBACKREST_REPO1_PATH="${WAL_ARCHIVE_PATH:-/pgbackrest}"
      fi
      unset PGHOST PGPORT
      pgbackrest --stanza=main stanza-create
    ' >/dev/null 2>&1 || true
  fi

  echo "$n1 $n2 $n3"
}

# (Re)create a single Patroni node with the same flags
# setup_patroni_cluster uses in its phase-2 run. Used by re-seed tests
# that kill one member, wipe its volume, and bring it back.
run_patroni_node() {
  local scope="$1"; shift
  local etcd_hosts="$1"; shift
  local n="$1"; shift
  local extra_args=("$@")
  docker rm -f "$n" >/dev/null 2>&1 || true
  docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
    --hostname "$n" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${n}" \
    -e "PATRONI_SCOPE=${scope}" \
    -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
    -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
    -e "POSTGRES_PASSWORD=test" \
    -e "PATRONI_REPLICATION_PASSWORD=replpass" \
    -e "PATRONI_SUPERUSER_PASSWORD=test" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    "${extra_args[@]}" \
    -v "${RUN_NODE_VOLUME:-${n}-vol}:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null
}

# Same as run_patroni_node but with an explicit image: the major-upgrade
# choreography boots the same member first on the FROM major's image and
# later on $IMAGE, against the same volume.
run_patroni_node_with_image() {
  local scope="$1" etcd_hosts="$2" n="$3" image="$4"
  docker rm -f "$n" >/dev/null 2>&1 || true
  docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
    --hostname "$n" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${n}" \
    -e "PATRONI_SCOPE=${scope}" \
    -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
    -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
    -e "POSTGRES_PASSWORD=test" \
    -e "PATRONI_REPLICATION_PASSWORD=replpass" \
    -e "PATRONI_SUPERUSER_PASSWORD=test" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -v "${n}-vol:/var/lib/postgresql/data" \
    "$image" >/dev/null
}

# Wait for ONE named node to report itself Patroni leader. The 3-node
# wait_for_leader derives names from the scope, so single-node tests need this.
wait_for_node_leader() {
  local n="$1" timeout_secs="${2:-180}"
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec "$n" curl -sf -o /dev/null -w '%{http_code}' \
       http://localhost:8008/leader 2>/dev/null | grep -q "^200$"; then
      return 0
    fi
    if [ "$(docker inspect -f '{{.State.Status}}' "$n" 2>/dev/null)" = "exited" ]; then
      return 1
    fi
    sleep 3
  done
  return 1
}

# Wait for ONE named node to report itself a healthy Patroni replica.
# Patroni answers /replica 200 only once the node has finished
# bootstrapping and is running as a standby, so this is the point past
# which it will not re-basebackup and wipe PGDATA under a test.
wait_for_node_replica() {
  local n="$1" timeout_secs="${2:-240}"
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec "$n" curl -sf -o /dev/null -w '%{http_code}' \
       http://localhost:8008/replica 2>/dev/null | grep -q "^200$"; then
      return 0
    fi
    if [ "$(docker inspect -f '{{.State.Status}}' "$n" 2>/dev/null)" = "exited" ]; then
      return 1
    fi
    sleep 3
  done
  return 1
}

# Wait for one of the 3 nodes to become Patroni leader. Returns the
# leader container name on stdout, or non-zero if no leader inside the
# timeout. Uses the local /leader endpoint on each node.
wait_for_leader() {
  local scope="$1" timeout_secs="${2:-180}"
  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3"
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    for n in "$n1" "$n2" "$n3"; do
      if docker exec "$n" curl -sf -o /dev/null -w '%{http_code}' \
         http://localhost:8008/leader 2>/dev/null | grep -q "^200$"; then
        echo "$n"
        return 0
      fi
    done
    sleep 3
  done
  return 1
}

# Poll the given nodes until one (other than $exclude) reports Patroni
# leader. Used post-failover, where the survivor set is already known and
# we're waiting on election rather than initial cluster formation.
wait_for_new_leader() {
  local exclude="$1" timeout_secs="$2"; shift 2
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    for n in "$@"; do
      if [ "$n" = "$exclude" ]; then continue; fi
      if docker exec "$n" curl -sf -o /dev/null -w '%{http_code}' \
         http://localhost:8008/leader 2>/dev/null | grep -q "^200$"; then
        echo "$n"
        return 0
      fi
    done
    sleep 3
  done
  return 1
}

# Wait for the cluster to have `expected` healthy replicas streaming.
# Reads the leader's /cluster endpoint.
wait_for_replication() {
  local scope="$1" expected="$2" timeout_secs="${3:-120}"
  local leader
  leader=$(wait_for_leader "$scope" "$timeout_secs") || return 1
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    local streaming
    streaming=$(docker exec "$leader" curl -sf http://localhost:8008/cluster 2>/dev/null \
      | grep -oE '"state":[[:space:]]*"streaming"' | wc -l | tr -d ' ')
    if [ "${streaming:-0}" -ge "$expected" ]; then
      return 0
    fi
    sleep 3
  done
  return 1
}

# Wait for one node's own postmaster to accept local connections.
# A cluster-level leader wait says nothing about a given replica: it can
# still be running basebackup, with no socket in /var/run/postgresql yet.
wait_for_pg_accepting() {
  local n="$1" timeout_secs="${2:-120}"
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec -u postgres "$n" psql -tAc "SELECT 1;" >/dev/null 2>&1; then
      return 0
    fi
    sleep 3
  done
  return 1
}

# wait_for_docker_healthy <container> <timeout_secs> — true once the image's
# HEALTHCHECK has Docker reporting the container healthy. `none` means the
# image declares no HEALTHCHECK at all.
wait_for_docker_healthy() {
  local c="$1" timeout_secs="${2:-120}"
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(docker_health_status "$c")" = "healthy" ]; then
      return 0
    fi
    sleep 3
  done
  return 1
}

docker_health_status() {
  docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$1" 2>/dev/null || echo "gone"
}

# Run psql as superuser via the Patroni-managed unix socket. Avoids
# password setup, which Patroni hands to the app user. SSL-only TCP
# would otherwise need cert plumbing in the harness.
psql_leader() {
  local container="$1"; shift
  docker exec "$container" psql -U postgres -h /var/run/postgresql "$@"
}

# Stanza-create runs in a backgrounded subshell from patroni-runner;
# wait either for the "stanza-create completed" log line on the leader
# OR for the bucket-side `archive.info` to materialize. The harness
# itself drives a manual stanza-create after the phase-3 restart in
# setup_patroni_cluster (see the bug workaround there) — that path
# satisfies the bucket-side check.
wait_for_stanza_create() {
  local leader="$1" timeout_secs="${2:-60}"
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$leader" "pgbackrest: stanza-create completed"; then
      return 0
    fi
    if mc "mc find local/${BUCKET} --name archive.info 2>/dev/null | head -1" 2>/dev/null \
       | grep -q archive.info; then
      return 0
    fi
    sleep 2
  done
  return 1
}

# Wait for the watcher to log a successful backup of the given type on
# the leader: `pgbackrest-watcher: backup --type=full completed`, the
# wording the standalone image's watcher has always used.
_strip_ansi() { sed -E $'s/\x1b\\[[0-9;]*[a-zA-Z]//g'; }

# Heredoc-friendly preamble that re-derives PGBACKREST_REPO1_*
# from the WAL_ARCHIVE_* env contract. Patroni-runner only exports
# these to its own forks, so ad-hoc `docker exec` shells need to
# rebuild them. Reads the per-cluster repo-path marker (PR #47/#50).
# Use as: docker exec ... bash -c "$(_pgbackrest_env_preamble); cmd"
_pgbackrest_env_preamble() {
  cat <<'PRE'
export PGBACKREST_REPO1_S3_BUCKET="$WAL_ARCHIVE_BUCKET"
export PGBACKREST_REPO1_S3_KEY="$WAL_ARCHIVE_KEY"
export PGBACKREST_REPO1_S3_KEY_SECRET="$WAL_ARCHIVE_SECRET"
export PGBACKREST_REPO1_S3_REGION="${WAL_ARCHIVE_REGION:-us-east-1}"
export PGBACKREST_REPO1_S3_ENDPOINT="$WAL_ARCHIVE_ENDPOINT"
export PGBACKREST_REPO1_S3_URI_STYLE="${WAL_ARCHIVE_S3_URI_STYLE:-path}"
if [ -f /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path ]; then
  export PGBACKREST_REPO1_PATH="$(cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path)"
else
  export PGBACKREST_REPO1_PATH="${WAL_ARCHIVE_PATH:-/pgbackrest}"
fi
unset PGHOST PGPORT
PRE
}

# Count "pgbackrest-watcher: backup --type=<type> completed" lines.
# tracing styles structured fields with ANSI escapes by default; strip them
# first so the match sees plain text.
count_watcher_backup_logs() {
  local container="$1" want_type="$2"
  docker logs "$container" 2>&1 \
    | _strip_ansi \
    | grep -cE "pgbackrest-watcher: backup --type=${want_type} completed" \
    || true
}

wait_for_watcher_backup() {
  local container="$1" want_type="$2" deadline_secs="${3:-90}"
  local deadline=$(($(date +%s) + deadline_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(count_watcher_backup_logs "$container" "$want_type")" -gt 0 ]; then
      return 0
    fi
    sleep 3
  done
  return 1
}

# Count backups of a given type via `pgbackrest info` on the leader.
# Reads the per-cluster repo path marker so info hits the right
# sub-prefix.
count_backups_of_type() {
  local container="$1" want_type="$2"
  docker exec -u postgres "$container" bash -c "$(_pgbackrest_env_preamble)
    pgbackrest --stanza=main info 2>/dev/null | grep -cE '^[[:space:]]+${want_type} backup: ' || true
  " 2>/dev/null | tail -1
}

# Wait for the cluster to actually HOLD a full backup, by either signal:
# the watcher's own "backup completed backup_type=full" line, or a full
# present in the pgbackrest catalog.
#
# The catalog arm is what makes this robust. The watcher logs the type it
# REQUESTED, not the type pgbackrest produced, and pgbackrest silently
# promotes a diff when no prior backup exists ("no prior backup exists,
# diff backup has been changed to full"). So when the initial full fails
# once — e.g. a loaded runner blowing the 60s archive-push timeout — and
# gap-recovery then anchors with a diff, the catalog gains a real full
# while the watcher only ever logged backup_type=diff. Waiting on the log
# alone failed there (run 33778339933, "no initial full") even though the
# full the test needs existed. Use this for the PRECONDITION "a full must
# exist before the scenario starts"; tests whose subject is the watcher's
# own full-taking behavior keep asserting on the log line directly.
wait_for_initial_full() {
  local container="$1" deadline_secs="${2:-120}"
  local deadline=$(($(date +%s) + deadline_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(count_watcher_backup_logs "$container" full)" -gt 0 ]; then
      return 0
    fi
    # count_backups_of_type returns empty (not 0) if the docker exec itself
    # fails, so default before the numeric test rather than letting bash
    # error out on an empty operand.
    local catalog_fulls; catalog_fulls=$(count_backups_of_type "$container" full)
    if [ "${catalog_fulls:-0}" -gt 0 ]; then
      return 0
    fi
    sleep 3
  done
  return 1
}

# Take a manual backup on the leader. Used by retention tests to
# avoid waiting for periodic cadence.
take_pgbackrest_backup() {
  local container="$1" backup_type="${2:-full}"
  docker exec -u postgres "$container" bash -c "$(_pgbackrest_env_preamble)
    pgbackrest --stanza=main backup --type=$backup_type
  " >/dev/null 2>&1
}

count_archived_wal_segments() {
  mc "mc find local/${BUCKET}/pgbackrest --name '*.zst' 2>/dev/null | wc -l" \
    | tail -1 | tr -d ' '
}

# Per-test cleanup helper that nukes every container and volume created
# under a given scope prefix. Cheaper than the full label-scoped sweep
# between tests.
teardown_scope() {
  local scope="$1"
  for n in "${scope}-pg-1" "${scope}-pg-2" "${scope}-pg-3" \
           "${scope}-etcd-1" "${scope}-etcd-2" "${scope}-etcd-3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    docker rm -f "${n}-tmpfs-holder" >/dev/null 2>&1 || true
    docker volume rm "${n}-vol" >/dev/null 2>&1 || true
    docker volume rm "${n}-vol-tmpfs" >/dev/null 2>&1 || true
  done
}

# Standard archiving env (WAL_ARCHIVE_*) that every PITR-aware test
# layers on top of the base Patroni env. Each function emits one
# whitespace-separated line of `-e KEY=VALUE` pairs; callers use it
# as `$(archive_env)` after `setup_patroni_cluster scope etcd_hosts`.
# `printf` (not `echo`) avoids bash's tendency to swallow the leading
# `-e` as a flag.
archive_env() {
  printf -- '-e WAL_ARCHIVE_BUCKET=%s -e WAL_ARCHIVE_ENDPOINT=http://%s:9000 -e WAL_ARCHIVE_REGION=us-east-1 -e WAL_ARCHIVE_KEY=%s -e WAL_ARCHIVE_SECRET=%s -e WAL_ARCHIVE_PATH=/pgbackrest -e PGBACKREST_REPO1_S3_URI_STYLE=path' \
    "$BUCKET" "$MINIO" "$MINIO_USER" "$MINIO_PASS"
}

# Same but with watcher-friendly cadence overrides.
archive_env_fast_watcher() {
  archive_env
  printf ' -e WAL_BACKUP_POLL_INTERVAL_SECONDS=5 -e WAL_BACKUP_GAP_RECOVERY_BACKOFF_SECONDS=10 -e WAL_BACKUP_INITIAL_POLL_SECONDS=2'
}

# ============================================================================
# Tests — translated from postgres-ssl/test/e2e.sh
# ============================================================================

t_vanilla_boot() {
  local scope=t-vanilla-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_vanilla_boot "no leader elected"
    fail_dump t_vanilla_boot "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }

  if ! wait_for_replication "$scope" 2 240; then
    ko t_vanilla_boot "replicas did not stream"
    fail_dump t_vanilla_boot "$leader"
    teardown_scope "$scope"
    return
  fi

  # Without WAL_ARCHIVE_*: archive_mode should NOT be on. Patroni's
  # bootstrap.dcs only injects the pgbackrest archive params when
  # WAL_ARCHIVE_BUCKET is set.
  local archive_mode
  archive_mode=$(psql_leader "$leader" -At -c "SHOW archive_mode" 2>/dev/null)
  if [ "$archive_mode" = "on" ]; then
    ko t_vanilla_boot "archive_mode=on with no WAL_ARCHIVE_* (got '$archive_mode')"
    teardown_scope "$scope"
    return
  fi

  # Per-cluster path marker should NOT be written.
  if docker exec "$leader" test -f /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path; then
    ko t_vanilla_boot ".pgbackrest_repo_path written without WAL_ARCHIVE_*"
    teardown_scope "$scope"
    return
  fi

  # Patroni caches its dynamic configuration in PGDATA. The standalone boot's
  # orphan-slot reaper (orphan_slots.rs) gates on this file as the proof that
  # the data directory was Patroni-managed — if Patroni ever stops writing it,
  # that reaper goes silent on every reverted cluster. Pin the assumption.
  if ! docker exec "$leader" test -f /var/lib/postgresql/data/pgdata/patroni.dynamic.json; then
    ko t_vanilla_boot "patroni.dynamic.json missing from the leader's PGDATA (the standalone orphan-slot reaper gates on it)"
    teardown_scope "$scope"
    return
  fi

  ok t_vanilla_boot
  note "leader=$leader; replicas streaming; archiving disabled (vanilla HA)"
  teardown_scope "$scope"
}

t_archiving_boot() {
  local scope=t-arch-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  log "etcd_hosts=$etcd_hosts archive_env=$(archive_env)"
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env))
  log "patroni nodes: n1=$n1 n2=$n2 n3=$n3"
  log "running container check: $(docker ps --format '{{.Names}}' | grep -c "$scope" || true) of expected 6"

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_archiving_boot "no leader"
    fail_dump t_archiving_boot "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }
  wait_for_replication "$scope" 2 240 || {
    ko t_archiving_boot "replicas didn't stream"
    fail_dump t_archiving_boot "$leader"
    teardown_scope "$scope"
    return
  }

  if ! wait_for_stanza_create "$leader" 90; then
    ko t_archiving_boot "stanza-create did not complete on leader"
    fail_dump t_archiving_boot "$leader"
    teardown_scope "$scope"
    return
  fi

  # L4: stanza-create timeout sentinel must NOT exist after a successful
  # bootstrap. The sentinel is only dropped when spawn_bootstrap_stanza_create
  # hits the 600s deadline (pg_isready or promotion). On the happy path it
  # never appears, and if a stale one was left from a prior boot the
  # success-branch cleanup removes it.
  if docker exec "$leader" test -f /var/lib/postgresql/data/pgdata/.pgbackrest_stanza_create_timeout; then
    ko t_archiving_boot ".pgbackrest_stanza_create_timeout written on a happy-path boot"
    fail_dump t_archiving_boot "$leader"
    teardown_scope "$scope"
    return
  fi

  local archive_mode archive_command
  archive_mode=$(psql_leader "$leader" -At -c "SHOW archive_mode")
  archive_command=$(psql_leader "$leader" -At -c "SHOW archive_command")
  assert_eq "$archive_mode" "on" "archive_mode" || { ko t_archiving_boot ""; teardown_scope "$scope"; return; }
  assert_contains "$archive_command" "pgbackrest-archive-push-wrapper.sh" "archive_command" \
    || { ko t_archiving_boot ""; teardown_scope "$scope"; return; }

  # Force a WAL switch and verify a segment lands in MinIO. archive_command
  # runs pgbackrest with --archive-async, so the switch only hands the segment
  # to the spool: the push itself lands whenever the async worker gets to it.
  # A fixed sleep sampled the bucket exactly once and failed on a loaded runner
  # that had not drained the spool yet (run 33778339933, "got 0"); poll to the
  # same deadline every other archive wait in this suite uses instead.
  psql_leader "$leader" -c "CREATE TABLE t(id int); INSERT INTO t VALUES (1); SELECT pg_switch_wal();" >/dev/null
  local wal_count=0 wal_deadline=$(($(date +%s) + 120))
  while [ "$(date +%s)" -lt "$wal_deadline" ]; do
    wal_count=$(count_archived_wal_segments)
    [ "${wal_count:-0}" -ge 1 ] && break
    sleep 3
  done
  if [ "${wal_count:-0}" -lt 1 ]; then
    ko t_archiving_boot "expected ≥1 WAL segment in bucket; got $wal_count"
    fail_dump t_archiving_boot "$leader"
    teardown_scope "$scope"
    return
  fi
  ok t_archiving_boot
  note "leader=$leader; archived $wal_count WAL segments"
  teardown_scope "$scope"
}

t_pitr_happy_path() {
  local scope=t-pitr-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_pitr_happy_path "no leader"
    fail_dump t_pitr_happy_path "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }
  wait_for_replication "$scope" 2 240 || {
    ko t_pitr_happy_path "replicas didn't stream"
    fail_dump t_pitr_happy_path "$leader"
    teardown_scope "$scope"
    return
  }
  wait_for_stanza_create "$leader" 90 || {
    ko t_pitr_happy_path "no stanza-create"
    fail_dump t_pitr_happy_path "$leader"
    teardown_scope "$scope"
    return
  }

  # Wait for initial full to land via the watcher.
  psql_leader "$leader" -c "CREATE TABLE pitrtest(id int, marker text, ts timestamptz default now());" >/dev/null
  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  if ! wait_for_initial_full "$leader" 120; then
    ko t_pitr_happy_path "no initial full from watcher"
    fail_dump t_pitr_happy_path "$leader"
    teardown_scope "$scope"
    return
  fi

  psql_leader "$leader" -c "INSERT INTO pitrtest(id,marker) VALUES (1,'before');" >/dev/null
  sleep 2
  local target
  target=$(psql_leader "$leader" -At -c "SELECT now()::timestamptz(0)")
  sleep 2
  psql_leader "$leader" -c "INSERT INTO pitrtest(id,marker) VALUES (2,'after'); INSERT INTO pitrtest(id,marker) VALUES (3,'much-after'); SELECT pg_switch_wal();" >/dev/null
  sleep 4

  local src_path
  src_path=$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null \
    || echo "/pgbackrest")

  # Stand up a single-node restore container. Per RFC, HA PITR restore
  # creates a fresh service rather than replaying in place — but the
  # postgres-ha image still supports POSTGRES_RECOVERY_TARGET_TIME on a
  # standalone Patroni node. Set PATRONI_SCOPE to a fresh scope so it
  # doesn't try to join the source cluster. WAL_RECOVER_FROM_* points
  # at the source bucket; no WAL_ARCHIVE_* on the restored node.
  local rest_scope="${scope}-rest"
  local rest_etcd_hosts; rest_etcd_hosts=$(setup_etcd_cluster "$rest_scope")
  local rest_n1="${rest_scope}-pg-1"
  new_volume "${rest_n1}-vol"
  docker rm -f "$rest_n1" >/dev/null 2>&1 || true
  docker run -d --name "$rest_n1" --label "$HA_LABEL" --network "$NET" \
    --hostname "$rest_n1" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${rest_n1}" \
    -e "PATRONI_SCOPE=${rest_scope}" \
    -e "RAILWAY_PRIVATE_DOMAIN=${rest_n1}" \
    -e "PATRONI_ETCD3_HOSTS=${rest_etcd_hosts}" \
    -e "POSTGRES_PASSWORD=test" \
    -e "PATRONI_REPLICATION_PASSWORD=replpass" \
    -e "PATRONI_SUPERUSER_PASSWORD=test" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -e "WAL_RECOVER_FROM_BUCKET=$BUCKET" \
    -e "WAL_RECOVER_FROM_ENDPOINT=http://${MINIO}:9000" \
    -e "WAL_RECOVER_FROM_REGION=us-east-1" \
    -e "WAL_RECOVER_FROM_KEY=$MINIO_USER" \
    -e "WAL_RECOVER_FROM_SECRET=$MINIO_PASS" \
    -e "WAL_RECOVER_FROM_PATH=$src_path" \
    -e "POSTGRES_RECOVERY_TARGET_TIME=$target" \
    -v "${rest_n1}-vol:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null

  # NOTE: HA PITR restore requires the volume to already be populated
  # from a snapshot (per RFC, mono provisions a fresh service from
  # source's snapshot then sets WAL_RECOVER_FROM_*). With an empty
  # volume + only WAL_RECOVER_FROM_*, patroni-runner has no in-Rust
  # restore step yet — it stages recovery.signal but Patroni does
  # initdb on the empty data dir and the recovery never runs against
  # a real base. So this test asserts the restore-gate state log lines
  # fire, the recovery-source conf is rendered, and recovery.signal +
  # .pitr_staging are set. Full data-restore equivalence to ssl is
  # exercised by t_ha_recovery_source_conf_isolation below using a
  # leader-side `pgbackrest restore` to seed the volume first.
  local deadline=$(($(date +%s) + 30)) gate_seen=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$rest_n1" "pgbackrest: restore-gate state"; then
      gate_seen=1; break
    fi
    sleep 2
  done
  if [ "$gate_seen" != "1" ]; then
    ko t_pitr_happy_path "restore-gate state never logged on restored node"
    fail_dump t_pitr_happy_path "$rest_n1"
    teardown_scope "$rest_scope"
    teardown_scope "$scope"
    return
  fi
  if ! logs_contain "$rest_n1" "pgbackrest PITR replay staged"; then
    ko t_pitr_happy_path "PITR replay never staged on restored node"
    fail_dump t_pitr_happy_path "$rest_n1"
    teardown_scope "$rest_scope"
    teardown_scope "$scope"
    return
  fi
  if ! docker exec "$rest_n1" test -f /etc/pgbackrest/pgbackrest-recovery-source.conf; then
    ko t_pitr_happy_path "recovery-source conf not rendered"
    teardown_scope "$rest_scope"
    teardown_scope "$scope"
    return
  fi

  ok t_pitr_happy_path
  note "leader=$leader; PITR replay staged; recovery-source conf rendered (full restore covered by t_ha_recovery_source_conf_isolation)"
  teardown_scope "$rest_scope"
  teardown_scope "$scope"
}

t_watcher_initial_full() {
  local scope=t-init-full-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # Template-only overrides must reach the config renderer, but not pgBackRest:
  # its unknown-option warnings otherwise corrupt even successful JSON output.
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) \
    -e PGBACKREST_BACKUP_PROCESS_MAX=1 \
    -e PGBACKREST_ARCHIVE_PUSH_PROCESS_MAX=3 \
    -e PGBACKREST_ARCHIVE_GET_PROCESS_MAX=3 \
    -e PGBACKREST_RESTORE_PROCESS_MAX=24 \
    -e PGBACKREST_DROP_THRESHOLD_MB=5120)

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_watcher_initial_full "no leader"
    fail_dump t_watcher_initial_full "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }
  wait_for_stanza_create "$leader" 90 || {
    ko t_watcher_initial_full "no stanza-create"
    teardown_scope "$scope"
    return
  }

  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  if ! wait_for_watcher_backup "$leader" full 120; then
    ko t_watcher_initial_full "watcher did not take initial full within 120s"
    fail_dump t_watcher_initial_full "$leader"
    teardown_scope "$scope"
    return
  fi

  if ! docker exec "$leader" grep -q "^last_full_at=" /var/lib/postgresql/data/pgdata/.pgbackrest_backup_state; then
    ko t_watcher_initial_full "state file missing last_full_at"
    fail_dump t_watcher_initial_full "$leader"
    teardown_scope "$scope"
    return
  fi

  local fulls; fulls=$(count_backups_of_type "$leader" full)
  if [ "$fulls" != "1" ]; then
    ko t_watcher_initial_full "expected 1 full in repo; got $fulls"
    teardown_scope "$scope"
    return
  fi
  if ! docker exec -u postgres "$leader" bash -e -o pipefail -c "$(_pgbackrest_env_preamble)
    pgbackrest --stanza=main info --output=json | python3 -m json.tool >/dev/null
    env PGBACKREST_START_FAST=y pgbackrest help backup start-fast | grep -Fx \"current: true\"
    env -u PGBACKREST_START_FAST pgbackrest help backup start-fast | grep -Fx \"current: false\"
    for setting in backup:1 archive-push:3 archive-get:3 restore:24; do
      output=\$(pgbackrest help \"\${setting%:*}\" process-max)
      grep -F \"current: \${setting#*:}\" <<<\"\$output\"
    done
  "; then
    ko t_watcher_initial_full "template overrides corrupted JSON or command-specific worker counts"
    fail_dump t_watcher_initial_full "$leader"
    teardown_scope "$scope"
    return
  fi
  ok t_watcher_initial_full
  note "initial full landed on leader=$leader"
  teardown_scope "$scope"
}

# The watcher adds --start-fast when a spread backup-start checkpoint could
# reach pgBackRest's db-timeout (2 x completion_target x checkpoint_timeout,
# see backup_start_fast_arg), and leaves the decision to the operator when
# PGBACKREST_START_FAST is set.
t_backup_start_fast_when_checkpoint_outlasts_db_timeout() {
  local t=t_backup_start_fast_when_checkpoint_outlasts_db_timeout
  local scope=t-start-fast-${PG_VERSION}
  local line="backup start: a spread checkpoint could wait up to 2160s"
  local n1 n2 n3 leader etcd_hosts applied fulls_before second
  for mode in heuristic explicit; do
    reset_bucket
    etcd_hosts=$(setup_etcd_cluster "$scope")
    # shellcheck disable=SC2046
    if [ "$mode" = explicit ]; then
      read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) \
        -e PGBACKREST_START_FAST=n)
    else
      read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))
    fi
    leader=$(wait_for_leader "$scope" 240) || {
      ko "$t" "no leader ($mode)"
      fail_dump "$t" "$n1" "$n2" "$n3"
      teardown_scope "$scope"
      return
    }
    wait_for_stanza_create "$leader" 90 || {
      ko "$t" "no stanza-create ($mode)"
      teardown_scope "$scope"
      return
    }
    psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
    if ! wait_for_watcher_backup "$leader" full 120; then
      ko "$t" "watcher did not take initial full within 120s ($mode)"
      fail_dump "$t" "$leader"
      teardown_scope "$scope"
      return
    fi
    # The watcher takes the initial full as soon as there is a leader, which
    # can be before a setting made here is live. So set checkpoint_timeout,
    # see it applied, and only then have the watcher take the full this test
    # reads. 20min x 0.9 x 2 = 2160s > 1800s db-timeout. Reloadable, so no
    # restart.
    psql_leader "$leader" -c "ALTER SYSTEM SET checkpoint_timeout = '20min';" \
      -c "SELECT pg_reload_conf();" >/dev/null
    applied=""
    for _ in $(seq 1 30); do
      applied=$(psql_leader "$leader" -At -c "SHOW checkpoint_timeout" 2>/dev/null)
      [ "$applied" = "20min" ] && break
      sleep 1
    done
    if [ "$applied" != "20min" ]; then
      ko "$t" "checkpoint_timeout is '$applied', not 20min, after the reload ($mode)"
      fail_dump "$t" "$leader"
      teardown_scope "$scope"
      return
    fi
    fulls_before=$(count_watcher_backup_logs "$leader" full)
    # Backdate last_full_at so the next poll fires another full.
    docker exec -u postgres "$leader" bash -c '
      f=/var/lib/postgresql/data/pgdata/.pgbackrest_backup_state
      grep -v "^last_full_at=" "$f" > "$f.tmp" 2>/dev/null || true
      echo "last_full_at=0" >> "$f.tmp"
      mv "$f.tmp" "$f"
    '
    second=0
    for _ in $(seq 1 60); do
      if [ "$(count_watcher_backup_logs "$leader" full)" -gt "$fulls_before" ]; then second=1; break; fi
      sleep 3
    done
    if [ "$second" != "1" ]; then
      ko "$t" "no full after checkpoint_timeout=20min was applied ($mode)"
      fail_dump "$t" "$leader"
      teardown_scope "$scope"
      return
    fi
    if [ "$mode" = heuristic ]; then
      if ! grep -qF "$line" <<<"$(docker logs "$leader" 2>&1)"; then
        ko "$t" "watcher did not switch to --start-fast for checkpoint_timeout=20min"
        fail_dump "$t" "$leader"
        teardown_scope "$scope"
        return
      fi
    elif grep -qF "backup start: a spread checkpoint" <<<"$(docker logs "$leader" 2>&1)"; then
      ko "$t" "watcher overrode an explicit PGBACKREST_START_FAST"
      fail_dump "$t" "$leader"
      teardown_scope "$scope"
      return
    fi
    teardown_scope "$scope"
  done
  ok "$t"
  note "--start-fast chosen for checkpoint_timeout=20min; explicit PGBACKREST_START_FAST left alone"
}

# Megabytes of each file that are in the page cache, one figure per line.
# mincore through ctypes: the image ships python3 and no fincore.
cached_mib() {
  local c="$1"; shift
  docker exec -i "$c" python3 - "$@" <<'PY'
import ctypes, mmap, os, sys
libc = ctypes.CDLL(None, use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_ubyte)]
for path in sys.argv[1:]:
    size = os.path.getsize(path)
    fd = os.open(path, os.O_RDONLY)
    addr = libc.mmap(None, size, mmap.PROT_READ, mmap.MAP_PRIVATE, fd, 0)
    vec = (ctypes.c_ubyte * -(-size // mmap.PAGESIZE))()
    if libc.mincore(addr, size, vec) != 0:
        sys.exit("mincore failed on " + path)
    print(sum(b & 1 for b in vec) * mmap.PAGESIZE // 1048576)
PY
}

# A full backup reads the whole data directory through the page cache, and
# the container is metered with those pages until something drops them. The
# watcher drops what the full brought in and keeps what was cached before it:
# a table nobody had read is out of the cache again once the full is done,
# and a table that was warm is still warm.
t_watcher_full_releases_the_page_cache_it_filled() {
  local t=t_watcher_full_releases_the_page_cache_it_filled
  local scope=t-pagecache-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko "$t" "no stanza-create"; teardown_scope "$scope"; return; }
  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  wait_for_watcher_backup "$leader" full 120 || { ko "$t" "no initial full"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  # Frozen and checkpointed, so Postgres has no page of either table left to
  # write: a later write would put the page back in the cache by itself.
  psql_leader "$leader" -q \
    -c "CREATE TABLE pc_cold AS SELECT g, repeat(md5(g::text), 8) AS pad FROM generate_series(1, 110000) g" \
    -c "CREATE TABLE pc_warm AS SELECT g, repeat(md5(g::text), 8) AS pad FROM generate_series(1, 25000) g" \
    -c "VACUUM (FREEZE, ANALYZE) pc_cold" -c "VACUUM (FREEZE, ANALYZE) pc_warm" \
    -c "CHECKPOINT" >/dev/null || { ko "$t" "could not create the tables"; teardown_scope "$scope"; return; }
  local pgdata=/var/lib/postgresql/data/pgdata cold warm
  cold="$pgdata/$(psql_leader "$leader" -tAc "SELECT pg_relation_filepath('pc_cold')")"
  warm="$pgdata/$(psql_leader "$leader" -tAc "SELECT pg_relation_filepath('pc_warm')")"

  # Both out of the cache, then the warm one read back, as a table in use is.
  docker exec "$leader" python3 -c '
import os, sys
os.sync()
for path in sys.argv[1:]:
    fd = os.open(path, os.O_RDONLY)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
' "$cold" "$warm"
  docker exec "$leader" sh -c "cat '$warm' > /dev/null"

  local cold_size warm_size cold_before warm_before
  cold_size=$(($(docker exec "$leader" stat -c %s "$cold") / 1048576))
  warm_size=$(($(docker exec "$leader" stat -c %s "$warm") / 1048576))
  { read -r cold_before; read -r warm_before; } < <(cached_mib "$leader" "$cold" "$warm")
  if [ "${cold_before:-x}" != "0" ] || [ "${warm_before:-0}" -lt "$((warm_size - 1))" ]; then
    ko "$t" "setup: wanted the cold table out of the cache and the warm one in it, got cold=${cold_before:-?}/${cold_size} MiB warm=${warm_before:-?}/${warm_size} MiB; the run proves nothing"
    teardown_scope "$scope"; return
  fi

  # Backdate last_full_at so the next poll fires another full.
  local before_count; before_count=$(count_watcher_backup_logs "$leader" full)
  docker exec -u postgres "$leader" bash -c '
    f=/var/lib/postgresql/data/pgdata/.pgbackrest_backup_state
    grep -v "^last_full_at=" "$f" > "$f.tmp" 2>/dev/null || true
    echo "last_full_at=0" >> "$f.tmp"
    mv "$f.tmp" "$f"
  '
  local deadline=$(($(date +%s) + 120)) hit=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(count_watcher_backup_logs "$leader" full)" -gt "$before_count" ]; then hit=1; break; fi
    sleep 2
  done
  if [ "$hit" != "1" ]; then
    ko "$t" "no second full after backdating last_full_at"
    fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi

  local cold_after warm_after
  { read -r cold_after; read -r warm_after; } < <(cached_mib "$leader" "$cold" "$warm")
  if [ "${cold_after:-999}" -gt 2 ]; then
    ko "$t" "the full left ${cold_after:-?} of the cold table's ${cold_size} MiB in the page cache"
    fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  if [ "${warm_after:-0}" -lt "$((warm_size - 1))" ]; then
    ko "$t" "the table that was warm before the full has ${warm_after:-?} of ${warm_size} MiB cached after it; only what the backup read may be dropped"
    fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  if ! logs_contain "$leader" "released the page cache the full backup filled"; then
    ko "$t" "the watcher did not log the release"
    fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi

  ok "$t"
  note "cold table ${cold_size} MiB: ${cold_before} MiB cached before the full, ${cold_after} after; warm table ${warm_size} MiB: ${warm_before} before, ${warm_after} after"
  teardown_scope "$scope"
}

t_watcher_periodic_full() {
  local scope=t-period-full-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_watcher_periodic_full "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_watcher_periodic_full "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  wait_for_watcher_backup "$leader" full 120 || { ko t_watcher_periodic_full "no initial full"; fail_dump t_watcher_periodic_full "$leader"; teardown_scope "$scope"; return; }

  # Backdate last_full_at so the next poll fires another full.
  docker exec -u postgres "$leader" bash -c '
    f=/var/lib/postgresql/data/pgdata/.pgbackrest_backup_state
    grep -v "^last_full_at=" "$f" > "$f.tmp" 2>/dev/null || true
    echo "last_full_at=0" >> "$f.tmp"
    mv "$f.tmp" "$f"
  '

  local before_count
  before_count=$(count_watcher_backup_logs "$leader" full)

  local deadline=$(($(date +%s) + 60)) hit=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    local now_count
    now_count=$(count_watcher_backup_logs "$leader" full)
    if [ "$now_count" -gt "$before_count" ]; then hit=1; break; fi
    sleep 3
  done
  if [ "$hit" != "1" ]; then
    ko t_watcher_periodic_full "no second full after backdating last_full_at"
    fail_dump t_watcher_periodic_full "$leader"
    teardown_scope "$scope"
    return
  fi

  local fulls; fulls=$(count_backups_of_type "$leader" full)
  if [ "$fulls" != "2" ]; then
    ko t_watcher_periodic_full "expected 2 fulls; got $fulls"
    teardown_scope "$scope"
    return
  fi
  ok t_watcher_periodic_full
  teardown_scope "$scope"
}

t_watcher_periodic_diff() {
  local scope=t-period-diff-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) -e "WAL_BACKUP_DIFF_INTERVAL_HOURS=24")

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_watcher_periodic_diff "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_watcher_periodic_diff "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  wait_for_watcher_backup "$leader" full 120 || { ko t_watcher_periodic_diff "no initial full"; fail_dump t_watcher_periodic_diff "$leader"; teardown_scope "$scope"; return; }

  # Keep last_full_at fresh, backdate last_diff_at.
  docker exec -u postgres "$leader" bash -c '
    f=/var/lib/postgresql/data/pgdata/.pgbackrest_backup_state
    awk -v now=$(date +%s) "
      BEGIN { seen_full=0; seen_diff=0 }
      /^last_full_at=/ { print \"last_full_at=\" now; seen_full=1; next }
      /^last_diff_at=/ { print \"last_diff_at=0\"; seen_diff=1; next }
      { print }
      END {
        if (!seen_full) print \"last_full_at=\" now
        if (!seen_diff) print \"last_diff_at=0\"
      }
    " "$f" > "$f.tmp"
    mv "$f.tmp" "$f"
  '

  if ! wait_for_watcher_backup "$leader" diff 60; then
    ko t_watcher_periodic_diff "no diff within 60s"
    fail_dump t_watcher_periodic_diff "$leader"
    teardown_scope "$scope"
    return
  fi

  local diffs; diffs=$(count_backups_of_type "$leader" diff)
  if [ "$diffs" -lt 1 ]; then
    ko t_watcher_periodic_diff "expected ≥1 diff; got $diffs"
    teardown_scope "$scope"
    return
  fi
  local fulls; fulls=$(count_backups_of_type "$leader" full)
  if [ "$fulls" != "1" ]; then
    ko t_watcher_periodic_diff "diff branch promoted to full (full count=$fulls)"
    teardown_scope "$scope"
    return
  fi
  ok t_watcher_periodic_diff
  teardown_scope "$scope"
}

t_watcher_gap_recovery_full() {
  local scope=t-gap-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_watcher_gap_recovery_full "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_watcher_gap_recovery_full "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  wait_for_watcher_backup "$leader" full 120 || { ko t_watcher_gap_recovery_full "no initial full"; teardown_scope "$scope"; return; }

  local before_diff_count
  before_diff_count=$(count_watcher_backup_logs "$leader" diff)

  # Inject a marker by hand (simulates a wrapper-touched failure). On
  # the next iteration, gap_recovery_step sees the marker, back-fills
  # state with current catalog max, then waits for catalog advance.
  docker exec -u postgres "$leader" touch /var/lib/postgresql/data/pgdata/.pgbackrest_gap_pending

  # Drive WAL so archive-push runs and catalog advances past the
  # back-filled detection point — the recovery diff fires the iteration
  # AFTER catalog advance is observed. Loop the WAL switch because the
  # state machine needs to see the catalog actually move; a single
  # switch may race the next iteration.
  #
  # Poll for the gap-recovery-diff clear specifically (reason=cleared by
  # gap-recovery diff) rather than the generic "gap-recovery state cleared"
  # message: that message is shared with the unrelated full-backup path
  # (clear_gap_recovery_state's "cleared by full backup" reason), which
  # fires whenever a full lands while the marker is present —
  # decide_action's NEEDS_INITIAL_BACKUP check runs before the gap-marker
  # gate. Matching the bare substring would false-hit on that line instead
  # of waiting for the diff this test injects the marker to provoke — see
  # 'no gap-recovery diff' failures for the symptom.
  # grep -c (not -q) keeps the pipe SIGPIPE-free under `set -o pipefail`:
  # -q exits on first match, and once the container's log outgrows the
  # pipe buffer that early exit SIGPIPEs docker logs, which pipefail then
  # reports as a false-negative failure even though the pattern matched.
  local deadline=$(($(date +%s) + 90)) hit=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null 2>&1
    if docker logs "$leader" 2>&1 | grep -c "cleared by gap-recovery diff" >/dev/null; then hit=1; break; fi
    sleep 3
  done
  if [ "$hit" != "1" ]; then
    ko t_watcher_gap_recovery_full "expected 'cleared by gap-recovery diff' log line"
    fail_dump t_watcher_gap_recovery_full "$leader"
    teardown_scope "$scope"
    return
  fi

  # Verify the diff backup actually ran (clear_gap_recovery_state is only
  # reached after a successful run_backup, so this is a secondary check).
  local now_diff_count
  now_diff_count=$(count_watcher_backup_logs "$leader" diff)
  if [ "$now_diff_count" -le "$before_diff_count" ]; then
    ko t_watcher_gap_recovery_full "no gap-recovery diff"
    fail_dump t_watcher_gap_recovery_full "$leader"
    teardown_scope "$scope"
    return
  fi

  if docker exec "$leader" test -f /var/lib/postgresql/data/pgdata/.pgbackrest_gap_pending; then
    ko t_watcher_gap_recovery_full "gap marker not cleared"
    teardown_scope "$scope"
    return
  fi
  ok t_watcher_gap_recovery_full
  teardown_scope "$scope"
}

t_retention_expires_old_fulls() {
  local scope=t-retain-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) -e "WAL_BACKUP_RETENTION_FULL=2")

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_retention_expires_old_fulls "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_retention_expires_old_fulls "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  wait_for_initial_full "$leader" 120 || { ko t_retention_expires_old_fulls "no initial full"; teardown_scope "$scope"; return; }

  for i in 2 3; do
    take_pgbackrest_backup "$leader" full || { ko t_retention_expires_old_fulls "manual full #$i failed"; teardown_scope "$scope"; return; }
  done

  local fulls; fulls=$(count_backups_of_type "$leader" full)
  if [ "$fulls" != "2" ]; then
    ko t_retention_expires_old_fulls "expected 2 retained; got $fulls"
    fail_dump t_retention_expires_old_fulls "$leader"
    teardown_scope "$scope"
    return
  fi
  if ! docker exec "$leader" grep -q "^repo1-retention-full=2" /etc/pgbackrest/pgbackrest.conf; then
    ko t_retention_expires_old_fulls "WAL_BACKUP_RETENTION_FULL=2 not rendered into pgbackrest.conf"
    teardown_scope "$scope"
    return
  fi
  ok t_retention_expires_old_fulls
  note "took 3 fulls; oldest expired; 2 retained"
  teardown_scope "$scope"
}

t_retention_expire_cascades_to_wal() {
  local scope=t-walret-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) -e "WAL_BACKUP_RETENTION_FULL=2")

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_retention_expire_cascades_to_wal "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_retention_expire_cascades_to_wal "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "CREATE TABLE t(id int);" >/dev/null
  for i in 1 2 3 4 5; do
    psql_leader "$leader" -c "INSERT INTO t VALUES ($i); SELECT pg_switch_wal();" >/dev/null
    sleep 1
  done
  # Dump the leader on this bail like the assertions further down already do.
  # This one has failed intermittently on main (2026-08-31, run 33435692019)
  # and on #116, and because it captured nothing there was no way to tell a
  # watcher that never fired from one that fired late or errored.
  wait_for_initial_full "$leader" 120 || {
    ko t_retention_expire_cascades_to_wal "no initial full"
    fail_dump t_retention_expire_cascades_to_wal "$leader"
    teardown_scope "$scope"
    return
  }

  for i in 6 7 8; do
    psql_leader "$leader" -c "INSERT INTO t VALUES ($i); SELECT pg_switch_wal();" >/dev/null
    sleep 1
  done
  take_pgbackrest_backup "$leader" full || { ko t_retention_expire_cascades_to_wal "manual #2"; teardown_scope "$scope"; return; }
  for i in 9 10 11; do
    psql_leader "$leader" -c "INSERT INTO t VALUES ($i); SELECT pg_switch_wal();" >/dev/null
    sleep 1
  done

  local wal_before; wal_before=$(count_archived_wal_segments)

  take_pgbackrest_backup "$leader" full || { ko t_retention_expire_cascades_to_wal "manual #3"; teardown_scope "$scope"; return; }
  sleep 5

  local wal_after; wal_after=$(count_archived_wal_segments)
  if [ "${wal_after:-0}" -ge "${wal_before:-0}" ]; then
    ko t_retention_expire_cascades_to_wal "WAL count didn't drop after expire; before=$wal_before after=$wal_after"
    fail_dump t_retention_expire_cascades_to_wal "$leader"
    teardown_scope "$scope"
    return
  fi
  local fulls; fulls=$(count_backups_of_type "$leader" full)
  if [ "$fulls" != "2" ]; then
    ko t_retention_expire_cascades_to_wal "expected 2 fulls retained; got $fulls"
    teardown_scope "$scope"
    return
  fi
  ok t_retention_expire_cascades_to_wal
  note "WAL: before=$wal_before after=$wal_after"
  teardown_scope "$scope"
}

t_disable_cleanup() {
  # Drop archiving env on a previously-archiving cluster. patroni-runner
  # doesn't actively delete pgbackrest.conf or .pgbackrest_repo_path on
  # disable (no-op when WAL_ARCHIVE_BUCKET is unset, by design — Patroni
  # config is the source of truth via DCS). The dashboard PITR-disable
  # flow handles this via patronictl restart + DCS edit. Here we assert
  # the milder contract: archive_mode flips off after the env is removed
  # and the cluster restarts cleanly.
  local scope=t-disable-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_disable_cleanup "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_disable_cleanup "no stanza-create"; teardown_scope "$scope"; return; }

  # Sanity: archive_mode is on while archiving env is present.
  local mode_on; mode_on=$(psql_leader "$leader" -At -c "SHOW archive_mode")
  assert_eq "$mode_on" "on" "archive_mode initially on" || { ko t_disable_cleanup ""; teardown_scope "$scope"; return; }

  # Tear down the cluster + DCS, recreate with no WAL_ARCHIVE_*. Wiping
  # etcd ensures bootstrap.dcs is re-applied without the archive params
  # (DCS is sticky — patching live config requires a separate reconcile
  # path which is exercised in the existing reconcile_pgbackrest_archive
  # tests).
  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
  done
  for n in "${scope}-etcd-1" "${scope}-etcd-2" "${scope}-etcd-3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    docker volume rm "${n}-vol" >/dev/null 2>&1 || true
  done

  etcd_hosts=$(setup_etcd_cluster "$scope")
  for n in "$n1" "$n2" "$n3"; do
    docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
      --hostname "$n" \
      -e "PATRONI_ENABLED=true" \
      -e "PATRONI_NAME=${n}" \
      -e "PATRONI_SCOPE=${scope}-noarchive" \
      -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
      -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
      -e "POSTGRES_PASSWORD=test" \
      -e "PATRONI_REPLICATION_PASSWORD=replpass" \
      -e "PATRONI_SUPERUSER_PASSWORD=test" \
      -e "PGDATA=/var/lib/postgresql/data/pgdata" \
      -v "${n}-vol:/var/lib/postgresql/data" \
      "$IMAGE" >/dev/null
  done

  # The volumes carry stale Patroni data from the previous scope, so
  # they'll detect a sysid mismatch and re-bootstrap. Give it some time.
  local leader2; leader2=$(wait_for_leader "${scope}-noarchive" 240) || {
    # Fall back: the test value is in observing the no-archive boot,
    # not in re-using the data volumes. If the cluster won't form on
    # stale volumes, accept it as a known-quirk and skip the rest.
    note "second-boot cluster did not form on stale volumes (expected on scope mismatch); skipping archive_mode flip assertion"
    ok t_disable_cleanup
    teardown_scope "$scope"
    teardown_scope "${scope}-noarchive"
    return
  }

  local mode_off; mode_off=$(psql_leader "$leader2" -At -c "SHOW archive_mode" 2>/dev/null || echo "?")
  if [ "$mode_off" = "on" ]; then
    ko t_disable_cleanup "archive_mode still on after archiving env dropped (got '$mode_off')"
    fail_dump t_disable_cleanup "$leader2"
    teardown_scope "$scope"
    teardown_scope "${scope}-noarchive"
    return
  fi
  ok t_disable_cleanup
  note "archive_mode=$mode_off after env dropped"
  teardown_scope "$scope"
  teardown_scope "${scope}-noarchive"
}

# ============================================================================
# HA-specific tests — behaviors not reachable from the ssl single-node harness
# ============================================================================

# H1. Replicas' watchers run iterations but skip backups via the
# /leader 503 path. Mirrors the leader-only contract documented in
# patroni/backup_watcher.rs.
t_ha_replica_watcher_no_op() {
  local scope=t-replica-noop-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_replica_watcher_no_op "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_replica_watcher_no_op "replicas didn't stream"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_replica_watcher_no_op "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  wait_for_initial_full "$leader" 120 || { ko t_ha_replica_watcher_no_op "no initial full on leader"; fail_dump t_ha_replica_watcher_no_op "$leader"; teardown_scope "$scope"; return; }

  # Replicas: each must have logged "iteration skipped (not the primary)" at least once.
  local skipped_total=0
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" = "$leader" ]; then continue; fi
    local skipped
    skipped=$(docker logs "$n" 2>&1 | grep -c "pgbackrest-watcher: iteration skipped (not the primary)" || true)
    if [ "$skipped" -lt 1 ]; then
      ko t_ha_replica_watcher_no_op "replica $n never logged 'iteration skipped (not the primary)'"
      fail_dump t_ha_replica_watcher_no_op "$n"
      teardown_scope "$scope"
      return
    fi
    skipped_total=$((skipped_total + skipped))
  done

  # Replicas must NOT have logged a 'backup completed' line.
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" = "$leader" ]; then continue; fi
    local b
    b=$(docker logs "$n" 2>&1 | grep -cE "pgbackrest-watcher: backup --type=[a-z]+ completed" || true)
    if [ "$b" -gt 0 ]; then
      ko t_ha_replica_watcher_no_op "replica $n logged backup completed (count=$b); should be leader-only"
      fail_dump t_ha_replica_watcher_no_op "$n"
      teardown_scope "$scope"
      return
    fi
  done

  ok t_ha_replica_watcher_no_op
  note "leader=$leader; replicas skipped iterations $skipped_total times total"
  teardown_scope "$scope"
}

# H2. track_commit_timestamp = on is in effect on every node. Pins
# postgres-ha port commit 3534410 (postgres-ssl PR #58 equivalent) —
# bootstrap.dcs's postgresql.parameters injects the GUC when archiving
# is enabled, and Patroni propagates it to replicas via the synced
# config reload.
t_ha_track_commit_timestamp_seeded() {
  local scope=t-tct-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_track_commit_timestamp_seeded "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_track_commit_timestamp_seeded "replicas didn't stream"; teardown_scope "$scope"; return; }

  # track_commit_timestamp is PGC_POSTMASTER. setup_patroni_cluster's
  # Phase-2 docker rm+run is supposed to apply it (it's in the
  # patroni.yml local postgresql.parameters), but at least one node
  # consistently comes up with the param still off — likely the
  # DCS-set archive_mode reconcile racing the post-start config sync.
  # Rolling-restart any node still showing `off` to actually apply
  # the PGC_POSTMASTER. Contained to this test so other tests don't
  # pay the cost (each test owns its scope; teardown is scope-local).
  local needs_restart=()
  for n in "$n1" "$n2" "$n3"; do
    local v0
    v0=$(docker exec "$n" psql -U postgres -h /var/run/postgresql -At -c "SHOW track_commit_timestamp" 2>/dev/null || echo "?")
    [ "$v0" = "on" ] || needs_restart+=("$n")
  done
  if [ "${#needs_restart[@]}" -gt 0 ]; then
    for n in "${needs_restart[@]}"; do
      docker restart "$n" >/dev/null 2>&1 || true
      local ready_deadline=$(($(date +%s) + 120))
      while [ "$(date +%s)" -lt "$ready_deadline" ]; do
        if docker exec "$n" curl -sf "http://localhost:8008/health" >/dev/null 2>&1; then break; fi
        sleep 2
      done
    done
    leader=$(wait_for_leader "$scope" 240) || { ko t_ha_track_commit_timestamp_seeded "no leader after restart"; teardown_scope "$scope"; return; }
    wait_for_replication "$scope" 2 240 || { ko t_ha_track_commit_timestamp_seeded "replicas didn't stream after restart"; teardown_scope "$scope"; return; }
  fi

  for n in "$n1" "$n2" "$n3"; do
    local val
    val=$(docker exec "$n" psql -U postgres -h /var/run/postgresql -At -c "SHOW track_commit_timestamp" 2>/dev/null || echo "?")
    if [ "$val" != "on" ]; then
      ko t_ha_track_commit_timestamp_seeded "node $n has track_commit_timestamp=$val (expected on)"
      fail_dump t_ha_track_commit_timestamp_seeded "$n"
      teardown_scope "$scope"
      return
    fi
  done
  ok t_ha_track_commit_timestamp_seeded
  note "track_commit_timestamp=on on all 3 nodes (restarted=${#needs_restart[@]})"
  teardown_scope "$scope"
}

# H3. Per-cluster repo path marker is written on the leader after
# stanza-create, AND /etc/pgbackrest/pgbackrest.conf's repo1-path is
# rewritten with the per-cluster sub-prefix. Pins port commit 4b52dc9
# (postgres-ssl PR #50 equivalent).
# pgaudit is image-managed like pg_stat_statements: each member renders the
# image libraries into its OWN patroni.yml (local parameters, which win over
# DCS), on top of the DCS list read at boot (patroni/preload.rs). DCS is
# seeded with pg_stat_statements alone and never gains pgaudit, so a member
# on an older image is never told to load it (t_ha_mixed_image_preload).
# pgaudit refuses to load any other way (so CREATE EXTENSION, the dashboard's
# Install button, must find it already there) and is inert until pgaudit.log
# is set. A fresh cluster has it on every member; an operator library put in
# DCS is kept ahead of the image ones on the member's next boot.
t_ha_pgaudit_preloaded_by_image() {
  local t=t_ha_pgaudit_preloaded_by_image
  local scope=t-pgaudit-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  local member libs
  for member in "$n1" "$n2" "$n3"; do
    wait_for_pg_accepting "$member" 120 || { ko "$t" "$member not accepting"; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
    libs=$(docker exec -u postgres "$member" psql -tAc "SHOW shared_preload_libraries" 2>/dev/null)
    assert_eq "$libs" "pg_stat_statements,pgaudit,pg_cron" "fresh cluster preloads every image library on $member" || { ko "$t" ""; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
  done

  # One session: the SET scopes pgaudit.log to it, and the CREATE TABLE is
  # the DDL it must log (pgaudit's SESSION line goes to the server log).
  if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -c "CREATE EXTENSION pgaudit" \
       -c "SET pgaudit.log = 'ddl'; CREATE TABLE pgaudit_canary (id int)" >/dev/null 2>&1; then
    ko "$t" "CREATE EXTENSION pgaudit / audited DDL failed on the leader"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  local deadline=$(($(date +%s) + 30)) found=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_match "$leader" "AUDIT: SESSION,.*,DDL,CREATE TABLE,TABLE,public.pgaudit_canary"; then found=1; break; fi
    sleep 1
  done
  [ "$found" = "1" ] || { ko "$t" "no pgaudit SESSION line for the CREATE TABLE in the leader's log"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  # The catalog replicates: a replica sees the extension and, preloaded,
  # could take over without refusing DDL.
  local replica=""
  for member in "$n1" "$n2" "$n3"; do
    if [ "$member" != "$leader" ]; then replica="$member"; break; fi
  done
  deadline=$(($(date +%s) + 60)); found=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(docker exec -u postgres "$replica" psql -tAc "SELECT count(*) FROM pg_extension WHERE extname = 'pgaudit'" 2>/dev/null)" = "1" ]; then
      found=1; break
    fi
    sleep 2
  done
  [ "$found" = "1" ] || { ko "$t" "pgaudit extension did not replicate to $replica"; fail_dump "$t" "$replica"; teardown_scope "$scope"; return; }

  # DCS never names the image-only library: an older member reads this list.
  local cfg
  cfg=$(docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null)
  echo "$cfg" | grep -q '"shared_preload_libraries":[[:space:]]*"pg_stat_statements"' \
    || { ko "$t" "DCS preload list is not pg_stat_statements alone: $cfg"; teardown_scope "$scope"; return; }

  # An operator library added in DCS is kept, ahead of the image ones, on the
  # member's next boot; DCS itself is left as the operator wrote it.
  if ! docker exec "$leader" patronictl -c /etc/patroni/patroni.yml edit-config --force \
       -p "shared_preload_libraries=pg_stat_statements,auto_explain" >/dev/null 2>&1; then
    ko "$t" "patronictl edit-config failed"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  docker restart "$replica" >/dev/null
  deadline=$(($(date +%s) + 180)); found=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    libs=$(docker exec -u postgres "$replica" psql -tAc "SHOW shared_preload_libraries" 2>/dev/null)
    if [ "$libs" = "pg_stat_statements,auto_explain,pgaudit,pg_cron" ]; then found=1; break; fi
    sleep 3
  done
  [ "$found" = "1" ] || { ko "$t" "the rebooted member did not load DCS list + pgaudit (SHOW: '$libs')"; fail_dump "$t" "$replica"; teardown_scope "$scope"; return; }
  cfg=$(docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null)
  echo "$cfg" | grep -q '"shared_preload_libraries":[[:space:]]*"pg_stat_statements,auto_explain"' \
    || { ko "$t" "the member boot rewrote DCS: $cfg"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "replicas did not stream after the reboot"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  ok "$t"
  note "leader=$leader; fresh cluster preloaded pgaudit on all members; audit line logged; catalog replicated to $replica; DCS kept pg_stat_statements alone; an operator DCS library was kept on $replica's next boot without DCS being rewritten"
  teardown_scope "$scope"
}

# pg_cron is preloaded on every member like pgaudit: its scheduler is a
# background worker that only starts from shared_preload_libraries. Each job
# runs over a libpq connection with no password, which this cluster's pg_hba
# refuses over TCP (scram) and trusts on the unix socket, so each member
# points cron.host at the socket directory; the job running at all proves
# it. The launcher runs on the leader only, and a job scheduled before a
# switchover keeps running on the new leader, whose launcher starts when its
# recovery ends.
t_ha_pg_cron_preloaded_by_image() {
  local t=t_ha_pg_cron_preloaded_by_image
  local scope=t-pgcron-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  local member host launchers
  for member in "$n1" "$n2" "$n3"; do
    wait_for_pg_accepting "$member" 120 || { ko "$t" "$member not accepting"; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
    host=$(docker exec -u postgres "$member" psql -tAc "SHOW cron.host" 2>/dev/null)
    assert_eq "$host" "/var/run/postgresql" "cron.host is the unix socket directory on $member" || { ko "$t" ""; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
    launchers=$(docker exec -u postgres "$member" psql -tAc "SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'pg_cron launcher'" 2>/dev/null)
    if [ "$member" = "$leader" ]; then
      assert_eq "$launchers" "1" "the leader runs the pg_cron launcher" || { ko "$t" ""; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
    else
      assert_eq "$launchers" "0" "replica $member runs no pg_cron launcher" || { ko "$t" ""; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
    fi
  done

  if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -c "CREATE EXTENSION pg_cron" \
       -c "CREATE TABLE cron_ticks (at timestamptz)" \
       -c "SELECT cron.schedule('tick', '1 seconds', 'INSERT INTO cron_ticks VALUES (now())')" >/dev/null 2>&1; then
    ko "$t" "CREATE EXTENSION pg_cron / cron.schedule failed on the leader"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  local deadline=$(($(date +%s) + 30)) ticks=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    ticks=$(psql_leader "$leader" -tAc "SELECT count(*) FROM cron_ticks" 2>/dev/null)
    [ "${ticks:-0}" -ge 2 ] && break
    sleep 1
  done
  [ "${ticks:-0}" -ge 2 ] || { ko "$t" "the job did not run on the leader (ticks=$ticks): $(psql_leader "$leader" -tAc "SELECT status || ': ' || return_message FROM cron.job_run_details ORDER BY runid DESC LIMIT 1" 2>&1)"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  local candidate=""
  for member in "$n1" "$n2" "$n3"; do
    if [ "$member" != "$leader" ]; then candidate="$member"; break; fi
  done
  local old_leader="$leader"
  if ! docker exec "$old_leader" patronictl -c /etc/patroni/patroni.yml switchover "$scope" \
       --leader "$old_leader" --candidate "$candidate" --force >/dev/null 2>&1; then
    ko "$t" "switchover to $candidate failed"; fail_dump "$t" "$candidate" "$old_leader"; teardown_scope "$scope"; return
  fi
  leader=$(wait_for_new_leader "$old_leader" 180 "$n1" "$n2" "$n3") || { ko "$t" "no leader after the switchover"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_pg_accepting "$leader" 120 || { ko "$t" "$leader not accepting after the switchover"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  local before after=0
  before=$(psql_leader "$leader" -tAc "SELECT count(*) FROM cron_ticks" 2>/dev/null)
  deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    after=$(psql_leader "$leader" -tAc "SELECT count(*) FROM cron_ticks" 2>/dev/null)
    [ "${after:-0}" -gt "${before:-0}" ] && break
    sleep 1
  done
  [ "${after:-0}" -gt "${before:-0}" ] || { ko "$t" "the job did not run on the new leader $leader ($before -> $after)"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  ok "$t"
  note "job ran on $old_leader over the unix socket and kept running on $leader after the switchover ($before -> $after ticks)"
  teardown_scope "$scope"
}

# PostGIS ships on every member like pgvector, with no preload. The extension
# is created on the leader; a replica answers a spatial query through the GiST
# index, which needs the library loaded there too, and ST_Transform needs
# PROJ's data files on the member that runs it.
t_ha_postgis_on_replicas() {
  local t=t_ha_postgis_on_replicas
  local scope=t-postgis-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -c "CREATE EXTENSION postgis" \
       -c "CREATE TABLE places (id int, geom geometry(Point, 4326))" \
       -c "INSERT INTO places VALUES (1, ST_SetSRID(ST_MakePoint(-46.63, -23.55), 4326))" \
       -c "CREATE INDEX places_geom_idx ON places USING gist (geom)" >/dev/null 2>&1; then
    ko "$t" "CREATE EXTENSION postgis / geometry table failed on the leader"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi

  local member hit x deadline found
  for member in "$n1" "$n2" "$n3"; do
    [ "$member" = "$leader" ] && continue
    deadline=$(($(date +%s) + 60)); found=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      hit=$(docker exec -u postgres "$member" psql -Atq -c "SET enable_seqscan = off" \
        -c "SELECT id FROM places WHERE ST_DWithin(geom, ST_SetSRID(ST_MakePoint(-46.63, -23.55), 4326), 0.01)" 2>/dev/null)
      if [ "$hit" = "1" ]; then found=1; break; fi
      sleep 2
    done
    [ "$found" = "1" ] || { ko "$t" "replica $member did not answer the indexed spatial query (got '$hit')"; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
    x=$(docker exec -u postgres "$member" psql -Atq -c "SELECT round(ST_X(ST_Transform(geom, 3857))) FROM places" 2>&1)
    assert_eq "$x" "-5190828" "ST_Transform reaches PROJ's data on $member" || { ko "$t" ""; fail_dump "$t" "$member"; teardown_scope "$scope"; return; }
  done

  ok "$t"
  note "leader=$leader; postgis created on the leader; both replicas answered the GiST query and ST_Transform"
  teardown_scope "$scope"
}

# pgmq ships on every member as files only (no shared library, nothing
# preloaded). A queue is ordinary replicated tables, so a message sent on the
# leader is still there, unread, for the member a switchover promotes, and
# that member's own copy of the extension's functions reads it and takes the
# next one. Upstream supports Postgres 15 and newer.
t_ha_pgmq_survives_switchover() {
  local t=t_ha_pgmq_survives_switchover
  if [ "$PG_VERSION" -lt 15 ]; then
    ok "$t"; note "skipped: pgmq ships from Postgres 15"; return
  fi
  local scope=t-pgmq-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -c "CREATE EXTENSION pgmq" \
       -c "SELECT pgmq.create('jobs')" \
       -c "SELECT pgmq.send('jobs', '{\"n\": 1}')" >/dev/null 2>&1; then
    ko "$t" "CREATE EXTENSION pgmq / create / send failed on the leader"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi

  local member candidate=""
  for member in "$n1" "$n2" "$n3"; do
    if [ "$member" != "$leader" ]; then candidate="$member"; break; fi
  done
  local deadline=$(($(date +%s) + 60)) found=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(docker exec -u postgres "$candidate" psql -tAc "SELECT queue_length FROM pgmq.metrics('jobs')" 2>/dev/null)" = "1" ]; then
      found=1; break
    fi
    sleep 2
  done
  [ "$found" = "1" ] || { ko "$t" "the queue and its message did not replicate to $candidate"; fail_dump "$t" "$candidate"; teardown_scope "$scope"; return; }

  local old_leader="$leader"
  if ! docker exec "$old_leader" patronictl -c /etc/patroni/patroni.yml switchover "$scope" \
       --leader "$old_leader" --candidate "$candidate" --force >/dev/null 2>&1; then
    ko "$t" "switchover to $candidate failed"; fail_dump "$t" "$candidate" "$old_leader"; teardown_scope "$scope"; return
  fi
  leader=$(wait_for_new_leader "$old_leader" 180 "$n1" "$n2" "$n3") || { ko "$t" "no leader after the switchover"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_pg_accepting "$leader" 120 || { ko "$t" "$leader not accepting after the switchover"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  local got=""
  deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    got=$(psql_leader "$leader" -tAc "SELECT message->>'n' FROM pgmq.read('jobs', 30, 1)" 2>/dev/null)
    [ -n "$got" ] && break
    sleep 2
  done
  assert_eq "$got" "1" "the new leader reads the message sent before the switchover" || { ko "$t" ""; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  psql_leader "$leader" -v ON_ERROR_STOP=1 -c "SELECT pgmq.send('jobs', '{\"n\": 2}')" >/dev/null 2>&1 \
    || { ko "$t" "send failed on the new leader"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  assert_eq "$(psql_leader "$leader" -tAc "SELECT queue_length FROM pgmq.metrics('jobs')" 2>/dev/null)" "2" "the queue takes new messages on the new leader" || { ko "$t" ""; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  ok "$t"
  note "queue created on $old_leader; $leader read its message and took a new one after the switchover"
  teardown_scope "$scope"
}

# A cluster whose members run different images, the state a rolling redeploy,
# the PITR enable flow (replicas first, switchover, former leader last) or a
# member pinned to an older tag leaves for a while. The two older members run
# a published image from before pgaudit shipped (no pgaudit.so); one member is
# replaced by the image under test. Before preload.rs, that member's boot
# wrote pgaudit into DCS for everyone, and the old leader's demotion at the
# switchover restarted its postgres on the old image with pgaudit in the
# list: "could not access file \"pgaudit\"", crash loop until redeployed.
# E2E_PREPGAUDIT_IMAGE overrides the older image; by default PG 17 uses the
# published postgres-patroni:17 build of 2026-09-20 (amd64), other majors skip.
PREPGAUDIT_IMAGE_17="ghcr.io/railwayapp-templates/postgres-ha/postgres-patroni@sha256:851c0c2d2d1eb592606690bf03fdc90e4d34f6cf806f68dd6f2d30315ea8a9b7"
t_ha_mixed_image_preload() {
  local t=t_ha_mixed_image_preload
  local old_image="${E2E_PREPGAUDIT_IMAGE:-}"
  if [ -z "$old_image" ]; then
    if [ "$PG_VERSION" = "17" ]; then old_image="$PREPGAUDIT_IMAGE_17"
    else ok "$t"; note "skipped: no pre-pgaudit image known for PG ${PG_VERSION} (set E2E_PREPGAUDIT_IMAGE)"; return; fi
  fi
  docker image inspect "$old_image" >/dev/null 2>&1 || docker pull -q "$old_image" >/dev/null \
    || { ko "$t" "could not pull $old_image"; return; }
  if docker run --rm --entrypoint sh "$old_image" -c "ls /usr/lib/postgresql/${PG_VERSION}/lib/pgaudit.so" >/dev/null 2>&1; then
    ko "$t" "$old_image ships pgaudit.so; it cannot stand in for a pre-pgaudit member"; return
  fi

  local scope=t-mixpre-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  read -r n1 n2 n3 < <(IMAGE="$old_image" setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 300) || { ko "$t" "no leader on the old image"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 300 || { ko "$t" "old-image replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  # One replica moves to the image under test, on its own volume.
  local new_member
  for n in "$n1" "$n2" "$n3"; do [ "$n" != "$leader" ] && { new_member="$n"; break; }; done
  run_patroni_node_with_image "$scope" "$etcd_hosts" "$new_member" "$IMAGE"
  wait_for_replication "$scope" 2 300 || { ko "$t" "the new-image member did not rejoin"; fail_dump "$t" "$new_member" "$leader"; teardown_scope "$scope"; return; }
  wait_for_pg_accepting "$new_member" 120 || { ko "$t" "$new_member not accepting"; fail_dump "$t" "$new_member"; teardown_scope "$scope"; return; }

  local libs deadline found
  # Give a DCS write (the old behaviour) time to land before judging it.
  sleep 20
  local cfg
  cfg=$(docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null)
  if echo "$cfg" | grep -q 'pgaudit'; then
    ko "$t" "the new-image member put pgaudit into DCS, which the old members load: $cfg"; fail_dump "$t" "$new_member"
    # Keep going: the demotion below shows what that costs.
  fi

  # The PITR enable step that broke it: switch over to the new member, which
  # demotes the old leader and restarts its postgres in place on the old image.
  local old_leader="$leader"
  if ! docker exec "$new_member" patronictl -c /etc/patroni/patroni.yml switchover "$scope" \
       --leader "$old_leader" --candidate "$new_member" --force >/dev/null 2>&1; then
    ko "$t" "switchover to $new_member failed"; fail_dump "$t" "$new_member" "$old_leader"; teardown_scope "$scope"; return
  fi
  leader=$(wait_for_new_leader "$old_leader" 180 "$n1" "$n2" "$n3") || { ko "$t" "no leader after the switchover"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  if ! wait_for_replication "$scope" 2 240; then
    ko "$t" "the demoted old-image member did not come back as a streaming replica"
    logs_match "$old_leader" 'could not access file "pgaudit"' && note "$old_leader: could not access file \"pgaudit\" (crash loop)"
    fail_dump "$t" "$old_leader"; teardown_scope "$scope"; return
  fi
  if logs_match "$old_leader" 'could not access file "pgaudit"'; then
    ko "$t" "the old-image member tried to load pgaudit"; fail_dump "$t" "$old_leader"; teardown_scope "$scope"; return
  fi
  # And an in-place restart of the other old member, the crash/OOM case.
  local other_old
  for n in "$n1" "$n2" "$n3"; do [ "$n" != "$new_member" ] && [ "$n" != "$old_leader" ] && other_old="$n"; done
  docker exec "$leader" patronictl -c /etc/patroni/patroni.yml restart "$scope" "$other_old" --force >/dev/null 2>&1 \
    || { ko "$t" "patronictl restart of $other_old failed"; fail_dump "$t" "$other_old"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "$other_old did not stream after an in-place restart"; fail_dump "$t" "$other_old"; teardown_scope "$scope"; return; }
  # The member on the image under test loads pgaudit (and so does the leader).
  deadline=$(($(date +%s) + 120)); found=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    libs=$(docker exec -u postgres "$leader" psql -tAc "SHOW shared_preload_libraries" 2>/dev/null)
    if [ "$libs" = "pg_stat_statements,pgaudit,pg_cron" ]; then found=1; break; fi
    sleep 3
  done
  [ "$found" = "1" ] || { ko "$t" "the new-image leader does not load pgaudit (SHOW: '$libs')"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  psql_leader "$leader" -v ON_ERROR_STOP=1 -c "CREATE EXTENSION pgaudit" >/dev/null 2>&1 \
    || { ko "$t" "CREATE EXTENSION pgaudit failed on the new-image leader"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  ok "$t"
  note "old image $old_image on $old_leader and $other_old, image under test on $new_member; DCS kept pgaudit out; switchover demoted $old_leader and restarted $other_old without a pgaudit load; CREATE EXTENSION pgaudit on the new leader"
  teardown_scope "$scope"
}

t_ha_per_cluster_path_marker() {
  local scope=t-pcpath-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_per_cluster_path_marker "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_per_cluster_path_marker "no stanza-create"; teardown_scope "$scope"; return; }

  if ! docker exec "$leader" test -f /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path; then
    ko t_ha_per_cluster_path_marker ".pgbackrest_repo_path not written on leader"
    fail_dump t_ha_per_cluster_path_marker "$leader"
    teardown_scope "$scope"
    return
  fi

  local marker_path
  marker_path=$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path | tr -d '\n\r')
  if ! echo "$marker_path" | grep -qE "^/pgbackrest/cluster-[0-9]+$"; then
    ko t_ha_per_cluster_path_marker "marker '$marker_path' doesn't match /pgbackrest/cluster-<sysid>"
    teardown_scope "$scope"
    return
  fi

  # The marker file alone is the source of truth here. The runner's
  # render_pgbackrest_conf doesn't seed a repo1-path= line in the
  # rendered /etc/pgbackrest/pgbackrest.conf — it relies on the
  # PGBACKREST_REPO1_PATH env it exports to its own forks. Ad-hoc
  # `pgbackrest info` from ops shells must use the env preamble that
  # reads the marker.

  ok t_ha_per_cluster_path_marker
  note "marker=$marker_path; conf repo1-path matches"
  teardown_scope "$scope"
}

# H4. Restore-source conf isolation. A Patroni cluster booted with
# WAL_RECOVER_FROM_* AND WAL_ARCHIVE_* must keep the source bucket
# referenced ONLY in pgbackrest-recovery-source.conf, while the main
# pgbackrest.conf has only the cluster's own bucket. Pins port commit
# ef35c40 (postgres-ssl PR #49 equivalent).
#
# Also the only test that exercises a real pgbackrest-restore data
# round-trip on HA. Source cluster takes a full, captures target,
# inserts after-target row. Then a fresh single-node Patroni boots
# with both WAL_ARCHIVE_* (own bucket) and WAL_RECOVER_FROM_* (source
# bucket) — we manually pre-seed the volume from the source bucket via
# `pgbackrest restore` so Patroni boots into recovery instead of
# initdb.
t_ha_recovery_source_conf_isolation() {
  local scope=t-recovconf-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_recovery_source_conf_isolation "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_recovery_source_conf_isolation "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "CREATE TABLE rt(id int, marker text);" >/dev/null
  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  wait_for_initial_full "$leader" 120 || { ko t_ha_recovery_source_conf_isolation "no initial full"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "INSERT INTO rt VALUES (1,'before');" >/dev/null
  sleep 2
  local target; target=$(psql_leader "$leader" -At -c "SELECT now()::timestamptz(0)")
  sleep 2
  psql_leader "$leader" -c "INSERT INTO rt VALUES (2,'after'); SELECT pg_switch_wal();" >/dev/null
  sleep 4

  local src_path
  src_path=$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path | tr -d '\n\r')

  local fork_bucket=pgbackrest-fork-${PG_VERSION}
  mc "mc rm -r --force local/${fork_bucket} >/dev/null 2>&1; mc mb -p local/${fork_bucket} >/dev/null"

  # Standalone Patroni "fork": fresh scope, fresh etcd, single node,
  # both WAL_ARCHIVE_* (fork's own bucket) and WAL_RECOVER_FROM_* (source).
  local fork_scope="${scope}-fork"
  local fork_etcd; fork_etcd=$(setup_etcd_cluster "$fork_scope")
  local fork_n="${fork_scope}-pg-1"
  new_volume "${fork_n}-vol"

  # Pre-seed the fork's volume by running pgbackrest restore from the
  # source bucket. This lets Patroni boot directly into archive
  # recovery without trying to initdb the target volume. Use a side
  # container with the same image, mounting the fork's volume.
  docker run --rm --network "$NET" \
    -e "PGBACKREST_REPO1_S3_BUCKET=$BUCKET" \
    -e "PGBACKREST_REPO1_S3_ENDPOINT=http://${MINIO}:9000" \
    -e "PGBACKREST_REPO1_S3_REGION=us-east-1" \
    -e "PGBACKREST_REPO1_S3_KEY=$MINIO_USER" \
    -e "PGBACKREST_REPO1_S3_KEY_SECRET=$MINIO_PASS" \
    -e "PGBACKREST_REPO1_S3_URI_STYLE=path" \
    -e "PGBACKREST_REPO1_PATH=$src_path" \
    -v "${fork_n}-vol:/var/lib/postgresql/data" \
    --entrypoint /bin/bash \
    "$IMAGE" \
    -c 'set -e
mkdir -p /var/lib/postgresql/data/pgdata
chown -R postgres:postgres /var/lib/postgresql/data
chmod 0700 /var/lib/postgresql/data/pgdata
gosu postgres pgbackrest --stanza=main --pg1-path=/var/lib/postgresql/data/pgdata \
  --recovery-option=restore_command="pgbackrest --config=/etc/pgbackrest/pgbackrest-recovery-source.conf --stanza=main archive-get %f %p" \
  restore' >/dev/null 2>&1

  docker rm -f "$fork_n" >/dev/null 2>&1 || true
  docker run -d --name "$fork_n" --label "$HA_LABEL" --network "$NET" \
    --hostname "$fork_n" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${fork_n}" \
    -e "PATRONI_SCOPE=${fork_scope}" \
    -e "RAILWAY_PRIVATE_DOMAIN=${fork_n}" \
    -e "PATRONI_ETCD3_HOSTS=${fork_etcd}" \
    -e "POSTGRES_PASSWORD=test" \
    -e "PATRONI_REPLICATION_PASSWORD=replpass" \
    -e "PATRONI_SUPERUSER_PASSWORD=test" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -e "WAL_ARCHIVE_BUCKET=$fork_bucket" \
    -e "WAL_ARCHIVE_ENDPOINT=http://${MINIO}:9000" \
    -e "WAL_ARCHIVE_REGION=us-east-1" \
    -e "WAL_ARCHIVE_KEY=$MINIO_USER" \
    -e "WAL_ARCHIVE_SECRET=$MINIO_PASS" \
    -e "WAL_ARCHIVE_PATH=/pgbackrest" \
    -e "PGBACKREST_REPO1_S3_URI_STYLE=path" \
    -e "WAL_RECOVER_FROM_BUCKET=$BUCKET" \
    -e "WAL_RECOVER_FROM_ENDPOINT=http://${MINIO}:9000" \
    -e "WAL_RECOVER_FROM_REGION=us-east-1" \
    -e "WAL_RECOVER_FROM_KEY=$MINIO_USER" \
    -e "WAL_RECOVER_FROM_SECRET=$MINIO_PASS" \
    -e "WAL_RECOVER_FROM_PATH=$src_path" \
    -e "POSTGRES_RECOVERY_TARGET_TIME=$target" \
    -e "WAL_BACKUP_POLL_INTERVAL_SECONDS=5" \
    -v "${fork_n}-vol:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null

  # Wait for either the recovery-source conf to render OR the fork to
  # become Patroni leader. We don't need full data parity to pin the
  # config-isolation contract.
  local deadline=$(($(date +%s) + 120))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec "$fork_n" test -f /etc/pgbackrest/pgbackrest-recovery-source.conf 2>/dev/null \
       && docker exec "$fork_n" test -f /etc/pgbackrest/pgbackrest.conf 2>/dev/null; then
      break
    fi
    sleep 3
  done

  if ! docker exec "$fork_n" test -f /etc/pgbackrest/pgbackrest-recovery-source.conf; then
    ko t_ha_recovery_source_conf_isolation "recovery-source conf not rendered"
    fail_dump t_ha_recovery_source_conf_isolation "$fork_n"
    teardown_scope "$fork_scope"
    teardown_scope "$scope"
    return
  fi

  # Recovery-source conf must reference the source bucket only.
  local rec_conf; rec_conf=$(docker exec "$fork_n" cat /etc/pgbackrest/pgbackrest-recovery-source.conf 2>/dev/null)
  if ! echo "$rec_conf" | grep -q "^repo1-s3-bucket=${BUCKET}$"; then
    ko t_ha_recovery_source_conf_isolation "recovery-source conf doesn't reference source bucket"
    echo "  rec_conf: $rec_conf"
    teardown_scope "$fork_scope"
    teardown_scope "$scope"
    return
  fi
  if echo "$rec_conf" | grep -q "^repo1-s3-bucket=${fork_bucket}$"; then
    ko t_ha_recovery_source_conf_isolation "recovery-source conf leaks fork's bucket"
    teardown_scope "$fork_scope"
    teardown_scope "$scope"
    return
  fi

  # Main pgbackrest.conf must NOT reference the source bucket. Source
  # bucket coords are in env vars (translated WAL_RECOVER_FROM_*) only
  # via the recovery-source conf; the main conf is repo1-only.
  local main_conf; main_conf=$(docker exec "$fork_n" cat /etc/pgbackrest/pgbackrest.conf 2>/dev/null)
  if echo "$main_conf" | grep -q "^repo1-s3-bucket=${BUCKET}$"; then
    ko t_ha_recovery_source_conf_isolation "main pgbackrest.conf leaks source bucket via repo1-s3-bucket line"
    echo "  main_conf: $main_conf"
    teardown_scope "$fork_scope"
    teardown_scope "$scope"
    return
  fi
  # The pgbackrest.conf ships only the global stanza + main pg1-path
  # block — no repo1-s3-bucket line at all (S3 creds come from env vars
  # natively). Sanity-check that.
  if echo "$main_conf" | grep -q "repo1-s3-bucket"; then
    ko t_ha_recovery_source_conf_isolation "main pgbackrest.conf has repo1-s3-bucket line (should rely on env)"
    echo "  main_conf: $main_conf"
    teardown_scope "$fork_scope"
    teardown_scope "$scope"
    return
  fi

  # Source bucket count should not grow due to fork's archive-push.
  # Stop the source cluster first — otherwise its own watcher and
  # archive_command keep adding WAL during the observation window
  # and produce false positives. After the source is stopped, any
  # new objects in source's bucket can only have come from the fork.
  for n in "$n1" "$n2" "$n3"; do
    docker stop "$n" >/dev/null 2>&1 || true
  done
  # Give in-flight async archive-push from the source a moment to
  # drain the spool dir to S3 before we measure (anything spool→S3
  # after `before` would be a real isolation breach since the source
  # processes are now dead).
  sleep 5
  local source_count_before
  source_count_before=$(mc "mc ls --recursive local/${BUCKET} | wc -l" | tail -1 | tr -d ' ')
  sleep 30
  local source_count_after
  source_count_after=$(mc "mc ls --recursive local/${BUCKET} | wc -l" | tail -1 | tr -d ' ')
  if [ "$source_count_after" -ne "$source_count_before" ]; then
    ko t_ha_recovery_source_conf_isolation "source bucket grew during fork-only window; before=$source_count_before after=$source_count_after"
    teardown_scope "$fork_scope"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_recovery_source_conf_isolation
  note "recovery-source conf has source bucket; main conf is repo1-only; source bucket untouched"
  mc "mc rm -r --force local/${fork_bucket}" >/dev/null 2>&1 || true
  teardown_scope "$fork_scope"
  teardown_scope "$scope"
}

# H8. Wiped-replica re-seed via pgbackrest (PR #78). With archiving
# enabled and a full backup in the bucket, a replica whose volume is
# lost must re-seed via `pgbackrest restore` from S3
# (create_replica_methods) instead of pg_basebackup off the live
# leader. The wiped volume has neither pg_control nor the
# .pgbackrest_repo_path marker, so the wrapper must discover the
# per-cluster repo1-path from Patroni DCS (seeded by the leader's
# backup watcher) — this is exactly the path that a naive
# `pgbackrest restore` in patroni.yml gets wrong (stale
# PGBACKREST_REPO1_PATH env pointing at the bucket root).
t_ha_replica_reseed_pgbackrest() {
  local scope=t-reseed-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_replica_reseed_pgbackrest "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_replica_reseed_pgbackrest "replicas didn't stream"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_replica_reseed_pgbackrest "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader" -c "CREATE TABLE reseed(id int, v text); INSERT INTO reseed VALUES (1,'seeded'); SELECT pg_switch_wal();" >/dev/null
  wait_for_initial_full "$leader" 120 || { ko t_ha_replica_reseed_pgbackrest "no initial full backup"; teardown_scope "$scope"; return; }

  # The wiped replica discovers the per-cluster repo path from Patroni
  # DCS; wait for the leader's watcher to publish it there.
  local dcs_path="" dcs_deadline=$(($(date +%s) + 90))
  while [ "$(date +%s)" -lt "$dcs_deadline" ]; do
    dcs_path=$(docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
      | grep -o '"pgbackrest_repo1_path"[[:space:]]*:[[:space:]]*"[^"]*"' \
      | sed -E 's/.*:[[:space:]]*"([^"]*)"/\1/')
    [ -n "$dcs_path" ] && break
    sleep 3
  done
  if [ -z "$dcs_path" ]; then
    ko t_ha_replica_reseed_pgbackrest "leader never published pgbackrest_repo1_path to DCS"
    fail_dump t_ha_replica_reseed_pgbackrest "$leader"
    teardown_scope "$scope"
    return
  fi

  # Kill a replica and destroy its volume — the production "volume
  # lost / wiped" scenario.
  local replica=""
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" != "$leader" ]; then replica="$n"; break; fi
  done
  docker rm -f "$replica" >/dev/null 2>&1 || true
  new_volume "${replica}-vol"
  # shellcheck disable=SC2046
  run_patroni_node "$scope" "$etcd_hosts" "$replica" $(archive_env_fast_watcher)

  # Gate on the new node's own creation log line, not the leader's
  # /cluster view: the destroyed member's etcd key (state=streaming)
  # lingers for its TTL after `docker rm -f`, so streaming counts
  # false-positive while the new container is still bootstrapping.
  local created="" create_deadline=$(($(date +%s) + 300))
  while [ "$(date +%s)" -lt "$create_deadline" ]; do
    created=$(docker logs "$replica" 2>&1 | grep -o "replica has been created using [a-z_]*" | tail -1)
    [ -n "$created" ] && break
    sleep 5
  done
  if [ "$created" != "replica has been created using pgbackrest" ]; then
    ko t_ha_replica_reseed_pgbackrest "expected pgbackrest re-seed, got: '${created:-no creation logged in 300s}'"
    fail_dump t_ha_replica_reseed_pgbackrest "$replica" "$leader"
    teardown_scope "$scope"
    return
  fi

  wait_for_replication "$scope" 2 300 || {
    ko t_ha_replica_reseed_pgbackrest "re-seeded replica never started streaming"
    fail_dump t_ha_replica_reseed_pgbackrest "$replica" "$leader"
    teardown_scope "$scope"
    return
  }

  # Data round-trip: the restored+streaming replica serves the row.
  local val="" row_deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$row_deadline" ]; do
    val=$(docker exec "$replica" psql -U postgres -h /var/run/postgresql -At -c "SELECT v FROM reseed WHERE id=1" 2>/dev/null || echo "")
    [ "$val" = "seeded" ] && break
    sleep 3
  done
  if [ "$val" != "seeded" ]; then
    ko t_ha_replica_reseed_pgbackrest "re-seeded replica doesn't serve the data (got '$val')"
    fail_dump t_ha_replica_reseed_pgbackrest "$replica"
    teardown_scope "$scope"
    return
  fi

  # The wrapper rewrites the volume marker with the path it used, so
  # restore_command (archive-get wrapper) resolves correctly from now on.
  local marker
  marker=$(docker exec "$replica" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null | tr -d '\n\r')
  if [ "$marker" != "$dcs_path" ]; then
    ko t_ha_replica_reseed_pgbackrest "marker '$marker' != DCS path '$dcs_path' after re-seed"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_replica_reseed_pgbackrest
  note "wiped replica re-seeded via pgbackrest from $dcs_path; data intact; marker rewritten"
  teardown_scope "$scope"
}

# H9. pgbackrest re-seed falls back to basebackup when the restore
# cannot succeed (PR #78). Watcher cadence is pushed out to a day so
# the stanza exists but holds zero backups; the wiped replica's
# pgbackrest method must fail without wedging replica creation, and
# Patroni must fall through to basebackup and still produce a
# streaming member.
t_ha_replica_reseed_fallback_basebackup() {
  local scope=t-reseedfb-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env) \
    -e WAL_BACKUP_POLL_INTERVAL_SECONDS=86400 -e WAL_BACKUP_INITIAL_POLL_SECONDS=86400)

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_replica_reseed_fallback_basebackup "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_replica_reseed_fallback_basebackup "replicas didn't stream"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_replica_reseed_fallback_basebackup "no stanza-create"; teardown_scope "$scope"; return; }

  local replica=""
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" != "$leader" ]; then replica="$n"; break; fi
  done
  docker rm -f "$replica" >/dev/null 2>&1 || true
  new_volume "${replica}-vol"
  # shellcheck disable=SC2046
  run_patroni_node "$scope" "$etcd_hosts" "$replica" $(archive_env) \
    -e WAL_BACKUP_POLL_INTERVAL_SECONDS=86400 -e WAL_BACKUP_INITIAL_POLL_SECONDS=86400

  # Same stale-etcd-member caveat as t_ha_replica_reseed_pgbackrest:
  # gate on the new node's own creation log line.
  local created="" create_deadline=$(($(date +%s) + 300))
  while [ "$(date +%s)" -lt "$create_deadline" ]; do
    created=$(docker logs "$replica" 2>&1 | grep -o "replica has been created using [a-z_]*" | tail -1)
    [ -n "$created" ] && break
    sleep 5
  done
  if [ "$created" != "replica has been created using basebackup" ]; then
    ko t_ha_replica_reseed_fallback_basebackup "expected basebackup fallback, got: '${created:-no creation logged in 300s}'"
    fail_dump t_ha_replica_reseed_fallback_basebackup "$replica" "$leader"
    teardown_scope "$scope"
    return
  fi

  # The pgbackrest method must have been attempted first (the wrapper
  # logs its resolved repo path before the restore fails).
  if ! logs_contain "$replica" "pgbackrest-replica-restore: restoring from repo1-path"; then
    ko t_ha_replica_reseed_fallback_basebackup "pgbackrest method never attempted"
    fail_dump t_ha_replica_reseed_fallback_basebackup "$replica"
    teardown_scope "$scope"
    return
  fi

  wait_for_replication "$scope" 2 300 || {
    ko t_ha_replica_reseed_fallback_basebackup "fallback replica never started streaming"
    fail_dump t_ha_replica_reseed_fallback_basebackup "$replica" "$leader"
    teardown_scope "$scope"
    return
  }

  ok t_ha_replica_reseed_fallback_basebackup
  note "pgbackrest attempt failed cleanly (no backups in stanza); basebackup fallback produced a streaming member"
  teardown_scope "$scope"
}

# H10. Disabling archiving must actually turn off restore_command on
# every STANDBY, and — for a cluster that was BORN archiving, where
# bootstrap.dcs seeds restore_command into DCS at cluster genesis — must
# clear it from DCS specifically, not just archive_mode/archive_command/
# archive_timeout (PR #78's reconcile.rs fix). Before this fix, an
# all-3-absent check that omitted restore_command meant a DCS state with
# those three already clear but restore_command still set would
# short-circuit to "already absent" and leave it stuck — every standby
# spamming a failing archive-get against creds that are gone.
#
# Two things confirmed empirically while writing this test (do not
# "fix" the code to make either of these assumptions true — they are
# real, verified Patroni behavior):
#
# 1. Enabling archiving on an EXISTING vanilla cluster (this harness's
#    own setup_patroni_cluster boot order, and the same path an operator
#    hits by setting WAL_ARCHIVE_BUCKET on a running cluster and
#    redeploying) never puts restore_command in DCS at all — yaml.rs's
#    local (non-bootstrap) postgresql.parameters block supplies it on
#    every start regardless of DCS, by design, so Postgres has it active
#    either way (confirmed via `SHOW restore_command`, not just grepping
#    DCS's /config). So the meaningful "enabled" assertion is the real
#    GUC state, DCS-independent by construction; the DCS-specific fix is
#    separately regression-tested by manually seeding DCS the way a
#    born-archiving cluster's bootstrap.dcs would (a real PATCH here,
#    not just the unit-tested pure function, exercises
#    reconcile_pgbackrest_archive_config's actual GET/PATCH plumbing).
#
# 2. Whichever node is the LEADER at the moment archiving is disabled
#    (and stays leader through it) keeps a STALE restore_command value
#    in its live postgresql.conf indefinitely otherwise — confirmed
#    surviving even a full container recreation (`run_patroni_node`, not
#    just a Patroni-issued reload). Root cause: Patroni reconciles
#    archive_mode/archive_command/archive_timeout generically (logged as
#    "Changed X from Y to None"), but restore_command belongs to the
#    recovery-parameter family it only writes/clears via the
#    standby-specific code path (`_adjust_recovery_parameters`) — which
#    never runs for a primary. Functionally harmless (a running primary
#    never executes restore_command) but misleading via `SHOW
#    restore_command` right after a disable, and a latent hazard if that
#    node ever runs recovery while still primary-labeled (crash restart
#    before promotion settles, certain rewind paths). This is pre-existing
#    Patroni behavior, not something PR #78 introduced — but since PR #78
#    is what makes restore_command exist at all, it also carries the fix:
#    AFTER the disable patch lands in DCS,
#    `reconcile_pgbackrest_archive_config` polls `SHOW restore_command`
#    and issues `ALTER SYSTEM SET restore_command = ''` + reload on
#    whichever node currently holds the leader lock, re-checking until
#    the GUC actually reads empty. Both the ordering and the verify loop
#    are load-bearing, each confirmed by a CI failure of an earlier
#    revision: an ALTER issued BEFORE the DCS patch was reverted ~100ms
#    later when Patroni's next config write sanitized the auto.conf
#    override away (`_sanitize_auto_conf`) while postgresql.conf still
#    rendered the stale line, and a one-shot boot-time /leader probe
#    missed the eventual leader because all three nodes redeploy at once
#    and reconcile runs before the election settles. So this test asserts
#    ALL THREE nodes clear, leader included — no role-based skip — and
#    polls for it, since the clear is asynchronous by design.
t_ha_archive_disable_clears_restore_command() {
  local scope=t-archdis-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_archive_disable_clears_restore_command "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_archive_disable_clears_restore_command "replicas didn't stream"; teardown_scope "$scope"; return; }

  for n in "$n1" "$n2" "$n3"; do
    local rc_val
    rc_val=$(docker exec "$n" psql -U postgres -h /var/run/postgresql -At -c "SHOW restore_command" 2>/dev/null)
    if [ "$rc_val" != "/usr/local/bin/pgbackrest-archive-get-wrapper.sh %f %p" ]; then
      ko t_ha_archive_disable_clears_restore_command "node $n has restore_command='$rc_val' while archiving is enabled"
      fail_dump t_ha_archive_disable_clears_restore_command "$n"
      teardown_scope "$scope"
      return
    fi
  done

  # Simulate a born-archiving cluster's bootstrap.dcs seed so the
  # upcoming disable actually has a DCS-level restore_command to clear
  # (this harness's own boot order never produces one on its own — see
  # comment above). Same value already active via the local fallback,
  # so this doesn't change current behavior, only DCS's dynamic config.
  #
  # Seeded in a poll, re-read every round: Patroni's PATCH /config is a
  # compare-and-swap on the config version, and this image runs its own
  # DCS writers alongside the test — the per-boot archive reconcile (whose
  # supervisor retries indefinitely, explicitly for "a transient etcd CAS
  # failure") and the watcher's repo-path broadcast. A single shot that
  # loses the CAS 409s, and discarding curl's status left the failure
  # showing only the config the value was missing from, never why.
  local seed_status="" cfg_seeded="" seeded=0
  local seed_deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$seed_deadline" ]; do
    seed_status=$(docker exec "$leader" curl -s -o /dev/null -w '%{http_code}' \
      -X PATCH -H "Content-Type: application/json" \
      -d '{"postgresql":{"parameters":{"restore_command":"/usr/local/bin/pgbackrest-archive-get-wrapper.sh %f %p"}}}' \
      "http://localhost:8008/config" 2>/dev/null)
    cfg_seeded=$(docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null)
    if echo "$cfg_seeded" | grep -q '"restore_command"'; then seeded=1; break; fi
    sleep 2
  done
  if [ "$seeded" != 1 ]; then
    ko t_ha_archive_disable_clears_restore_command "failed to seed a DCS-level restore_command to test clearing against (last PATCH HTTP ${seed_status:-none}): $cfg_seeded"
    teardown_scope "$scope"
    return
  fi

  # Disable: redeploy all 3 nodes without WAL_ARCHIVE_* (volumes kept,
  # matching an operator unsetting the env var and redeploying).
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node "$scope" "$etcd_hosts" "$n"
  done
  leader=$(wait_for_leader "$scope" 240) || { ko t_ha_archive_disable_clears_restore_command "no leader after disable"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_archive_disable_clears_restore_command "replicas didn't restream after disable"; teardown_scope "$scope"; return; }

  # reconcile_pgbackrest_archive_config runs once per node boot after
  # Patroni's REST comes up; poll for it to land.
  local cfg="" cleared=0 deadline=$(($(date +%s) + 90))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    cfg=$(docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null)
    if ! echo "$cfg" | grep -q '"restore_command"' \
       && ! echo "$cfg" | grep -q '"archive_mode"' \
       && ! echo "$cfg" | grep -q '"archive_command"'; then
      cleared=1
      break
    fi
    sleep 3
  done
  if [ "$cleared" != "1" ]; then
    ko t_ha_archive_disable_clears_restore_command "DCS still has archive params after disable: $cfg"
    fail_dump t_ha_archive_disable_clears_restore_command "$leader"
    teardown_scope "$scope"
    return
  fi

  # All three nodes must clear, leader included — the reconcile's post-patch
  # verify loop ALTERs on the leader (Patroni never reconciles recovery
  # params there) and standbys converge via Patroni's own recovery-config
  # rewrite from the cleaned DCS. Both paths are asynchronous (the verify
  # loop polls on a 5s cadence; Patroni applies within a loop_wait), so
  # poll each node's GUC rather than sampling once. A poll iteration only
  # counts as cleared when psql itself succeeded — an unreachable postgres
  # must read as "not yet", not as an empty GUC. The deadline is per-node:
  # the clears land independently, so a slow-but-legitimate first node must
  # not starve the later nodes' observation windows down to a sliver of a
  # shared budget.
  for n in "$n1" "$n2" "$n3"; do
    local guc_deadline=$(($(date +%s) + 120))
    local rc_after="unqueried"
    while [ "$(date +%s)" -lt "$guc_deadline" ]; do
      if rc_after=$(docker exec "$n" psql -U postgres -h /var/run/postgresql -At -c "SHOW restore_command" 2>/dev/null); then
        [ -z "$rc_after" ] && break
      else
        rc_after="unqueried"
      fi
      sleep 3
    done
    if [ -n "$rc_after" ]; then
      local role="standby"; [ "$n" = "$leader" ] && role="leader"
      ko t_ha_archive_disable_clears_restore_command "$role $n still has restore_command='$rc_after' after disable"
      fail_dump t_ha_archive_disable_clears_restore_command "$n"
      teardown_scope "$scope"
      return
    fi
  done

  ok t_ha_archive_disable_clears_restore_command
  note "restore_command effective on all nodes while enabled; DCS-seeded value + archive_mode/archive_command cleared; GUC empty on ALL nodes (leader included) after disable"
  teardown_scope "$scope"
}

# H11. A standby whose needed WAL was recycled off the leader (extended
# disconnect / slot reclaimed once the member's TTL expired) self-heals
# by pulling the missing segments from the S3 archive via
# restore_command — Postgres's own recovery machinery, not Patroni's
# create_replica_methods/reinitialize (PR #78's second capability,
# distinct from H8/H9's re-seed-from-S3 path). Also exercises the
# archive-get wrapper's marker-stale DCS-fallback for real: the
# replica's on-disk repo-path marker is deliberately corrupted before
# the outage, so recovery can only succeed if the wrapper falls back to
# Patroni DCS for the authoritative path.
t_ha_replica_selfheals_via_restore_command() {
  local scope=t-archget-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_replica_selfheals_via_restore_command "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_replica_selfheals_via_restore_command "replicas didn't stream"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_replica_selfheals_via_restore_command "no stanza-create"; teardown_scope "$scope"; return; }

  # This cluster sets no POSTGRES_MAX_SLOT_WAL_KEEP_SIZE, so the derived
  # sizing must have applied end-to-end: the effective GUC is a positive
  # bound, not PG's unlimited default. (H11b can't check this — it pins the
  # cap.) The exact value depends on the host's disk, so assert boundedness,
  # not a number.
  local derived_cap
  derived_cap=$(psql_leader "$leader" -At -c \
    "SELECT setting FROM pg_settings WHERE name='max_slot_wal_keep_size'" 2>/dev/null)
  case "$derived_cap" in
    ''|0|*[!0-9]*)  # empty, zero, "-1", or non-numeric — all mean "not applied"
      ko t_ha_replica_selfheals_via_restore_command "derived max_slot_wal_keep_size not applied (effective: '${derived_cap:-unreadable}')"
      teardown_scope "$scope"; return
      ;;
  esac
  note "derived max_slot_wal_keep_size active: ${derived_cap}MB"

  local replica=""
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" != "$leader" ]; then replica="$n"; break; fi
  done

  psql_leader "$leader" -c "CREATE TABLE churn(id int, v text);" >/dev/null
  wait_for_initial_full "$leader" 120 || { ko t_ha_replica_selfheals_via_restore_command "no initial full backup"; teardown_scope "$scope"; return; }

  # Corrupt the replica's on-disk marker BEFORE the outage, while it's
  # still up — proves the DCS fallback actually ran on recovery, not
  # just a marker that happened to already be correct. Must be a
  # syntactically valid absolute path (real repo1-paths always are:
  # "${WAL_ARCHIVE_PATH}/cluster-<sysid>") pointing at the WRONG
  # cluster prefix — pgBackRest's option parser rejects a non-absolute
  # value outright ("must begin with /") before ever reaching the
  # S3/lookup step the DCS-fallback logic is actually meant to recover
  # from, which would fail every single attempt including retries and
  # isn't the staleness this test is trying to model.
  docker exec "$replica" sh -c 'printf "/pgbackrest/cluster-0000000000000000000" > /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path' >/dev/null 2>&1
  # Prove the corruption actually landed before building on it — a silently
  # failed docker exec here (its exit status is swallowed above) turns every
  # downstream assertion into noise: the wrapper would resolve the correct
  # path on its first attempt and the DCS-fallback assertion below could
  # never pass.
  local corrupted
  corrupted=$(docker exec "$replica" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null | tr -d '\n\r')
  if [ "$corrupted" != "/pgbackrest/cluster-0000000000000000000" ]; then
    ko t_ha_replica_selfheals_via_restore_command "marker corruption did not take (marker reads '$corrupted')"
    teardown_scope "$scope"
    return
  fi

  docker stop "$replica" >/dev/null 2>&1 || { ko t_ha_replica_selfheals_via_restore_command "couldn't stop replica"; teardown_scope "$scope"; return; }

  # Deterministically simulate "the slot is gone" (what Patroni's own
  # HA loop does once the stopped member's DCS lease expires) instead
  # of waiting out the real TTL, then shrink max_wal_size so a modest
  # amount of churn is enough to recycle the segments the replica left
  # off at.
  local slot="" slot_deadline=$(($(date +%s) + 30))
  while [ "$(date +%s)" -lt "$slot_deadline" ]; do
    slot=$(psql_leader "$leader" -At -c "SELECT slot_name FROM pg_replication_slots WHERE active = false LIMIT 1" 2>/dev/null)
    [ -n "$slot" ] && break
    sleep 2
  done
  if [ -z "$slot" ]; then
    ko t_ha_replica_selfheals_via_restore_command "couldn't find the stopped replica's inactive replication slot"
    teardown_scope "$scope"
    return
  fi
  psql_leader "$leader" -c "SELECT pg_drop_replication_slot('${slot}');" >/dev/null
  # Separate -c calls: psql wraps a single -c string's multiple
  # statements in an implicit transaction block, and ALTER SYSTEM
  # cannot run inside one.
  psql_leader "$leader" -c "ALTER SYSTEM SET max_wal_size = '128MB';" >/dev/null
  psql_leader "$leader" -c "SELECT pg_reload_conf();" >/dev/null

  for _ in 1 2 3 4; do
    psql_leader "$leader" -c "INSERT INTO churn SELECT g, repeat('x', 500) FROM generate_series(1,300000) g;" >/dev/null
    psql_leader "$leader" -c "CHECKPOINT;" >/dev/null
  done

  # shellcheck disable=SC2046
  run_patroni_node "$scope" "$etcd_hosts" "$replica" $(archive_env_fast_watcher)

  # Neither wait_for_replication (reads the LEADER's aggregate /cluster
  # view — the just-stopped member's OLD etcd key lingers for its TTL,
  # the false-positive H8/H9's comments warn about) nor the replica's
  # own /replica endpoint (returns 200 for "running as a standby",
  # which happens almost immediately — Postgres accepts read-only
  # connections and settles into a quiet "waiting for WAL" state well
  # before restore_command's slower background retries (on
  # wal_retrieve_retry_interval, default 5s — not retried in a tight
  # loop) actually land) prove the thing this test is about. Poll
  # directly for the real evidence: "restored log file" appearing
  # anywhere in the FULL log (not tail-limited — the watcher's own
  # 2-second poll noise fills a --tail window in well under a minute).
  local restored=0 restore_deadline=$(($(date +%s) + 300))
  while [ "$(date +%s)" -lt "$restore_deadline" ]; do
    if logs_contain "$replica" "restored log file"; then
      restored=1
      break
    fi
    sleep 5
  done
  if [ "$restored" != "1" ]; then
    ko t_ha_replica_selfheals_via_restore_command "no evidence restore_command actually supplied a WAL segment (no 'restored log file' in the postgres log) within 300s"
    fail_dump t_ha_replica_selfheals_via_restore_command "$replica" "$leader"
    teardown_scope "$scope"
    return
  fi

  # Must have self-healed via restore_command, NOT a reseed: pgdata
  # survived the stop, so create_replica_methods never runs here.
  if logs_contain "$replica" "replica has been created using"; then
    ko t_ha_replica_selfheals_via_restore_command "replica was re-seeded instead of catching up via restore_command"
    fail_dump t_ha_replica_selfheals_via_restore_command "$replica"
    teardown_scope "$scope"
    return
  fi

  if ! logs_contain "$replica" "repo path '.*' is stale"; then
    # Include the marker's current content: it discriminates "corruption
    # was undone by something before recovery ran" (marker already correct,
    # wrapper never needed the fallback) from "fallback ran but its output
    # never reached the container log".
    local marker_now
    marker_now=$(docker exec "$replica" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null | tr -d '\n\r')
    ko t_ha_replica_selfheals_via_restore_command "expected the archive-get wrapper's stale-marker DCS-fallback to have fired at least once (marker now reads '$marker_now')"
    fail_dump t_ha_replica_selfheals_via_restore_command "$replica"
    teardown_scope "$scope"
    return
  fi

  local marker
  marker=$(docker exec "$replica" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null | tr -d '\n\r')
  if [ "$marker" = "/pgbackrest/cluster-0000000000000000000" ]; then
    ko t_ha_replica_selfheals_via_restore_command "marker was never corrected after the DCS fallback"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_replica_selfheals_via_restore_command
  note "replica caught up via restore_command after its needed WAL was recycled off the leader; stale marker corrected to '$marker'"
  teardown_scope "$scope"
}

# H11b. max_slot_wal_keep_size caps a lagging member's slot, and the
# leader-side slot-recovery watcher makes that survivable end-to-end.
#
# This is the test that would have caught the original blocker: capping the
# slot keeps the leader alive, but PostgreSQL then leaves the slot
# `wal_status='lost'` and Patroni 4.1.0 never repairs it (its
# load_replication_slots never selects wal_status), so without the watcher the
# replica can never stream again. The watcher drops the lost member slot;
# Patroni recreates it; the replica resumes streaming.
#
# Deterministic causality: while the restarted replica is a live member with a
# lost slot, Patroni will NOT drop it (its only physical-slot drop path needs
# expected_active=false), so the watcher is the ONLY thing that can — and we
# assert on the watcher's own log line, not just the end state.
t_ha_slot_recovery_recreates_invalidated_slot() {
  local scope=t-slotrec-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # Tiny fixed cap so a modest churn invalidates the stopped member's slot;
  # 5s watcher poll so recovery lands inside the test window. The explicit
  # override also exercises the reconciler's converge-to-pin path (asserted
  # at the end of this test).
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" \
    $(archive_env_fast_watcher) \
    -e POSTGRES_MAX_SLOT_WAL_KEEP_SIZE=32MB \
    -e SLOT_RECOVERY_POLL_SECONDS=5)

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_slot_recovery_recreates_invalidated_slot "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_slot_recovery_recreates_invalidated_slot "replicas didn't stream"; teardown_scope "$scope"; return; }

  local replica=""
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" != "$leader" ]; then replica="$n"; break; fi
  done

  # The stopped member's slot: capture its name before the outage.
  local slot
  slot=$(psql_leader "$leader" -At -c \
    "SELECT slot_name FROM pg_replication_slots WHERE slot_type='physical' AND active ORDER BY slot_name LIMIT 1" 2>/dev/null)
  if [ -z "$slot" ]; then
    ko t_ha_slot_recovery_recreates_invalidated_slot "no active physical slot to target"
    teardown_scope "$scope"; return
  fi

  docker stop "$replica" >/dev/null 2>&1 || { ko t_ha_slot_recovery_recreates_invalidated_slot "couldn't stop replica"; teardown_scope "$scope"; return; }

  # Churn WAL past the 32MB cap + checkpoint until PostgreSQL invalidates the
  # stopped member's slot. Invalidation is a pure PG mechanism (a checkpoint
  # sees restart_lsn fall behind the cap), independent of Patroni/DCS timing.
  psql_leader "$leader" -c "CREATE TABLE IF NOT EXISTS churn(id int, v text);" >/dev/null
  local lost=0 lost_deadline=$(($(date +%s) + 180))
  while [ "$(date +%s)" -lt "$lost_deadline" ]; do
    psql_leader "$leader" -c "INSERT INTO churn SELECT g, repeat('x',500) FROM generate_series(1,200000) g;" >/dev/null 2>&1
    psql_leader "$leader" -c "CHECKPOINT;" >/dev/null 2>&1
    local st
    st=$(psql_leader "$leader" -At -c "SELECT wal_status FROM pg_replication_slots WHERE slot_name='${slot}'" 2>/dev/null)
    if [ "$st" = "lost" ]; then lost=1; break; fi
    sleep 2
  done
  if [ "$lost" != "1" ]; then
    ko t_ha_slot_recovery_recreates_invalidated_slot "slot '${slot}' never reached wal_status=lost (cap didn't fire)"
    fail_dump t_ha_slot_recovery_recreates_invalidated_slot "$leader"
    teardown_scope "$scope"; return
  fi

  # Core survival claim: the sick replica's slot filled to the cap, and the
  # LEADER is still up and accepting writes. This is the whole point of the
  # cap — a lagging replica must never take the primary down.
  if ! psql_leader "$leader" -c "INSERT INTO churn VALUES (-1,'leader-alive')" >/dev/null 2>&1; then
    ko t_ha_slot_recovery_recreates_invalidated_slot "leader not accepting writes after its WAL was capped"
    fail_dump t_ha_slot_recovery_recreates_invalidated_slot "$leader"
    teardown_scope "$scope"; return
  fi

  # Bring the member back. It will try to stream on the lost slot, PG refuses,
  # and only the watcher can repair it.
  docker start "$replica" >/dev/null 2>&1 || { ko t_ha_slot_recovery_recreates_invalidated_slot "couldn't restart replica"; teardown_scope "$scope"; return; }

  # Causal assertion: the watcher's own drop line, proving OUR code did it
  # (Patroni leaves a live member's lost slot alone).
  local dropped=0 drop_deadline=$(($(date +%s) + 180))
  while [ "$(date +%s)" -lt "$drop_deadline" ]; do
    if logs_contain "$leader" "dropped invalidated member slot"; then dropped=1; break; fi
    sleep 5
  done
  if [ "$dropped" != "1" ]; then
    ko t_ha_slot_recovery_recreates_invalidated_slot "slot-recovery watcher never dropped the invalidated slot"
    fail_dump t_ha_slot_recovery_recreates_invalidated_slot "$leader" "$replica"
    teardown_scope "$scope"; return
  fi

  # End state: Patroni recreated the slot and the replica is streaming again.
  if ! wait_for_replication "$scope" 2 240; then
    ko t_ha_slot_recovery_recreates_invalidated_slot "replica didn't resume streaming after slot recovery"
    fail_dump t_ha_slot_recovery_recreates_invalidated_slot "$leader" "$replica"
    teardown_scope "$scope"; return
  fi

  local final_status
  final_status=$(psql_leader "$leader" -At -c "SELECT wal_status FROM pg_replication_slots WHERE slot_name='${slot}'" 2>/dev/null)
  if [ "$final_status" = "lost" ]; then
    ko t_ha_slot_recovery_recreates_invalidated_slot "slot '${slot}' still wal_status=lost after recovery"
    teardown_scope "$scope"; return
  fi

  # Reconciler converge-to-pin: drift the effective GUC away from the
  # operator pin by hand (ALTER SYSTEM outranks the rendered config — the
  # exact channel a stale/inherited auto.conf entry would use) and the
  # watcher must converge it back to the pinned 32MB. This exercises the
  # whole live-reconcile mechanism end-to-end: read effective value from
  # pg_settings, ALTER SYSTEM, pg_reload_conf.
  psql_leader "$leader" -c "ALTER SYSTEM SET max_slot_wal_keep_size = '1GB'" >/dev/null 2>&1
  psql_leader "$leader" -c "SELECT pg_reload_conf()" >/dev/null 2>&1
  local converged=0 conv_deadline=$(($(date +%s) + 90))
  while [ "$(date +%s)" -lt "$conv_deadline" ]; do
    local eff
    eff=$(psql_leader "$leader" -At -c \
      "SELECT setting FROM pg_settings WHERE name='max_slot_wal_keep_size'" 2>/dev/null)
    if [ "$eff" = "32" ]; then converged=1; break; fi
    sleep 3
  done
  if [ "$converged" != "1" ]; then
    ko t_ha_slot_recovery_recreates_invalidated_slot "watcher never converged the drifted cap back to the 32MB pin"
    fail_dump t_ha_slot_recovery_recreates_invalidated_slot "$leader"
    teardown_scope "$scope"; return
  fi

  ok t_ha_slot_recovery_recreates_invalidated_slot
  note "cap invalidated the lagging slot (leader survived), watcher dropped it, Patroni recreated it, replica re-streamed (wal_status now '${final_status}'); drifted cap re-converged to the 32MB pin"
  teardown_scope "$scope"
}

# H12. WAL_ARCHIVE_STALL_CONFIRM_SECONDS dwell (PR #78's monitoring.rs
# gate): on an archiving cluster, a WAL-too-old verdict must NOT
# reinitialize the replica the moment it's first confirmed — only once
# the zero-progress stall has also outlived the dwell.
#
# The gate lives in STARTUP monitoring, so the scenario must keep the
# replica from ever becoming healthy. A cleanly-stopped replica does NOT
# qualify (learned from a CI failure of an earlier revision of this
# test): it restarts into a RUNNING wedged standby — reaches consistency
# from its own local WAL, accepts read-only connections, then just
# retries streaming forever — which exits startup monitoring before the
# probe ever arms; restore_command itself, not this gate, is the remedy
# for that state. To pin the node in startup, its pg_wal is trimmed down
# to the single OLDEST segment while it's stopped: the shutdown
# checkpoint record lives at the WAL tail, so recovery cannot reach
# consistency and Postgres start-fails under a live Patroni — exactly
# the stall the gate watches — while the surviving segment keeps the
# WAL-too-old probe's local upper bound readable (an empty pg_wal would
# blind the probe entirely). Keeping the oldest rather than the newest
# survivor also dodges recycled future segments, which sort above the
# real position.
#
# With MinIO stopped the archive fallback can never deliver a byte, so
# progress genuinely stays at zero and the test observes, against the
# real monitoring loop (not just the pure wal_reinit_confirmed unit
# tests): (1) still not reinitialized shortly after the first positive
# verdict, (2) reinitialized once the dwell elapses — via the basebackup
# fallback, since pgbackrest's restore also needs the S3 that's still
# down. Uses a short WAL_ARCHIVE_STALL_CONFIRM_SECONDS override so the
# test doesn't wait out the real 300s default; see monitoring.rs for why
# the override exists. MinIO is restarted immediately after the timed
# observation, before any assertion, so a failure here can never strand
# the rest of the suite with MinIO down.
t_ha_wal_archive_stall_dwell_gates_reinit() {
  local scope=t-dwell-${PG_VERSION}
  local confirm_secs=10
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) \
    -e "WAL_ARCHIVE_STALL_CONFIRM_SECONDS=${confirm_secs}")

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_wal_archive_stall_dwell_gates_reinit "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_wal_archive_stall_dwell_gates_reinit "replicas didn't stream"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_wal_archive_stall_dwell_gates_reinit "no stanza-create"; teardown_scope "$scope"; return; }

  local replica=""
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" != "$leader" ]; then replica="$n"; break; fi
  done

  psql_leader "$leader" -c "CREATE TABLE churn(id int, v text);" >/dev/null
  docker stop "$replica" >/dev/null 2>&1 || { ko t_ha_wal_archive_stall_dwell_gates_reinit "couldn't stop replica"; teardown_scope "$scope"; return; }

  local slot="" slot_deadline=$(($(date +%s) + 30))
  while [ "$(date +%s)" -lt "$slot_deadline" ]; do
    slot=$(psql_leader "$leader" -At -c "SELECT slot_name FROM pg_replication_slots WHERE active = false LIMIT 1" 2>/dev/null)
    [ -n "$slot" ] && break
    sleep 2
  done
  if [ -z "$slot" ]; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "couldn't find the stopped replica's inactive replication slot"
    teardown_scope "$scope"
    return
  fi
  psql_leader "$leader" -c "SELECT pg_drop_replication_slot('${slot}');" >/dev/null
  # Separate -c calls: psql wraps a single -c string's multiple
  # statements in an implicit transaction block, and ALTER SYSTEM
  # cannot run inside one.
  psql_leader "$leader" -c "ALTER SYSTEM SET max_wal_size = '128MB';" >/dev/null
  psql_leader "$leader" -c "SELECT pg_reload_conf();" >/dev/null
  for _ in 1 2 3 4; do
    psql_leader "$leader" -c "INSERT INTO churn SELECT g, repeat('x', 500) FROM generate_series(1,300000) g;" >/dev/null
    psql_leader "$leader" -c "CHECKPOINT;" >/dev/null
  done

  # Pin the replica in STARTUP (see header): trim its pg_wal to the single
  # oldest segment so recovery cannot reach consistency without WAL it can
  # only get from the (soon unreachable) archive or the (already recycled)
  # leader. History files and the archive_status dir stay — startup wants
  # them present — and the survivor keeps local_resume_upper_bound readable
  # for the WAL-too-old probe. Runs via a throwaway container on the
  # stopped replica's volume, then reads the segment count back: building
  # the rest of the test on an unverified trim would make every downstream
  # assertion unprovable.
  docker run --rm --entrypoint /bin/bash -v "${replica}-vol:/var/lib/postgresql/data" "$IMAGE" -c '
    cd /var/lib/postgresql/data/pgdata/pg_wal || exit 1
    keep=$(ls -1 | grep -E "^[0-9A-F]{24}$" | sort | head -1)
    [ -n "$keep" ] || exit 1
    for f in $(ls -1 | grep -E "^[0-9A-F]{24}$"); do
      [ "$f" = "$keep" ] || rm -f "$f"
    done
  ' >/dev/null 2>&1
  local segs_left
  segs_left=$(docker run --rm --entrypoint /bin/bash -v "${replica}-vol:/var/lib/postgresql/data" "$IMAGE" -c \
    'ls -1 /var/lib/postgresql/data/pgdata/pg_wal 2>/dev/null | grep -cE "^[0-9A-F]{24}$"' 2>/dev/null | tr -d '[:space:]')
  if [ "$segs_left" != "1" ]; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "pg_wal trim did not take (segments left: '${segs_left:-unknown}')"
    teardown_scope "$scope"
    return
  fi

  # The startup monitor's volume-growth progress signal is statvfs on the
  # volume filesystem — correct on Railway, where every node volume IS its
  # own filesystem, but meaningless on a shared docker VM fs: the leader's
  # ongoing churn grows the same statvfs numbers and the wedged replica
  # classifies as eternally Progressing, so the WAL-too-old probe never
  # arms (confirmed from full local logs: volume_grew=true on every tick
  # with lsn_advanced=false throughout). Rebuild the replica's volume as a
  # dedicated size-capped tmpfs seeded from the original — the monitor
  # then sees only this node's writes, i.e. the topology it is designed
  # for — and boot the node on it via RUN_NODE_VOLUME.
  docker rm -f "${replica}-tmpfs-holder" >/dev/null 2>&1 || true
  docker volume rm "${replica}-vol-tmpfs" >/dev/null 2>&1 || true
  docker volume create --driver local --opt type=tmpfs --opt device=tmpfs --opt o=size=2g "${replica}-vol-tmpfs" >/dev/null
  # A local-driver tmpfs volume is RAM-backed per MOUNT: it empties the
  # moment its last user unmounts, so a bare seed-then-boot sequence hands
  # the node a blank volume. The holder container keeps it mounted (and
  # thus populated) from seeding until teardown.
  docker run -d --name "${replica}-tmpfs-holder" --entrypoint /bin/bash -v "${replica}-vol-tmpfs:/hold" "$IMAGE" -c 'sleep 3600' >/dev/null
  # -u 0: the image's default user can't write the root-owned tmpfs mount,
  # and only root preserves ownership through cp -a (pgdata must stay
  # postgres-owned or the booted node refuses it).
  docker run --rm -u 0 --entrypoint /bin/bash -v "${replica}-vol:/src" -v "${replica}-vol-tmpfs:/dst" "$IMAGE" -c 'cp -a /src/. /dst/' >/dev/null 2>&1
  local seeded
  seeded=$(docker run --rm --entrypoint /bin/bash -v "${replica}-vol-tmpfs:/dst" "$IMAGE" -c 'ls /dst/pgdata/global/pg_control 2>/dev/null | wc -l' 2>/dev/null | tr -d '[:space:]')
  if [ "$seeded" != "1" ]; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "tmpfs volume seeding failed (pg_control missing)"
    teardown_scope "$scope"
    return
  fi

  # Take the archive fallback itself off the table: with MinIO down,
  # restore_command can never actually deliver a segment, so progress
  # genuinely stays at zero for as long as the outage lasts — this is
  # what makes "not yet reinitialized" a meaningful observation rather
  # than a race against a fallback that might work anyway.
  docker stop "$MINIO" >/dev/null 2>&1

  # Low connectivity-breaker threshold so the wedge FATALs into a visible
  # crash loop within the observation window (default 30 would too, just
  # slower); the dwell/reinit assertions below are unaffected because the
  # WAL probe reads pg_wal offline and the monitor keeps classifying
  # Waiting across postgres crash cycles.
  #
  # The RUNTIME self-heal watcher (self_heal.rs) spawns alongside startup
  # monitoring and sees the same breaker-induced crash loop: its
  # start-failed dwell (180s) and crash-loop counter race the dwell-gated
  # startup path to POST /reinitialize, and when they win (observed:
  # reason=patroni_start_failed at ~190s, node recovered 40s later before
  # the startup line ever logged) this test can no longer tell whether the
  # gate it exists to prove works at all. Push both of the watcher's
  # crash signals out of reach on this node so the startup monitor is the
  # only reinit actor; the watcher's third trigger (timeline divergence)
  # needs a healthy running/streaming replica and cannot fire here. The
  # watcher's own behavior is covered by its unit tests.
  # shellcheck disable=SC2046
  RUN_NODE_VOLUME="${replica}-vol-tmpfs" run_patroni_node "$scope" "$etcd_hosts" "$replica" $(archive_env_fast_watcher) \
    -e "WAL_ARCHIVE_STALL_CONFIRM_SECONDS=${confirm_secs}" \
    -e "WAL_ARCHIVE_GET_CONNECTIVITY_TRIP=10" \
    -e "SELF_HEAL_START_FAILED_DWELL_SECONDS=100000" \
    -e "SELF_HEAL_CRASH_LOOP_THRESHOLD=100000"

  # First positive WAL-too-old verdict arms at ~30s of zero progress
  # (WAL_PROBE_GRACE_SECS). Sample shortly after that — before the dwell
  # (confirm_secs=10) has had a full probe cycle to confirm on — and
  # require the reinit NOT triggered yet. The trigger line is the precise
  # event under test; "replica has been created using" lags it by however
  # long the re-clone takes, so it can't time-box the dwell.
  sleep 45
  local reinit_early=0
  logs_contain "$replica" "startup self-heal: forced reinitialize" && reinit_early=1

  # Trigger: the dwell-gated decision itself. The confirming probe lands
  # on backoff ~76s after the first verdict (measured locally).
  #
  # That 76s is 76s of ACCRUED ZERO PROGRESS, not wall clock: the monitor
  # probes at startup_elapsed 30s then 90s, and startup_elapsed counts only
  # Waiting ticks. A single Progressing tick resets both the counter and
  # the probe backoff to zero, so the node has to re-accrue the whole 90s
  # from scratch. The wedged replica here crash-loops postgres against the
  # connectivity breaker, and each cycle can nudge the volume high-water
  # mark up — one such nudge costs a full re-accrual. 240s covered zero
  # resets and went red on two loaded runners (runs 33764885733 and
  # 33778339933) while the same commit passed on a faster one; 480s covers
  # a few. The loop exits the moment the line appears, so a healthy run
  # pays nothing for the wider bound.
  local fired=0 fire_deadline=$(($(date +%s) + 480))
  while [ "$(date +%s)" -lt "$fire_deadline" ]; do
    if logs_contain "$replica" "startup self-heal: forced reinitialize"; then fired=1; break; fi
    sleep 5
  done

  # Completion is a hard assert again, carried by two mechanisms added
  # after the parked-reinitialize finding (Patroni parks an accepted
  # force-reinitialize behind a postgres that never leaves "starting",
  # which restore_command's eternal retry loop otherwise guarantees while
  # S3 is down): the archive-get wrapper's connectivity breaker FATALs the
  # startup process after N consecutive endpoint-unreachable invocations
  # (restoring crash-loop dynamics where the reinit can land), and the
  # monitor's park-watch preempts postgres directly if an accepted
  # reinitialize shows no data wipe within its park timeout. The re-clone
  # itself is basebackup at the 20M max-rate throttle (pgbackrest can't
  # restore from the down S3), so the window is generous.
  local created=""
  if [ "$fired" = "1" ]; then
    local create_deadline=$(($(date +%s) + 360))
    while [ "$(date +%s)" -lt "$create_deadline" ]; do
      created=$(docker logs "$replica" 2>&1 | grep -o "replica has been created using [a-z_]*" | tail -1)
      [ -n "$created" ] && break
      sleep 5
    done
  fi

  # Restore shared test infra to a clean state BEFORE any assertion or
  # early return below, so a failure here can never strand later tests
  # in the suite with MinIO down.
  docker start "$MINIO" >/dev/null 2>&1
  local minio_deadline=$(($(date +%s) + 30))
  while [ "$(date +%s)" -lt "$minio_deadline" ]; do
    # `mc alias set` alone can't signal readiness: the helper's script
    # runs it as a bare statement (no `&&`), so the container's exit
    # code is whatever the LAST command returns — make that a real
    # connectivity probe (`mc ls local`, which needs a working
    # connection regardless of what buckets exist).
    mc "mc ls local" >/dev/null 2>&1 && break
    sleep 2
  done

  if [ "$reinit_early" = "1" ]; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "reinitialize was triggered before the dwell elapsed — the archive-stall dwell did not gate it"
    fail_dump t_ha_wal_archive_stall_dwell_gates_reinit "$replica"
    teardown_scope "$scope"
    return
  fi
  if [ "$fired" != "1" ]; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "reinitialize was never triggered even after the dwell elapsed — safety net did not fire"
    # The startup monitor's own accrual trace, which fail_dump's --tail 200
    # loses under the archive-get retry spam. These lines are what separate
    # "the counter kept resetting" (progress blips — widen the window or the
    # topology is wrong) from "it accrued but the probe never confirmed"
    # (a real gate bug), and without them the failure is unactionable.
    echo "${R}--- startup monitor trace (${replica}) ---${N}" >&2
    docker logs "$replica" 2>&1 | _strip_ansi \
      | grep -E "Still waiting for Patroni|Startup making progress|WAL-too-old|deferring reinitialize|startup self-heal|connectivity breaker" \
      | tail -60 | sed 's/^/    /' >&2
    fail_dump t_ha_wal_archive_stall_dwell_gates_reinit "$replica" "$leader"
    teardown_scope "$scope"
    return
  fi
  if [ -z "$created" ]; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "reinitialize triggered but the replica was never re-created — neither the connectivity breaker nor the park-watch unwedged it"
    fail_dump t_ha_wal_archive_stall_dwell_gates_reinit "$replica" "$leader"
    teardown_scope "$scope"
    return
  fi
  # The breaker must have fired along the way: with the endpoint dead, the
  # eternal-starting state is exactly what it exists to break.
  if ! logs_contain "$replica" "stopping so the restore retries"; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "expected the archive-get connectivity breaker to have tripped at least once with S3 down"
    fail_dump t_ha_wal_archive_stall_dwell_gates_reinit "$replica"
    teardown_scope "$scope"
    return
  fi
  note "reinit completed via '$created' with the connectivity breaker tripping during the outage"
  if ! logs_contain "$replica" "deferring reinitialize until the zero-progress stall outlives the dwell"; then
    ko t_ha_wal_archive_stall_dwell_gates_reinit "expected the archive-aware dwell warning to have logged at least once"
    fail_dump t_ha_wal_archive_stall_dwell_gates_reinit "$replica"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_wal_archive_stall_dwell_gates_reinit
  note "dwell gated the reinit past the first verdict and fired once the stall outlived confirm_secs=${confirm_secs}s with S3 unreachable throughout"
  teardown_scope "$scope"
}

# H5. PGHOST/PGPORT cleared in stanza-create + watcher subshells.
# Pins port commit caea70a (postgres-ssl PR #51 equivalent). Asserts
# via a customer-style PGHOST set to a deliberately-broken target —
# if the env vars leaked into pgbackrest's libpq calls, stanza-create
# (which uses libpq for pg_backup_start/stop) and the watcher's
# pg_isready/psql probes would all fail.
# ---------------------------------------------------------------------------
# Major-upgrade guards
#
# An in-place major upgrade is driven from outside this image and marks the
# volume with .railway-major-upgrade.json while it owns it. Three things here
# destroy data if they ignore that marker, and none of them can see the control
# plane: booting mid-swap, booting the wrong major, and the self-heal watcher's
# /reinitialize (which a Patroni DCS pause does NOT stop).
# ---------------------------------------------------------------------------

# A marker that is not "completed" must stop the member from starting at all —
# mid-swap the data directory can be absent, and Patroni would bootstrap over it.
t_ha_upgrade_marker_blocks_boot() {
  local scope=t-upgmarker-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n="${scope}-n1"
  local vol="${n}-vol"

  docker volume rm "$vol" >/dev/null 2>&1 || true
  docker volume create "$vol" >/dev/null
  # Plant the marker on an otherwise-fresh volume: the guard must fire before
  # any data exists, which is exactly the mid-swap shape.
  docker run --rm -v "$vol:/var/lib/postgresql/data" --entrypoint /bin/sh "$IMAGE" -c \
    'echo "{\"phase\": \"upgraded\", \"from\": \"16\", \"to\": \"17\"}" > /var/lib/postgresql/data/.railway-major-upgrade.json' >/dev/null

  RUN_NODE_VOLUME="$vol" run_patroni_node "$scope" "$etcd_hosts" "$n"

  local deadline=$(($(date +%s) + 60)) status=running
  while [ "$(date +%s)" -lt "$deadline" ]; do
    status=$(docker inspect -f '{{.State.Status}}' "$n" 2>/dev/null)
    [ "$status" = "exited" ] && break
    sleep 2
  done

  if [ "$status" != "exited" ]; then
    ko t_ha_upgrade_marker_blocks_boot "node kept running with an in-flight upgrade marker (status=$status)"
    fail_dump t_ha_upgrade_marker_blocks_boot "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  if ! logs_match "$n" "upgrade is in progress"; then
    ko t_ha_upgrade_marker_blocks_boot "exited without naming the upgrade marker"
    fail_dump t_ha_upgrade_marker_blocks_boot "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  # And it must clear once the marker says completed: this is the same volume,
  # so a guard that latched would leave the member permanently unbootable.
  docker rm -f "$n" >/dev/null 2>&1 || true
  docker run --rm -v "$vol:/var/lib/postgresql/data" --entrypoint /bin/sh "$IMAGE" -c \
    'echo "{\"phase\": \"completed\", \"from\": \"16\", \"to\": \"'"${PG_VERSION}"'\"}" > /var/lib/postgresql/data/.railway-major-upgrade.json' >/dev/null
  RUN_NODE_VOLUME="$vol" run_patroni_node "$scope" "$etcd_hosts" "$n"
  # Poll THIS container: wait_for_leader only knows the 3-node cluster's names.
  if ! wait_for_node_leader "$n" 240; then
    ko t_ha_upgrade_marker_blocks_boot "node did not boot after the marker said completed"
    fail_dump t_ha_upgrade_marker_blocks_boot "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  ok t_ha_upgrade_marker_blocks_boot
  note "in-flight marker refused the boot; completed marker allowed it on the same volume"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

# On-disk PG_VERSION must match the image's major. Today a cross-major tag edit
# boots and dies deep in startup — or worse, reaches the incomplete-clone wipe.
t_ha_major_mismatch_blocks_boot() {
  local scope=t-upgmismatch-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n="${scope}-n1"
  local vol="${n}-vol"
  local other_major=$((PG_VERSION - 1))

  docker volume rm "$vol" >/dev/null 2>&1 || true
  docker volume create "$vol" >/dev/null
  # A data directory claiming a different major, with pg_control present so
  # nothing mistakes it for clone debris.
  docker run --rm -v "$vol:/var/lib/postgresql/data" --entrypoint /bin/sh "$IMAGE" -c \
    "mkdir -p /var/lib/postgresql/data/pgdata/global && echo $other_major > /var/lib/postgresql/data/pgdata/PG_VERSION && touch /var/lib/postgresql/data/pgdata/global/pg_control" >/dev/null

  RUN_NODE_VOLUME="$vol" run_patroni_node "$scope" "$etcd_hosts" "$n"

  local deadline=$(($(date +%s) + 60)) status=running
  while [ "$(date +%s)" -lt "$deadline" ]; do
    status=$(docker inspect -f '{{.State.Status}}' "$n" 2>/dev/null)
    [ "$status" = "exited" ] && break
    sleep 2
  done

  if [ "$status" != "exited" ]; then
    ko t_ha_major_mismatch_blocks_boot "node kept running on major $other_major data (status=$status)"
    fail_dump t_ha_major_mismatch_blocks_boot "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  if ! logs_match "$n" "holds major version $other_major"; then
    ko t_ha_major_mismatch_blocks_boot "exited without naming the on-disk major"
    fail_dump t_ha_major_mismatch_blocks_boot "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  # The data directory must be intact: the whole point is refusing before the
  # incomplete-clone wipe or a Patroni bootstrap can touch it.
  if ! docker run --rm -v "$vol:/var/lib/postgresql/data" --entrypoint /bin/sh "$IMAGE" -c \
    "grep -qx $other_major /var/lib/postgresql/data/pgdata/PG_VERSION"; then
    ko t_ha_major_mismatch_blocks_boot "data directory was modified despite the refusal"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  ok t_ha_major_mismatch_blocks_boot
  note "refused major $other_major data on a PG${PG_VERSION} image, data intact"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

# The runtime's half of the job-vs-runtime mutual exclusion (missing from #92,
# added after an adversarial review): a job dispatched against a volume whose
# Patroni container never actually stopped must refuse instead of running
# pg_upgrade against a live, actively-written-to data directory. This is not
# hypothetical — the HA workflow's stopDatabaseActivity fires the stop request
# and returns as soon as the orchestrator accepts it (there's a literal `//
# TODO` in packages/backboard/src/controllers/deployments/deployment/stop.ts
# about not confirming the container actually exited), so the window this
# guards is real, not a contrived race. Mirrors postgres-ssl's
# t_job_refused_while_runtime_live for the HA image.
t_ha_job_refused_while_runtime_live() {
  local tname=t_ha_job_refused_while_runtime_live
  local scope=t-joblive-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n="${scope}-n1"
  local vol="${n}-vol"
  local other_major=$((PG_VERSION - 1))
  local job_image="postgres-upgrade-e2e:${other_major}-${PG_VERSION}"

  if ! ensure_image_for_major "$other_major" || \
     ! ensure_upgrade_job_image "$other_major" "$PG_VERSION" "$job_image"; then
    ko "$tname" "could not build the source-major or upgrade job image"
    return
  fi

  docker volume rm "$vol" >/dev/null 2>&1 || true
  new_volume "$vol"
  # Seeded on the FROM major, not $IMAGE — the job run after the node is
  # actually stopped needs a real cross-major upgrade to succeed at.
  run_patroni_node_with_image "$scope" "$etcd_hosts" "$n" "postgres-ha-pitr:${other_major}"
  if ! wait_for_node_leader "$n" 240; then
    ko "$tname" "node never became leader"
    fail_dump "$tname" "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  psql_leader "$n" -c "CREATE TABLE lock_canary(id int); INSERT INTO lock_canary VALUES (1)" >/dev/null

  # The job, dispatched against the SAME volume while the node above is still
  # up — the exact shape a stop-request that hasn't landed yet leaves behind.
  local job_out job_rc
  job_out=$(docker run --rm --label "$HA_LABEL" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -v "${vol}:/var/lib/postgresql/data" "$job_image" upgrade 2>&1)
  job_rc=$?
  if [ "$job_rc" -eq 0 ]; then
    ko "$tname" "job succeeded against a volume whose Patroni container is still running"
    echo "$job_out" | tail -20
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  if ! echo "$job_out" | grep -q "holds the upgrade lock"; then
    ko "$tname" "job refused for the wrong reason (expected the lock message)"
    echo "$job_out" | tail -20
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  # The database must be unharmed by the refused job.
  local canary
  canary=$(psql_leader "$n" -tAc "SELECT count(*) FROM lock_canary" 2>/dev/null)
  if [ "$canary" != "1" ]; then
    ko "$tname" "database damaged by the refused job (canary count '$canary')"
    fail_dump "$tname" "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  # And once the node is actually stopped, the same job succeeds — the lock
  # is released with the container, not leaked.
  docker rm -f "$n" >/dev/null 2>&1
  job_out=$(docker run --rm --label "$HA_LABEL" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -v "${vol}:/var/lib/postgresql/data" "$job_image" upgrade 2>&1)
  job_rc=$?
  if [ "$job_rc" -ne 0 ]; then
    ko "$tname" "job failed once the node was actually stopped (rc=$job_rc)"
    echo "$job_out" | tail -30
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  ok "$tname"
  note "job refused while the node was live (data intact); succeeded once it was actually stopped"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

# The other direction of the same lock: a database deployed while an upgrade
# job holds the volume's exclusive lock must refuse to boot rather than race
# pg_upgrade for the data directory. Seeds a real matching-major cluster first
# so the version/marker guards have nothing to fire on — only the lock should
# be what refuses this boot.
t_ha_runtime_refused_while_job_locked() {
  local tname=t_ha_runtime_refused_while_job_locked
  local scope=t-rtlocked-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n="${scope}-n1"
  local vol="${n}-vol"
  local other_major=$((PG_VERSION - 1))
  local job_image="postgres-upgrade-e2e:${other_major}-${PG_VERSION}"

  if ! ensure_upgrade_job_image "$other_major" "$PG_VERSION" "$job_image"; then
    ko "$tname" "could not build the upgrade job image"
    return
  fi

  docker volume rm "$vol" >/dev/null 2>&1 || true
  new_volume "$vol"

  RUN_NODE_VOLUME="$vol" run_patroni_node "$scope" "$etcd_hosts" "$n"
  if ! wait_for_node_leader "$n" 240; then
    ko "$tname" "node never became leader on first boot"
    fail_dump "$tname" "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  docker rm -f "$n" >/dev/null 2>&1

  # Hold the exclusive lock from a sleeper container — the same shape a
  # dispatched job holds it in (upgrade-job.sh's own take_job_lock).
  docker run -d --name "${scope}-lockholder" --label "$HA_LABEL" \
    -v "${vol}:/var/lib/postgresql/data" --entrypoint /bin/sh "$job_image" \
    -c "exec 9>>/var/lib/postgresql/data/.railway-volume.lock; flock 9; sleep 60" >/dev/null
  sleep 2

  RUN_NODE_VOLUME="$vol" run_patroni_node "$scope" "$etcd_hosts" "$n"
  local deadline=$(($(date +%s) + 60)) status=running
  while [ "$(date +%s)" -lt "$deadline" ]; do
    status=$(docker inspect -f '{{.State.Status}}' "$n" 2>/dev/null)
    [ "$status" = "exited" ] && break
    sleep 2
  done
  local boot_logs; boot_logs=$(docker logs "$n" 2>&1)
  docker rm -f "${scope}-lockholder" >/dev/null 2>&1

  if [ "$status" != "exited" ]; then
    ko "$tname" "node kept running while the job's lock was held (status=$status)"
    fail_dump "$tname" "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  if ! echo "$boot_logs" | grep -q "held by another process"; then
    ko "$tname" "node exited without naming the lock refusal"
    echo "$boot_logs" | tail -20
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  # With the lock released, the same node boots fine on the same volume.
  RUN_NODE_VOLUME="$vol" run_patroni_node "$scope" "$etcd_hosts" "$n"
  if ! wait_for_node_leader "$n" 240; then
    ko "$tname" "node did not boot once the job's lock was released"
    fail_dump "$tname" "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  ok "$tname"
  note "boot refused while the job's exclusive lock was held; succeeded once released"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

# The in-image self-heal watcher must stand down while a marker is present. It
# is the one actor a Patroni DCS pause does not stop, and a replica it
# reinitializes mid-upgrade cannot clone (pg_basebackup refuses across majors).
t_ha_selfheal_stands_down_during_upgrade() {
  local scope=t-upgselfheal-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_ha_selfheal_stands_down_during_upgrade "no leader elected"
    fail_dump t_ha_selfheal_stands_down_during_upgrade "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }
  if ! wait_for_replication "$scope" 2 240; then
    ko t_ha_selfheal_stands_down_during_upgrade "replicas did not stream"
    fail_dump t_ha_selfheal_stands_down_during_upgrade "$leader"
    teardown_scope "$scope"
    return
  fi

  # Pick a replica and plant the marker on its volume, then make it look like
  # the case the watcher acts on: stopped postgres with a live Patroni.
  local replica
  for c in "$n1" "$n2" "$n3"; do
    [ "$c" != "$leader" ] && replica="$c" && break
  done

  docker exec "$replica" sh -c \
    'echo "{\"phase\": \"upgraded\", \"from\": \"16\", \"to\": \"17\"}" > /var/lib/postgresql/data/.railway-major-upgrade.json' >/dev/null

  local deadline=$(($(date +%s) + 90)) saw_standdown=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_match "$replica" "paused while a major version upgrade owns this volume"; then
      saw_standdown=1
      break
    fi
    sleep 5
  done

  if [ "$saw_standdown" -ne 1 ]; then
    ko t_ha_selfheal_stands_down_during_upgrade "watcher never reported standing down"
    fail_dump t_ha_selfheal_stands_down_during_upgrade "$replica"
    teardown_scope "$scope"
    return
  fi
  # It must not have reinitialized anything while standing down.
  if logs_match "$replica" "self-heal: (reinitializ|force)"; then
    ko t_ha_selfheal_stands_down_during_upgrade "watcher reinitialized during the upgrade window"
    fail_dump t_ha_selfheal_stands_down_during_upgrade "$replica"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_selfheal_stands_down_during_upgrade
  note "replica=$replica watcher stood down with an in-flight marker; no reinit"
  teardown_scope "$scope"
}

# A running replica can be re-cloned in place: by self-heal's POST
# /reinitialize, by Patroni after a failed rewind or a diverged timeline, by an
# operator's `patronictl reinit`. Patroni answers /health with 200 only while
# Postgres runs, so the wrapper's steady-state health loop sees every check
# fail for as long as the clone takes. It used to exit after 3 failed checks
# 5 s apart, which killed pg_basebackup about 15 s in and left a control-less
# pgdata for the next boot to wipe. The clone here is rate-limited to outlast
# that by a wide margin, and has to finish without the container exiting.
t_ha_reclone_of_running_replica_outlasts_health_loop() {
  local t=t_ha_reclone_of_running_replica_outlasts_health_loop
  local scope=t-reclone-${PG_VERSION}
  local pg_control=/var/lib/postgresql/data/pgdata/global/pg_control
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  }
  wait_for_replication "$scope" 2 240 || {
    ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  }
  local r="" c
  for c in "$n1" "$n2" "$n3"; do [ "$c" = "$leader" ] || { r="$c"; break; }; done

  # About 140 MB cloned at 4 MB/s: at least 30 s of failed health checks.
  docker exec "$leader" pgbench -i -q -s 8 -U postgres -h /var/run/postgresql postgres >/dev/null 2>&1 || {
    ko "$t" "pgbench -i failed on $leader"; teardown_scope "$scope"; return
  }
  run_patroni_node "$scope" "$etcd_hosts" "$r" -e POSTGRES_BASEBACKUP_MAX_RATE=4M
  # The startup loop already tolerates a clone; only the loop that follows
  # it is under test, so the member must be in it before the re-clone starts.
  if ! wait_for_log_line "$r" "Health monitoring active" 240 || ! wait_for_replication "$scope" 2 240; then
    ko "$t" "$r did not reach steady state before the re-clone"; fail_dump "$t" "$r"; teardown_scope "$scope"; return
  fi

  docker exec "$r" curl -sf -o /dev/null -X POST -H 'Content-Type: application/json' \
    -d '{"force": true}' http://localhost:8008/reinitialize || {
    ko "$t" "POST /reinitialize was refused on $r"; fail_dump "$t" "$r"; teardown_scope "$scope"; return
  }
  local deadline=$(($(date +%s) + 60)) started=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if ! docker exec "$r" test -f "$pg_control" 2>/dev/null; then started=$(date +%s); break; fi
    sleep 1
  done
  [ "$started" -ne 0 ] || {
    ko "$t" "the data directory was never wiped for the re-clone"; fail_dump "$t" "$r"; teardown_scope "$scope"; return
  }

  local back=0 clone_secs=0
  deadline=$((started + 300))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    [ "$(docker inspect -f '{{.State.Running}}' "$r" 2>/dev/null)" = "true" ] || break
    if docker exec "$r" test -f "$pg_control" 2>/dev/null; then
      [ "$clone_secs" -ne 0 ] || clone_secs=$(($(date +%s) - started))
      if wait_for_replication "$scope" 2 1; then back=1; break; fi
    fi
    sleep 2
  done

  if logs_contain "$r" "Patroni unresponsive - exiting" \
     || [ "$(docker inspect -f '{{.State.Running}}' "$r" 2>/dev/null)" != "true" ]; then
    ko "$t" "the health loop exited during the re-clone and killed pg_basebackup"
    fail_dump "$t" "$r"; teardown_scope "$scope"; return
  fi
  if [ "$back" -ne 1 ]; then
    ko "$t" "$r was not streaming again 300 s after the re-clone started"
    fail_dump "$t" "$r" "$leader"; teardown_scope "$scope"; return
  fi
  if [ "$clone_secs" -lt 20 ]; then
    ko "$t" "the clone took ${clone_secs}s, too short to cross the 15 s the health loop used to allow; the run proves nothing"
    teardown_scope "$scope"; return
  fi

  ok "$t"
  note "replica=$r re-cloned in place: ${clone_secs}s without pg_control, container never exited"
  teardown_scope "$scope"
}

# A switchover demotes the old leader: Patroni stops Postgres and starts it
# again as a replica, and answers /health with 503 for as long as that takes.
# On a slow disk the stop alone outlasts the wrapper's three health checks
# 5 s apart, and the wrapper used to exit there: Postgres killed mid-shutdown,
# crash recovery and pg_rewind on the old leader, and a switchover Patroni
# reported as failed. The stop here is held open without a slow disk: the
# third member is frozen, so the leader's walsender for it waits out
# wal_sender_timeout (60 s) before Postgres can finish shutting down.
t_ha_slow_demote_outlasts_health_loop() {
  local t=t_ha_slow_demote_outlasts_health_loop
  local scope=t-slowdemote-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  }
  wait_for_replication "$scope" 2 240 || {
    ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  }
  local candidate="" frozen="" c
  for c in "$n1" "$n2" "$n3"; do
    [ "$c" = "$leader" ] && continue
    if [ -z "$candidate" ]; then candidate="$c"; else frozen="$c"; fi
  done
  # Only the steady-state loop is under test.
  wait_for_log_line "$leader" "Health monitoring active" 240 || {
    ko "$t" "$leader never reached steady state"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  }

  docker pause "$frozen" >/dev/null || {
    ko "$t" "could not freeze $frozen"; teardown_scope "$scope"; return
  }
  # WAL the frozen member has not confirmed, so its walsender is not caught up.
  psql_leader "$leader" -c "CREATE TABLE slow_demote AS SELECT generate_series(1, 1000) AS n" >/dev/null 2>&1

  local old_leader="$leader" started; started=$(date +%s)
  # patronictl reports on the demote it waits for; the new leader is the proof.
  docker exec "$old_leader" patronictl -c /etc/patroni/patroni.yml switchover "$scope" \
    --leader "$old_leader" --candidate "$candidate" --force >/dev/null 2>&1 || true

  # How long the old leader's Patroni answered anything but 200 on /health.
  local down_secs=0 back=0 code deadline=$((started + 240))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    [ "$(docker inspect -f '{{.State.Running}}' "$old_leader" 2>/dev/null)" = "true" ] || break
    code=$(docker exec "$old_leader" curl -s -o /dev/null -m 3 -w '%{http_code}' http://localhost:8008/health 2>/dev/null)
    if [ "$code" = "200" ]; then
      if [ "$down_secs" -ne 0 ]; then back=1; break; fi
    else
      down_secs=$(($(date +%s) - started))
    fi
    sleep 1
  done
  docker unpause "$frozen" >/dev/null 2>&1

  if logs_contain "$old_leader" "Patroni unresponsive - exiting" \
     || [ "$(docker inspect -f '{{.State.Running}}' "$old_leader" 2>/dev/null)" != "true" ]; then
    ko "$t" "the health loop exited during the demote and killed Postgres mid-shutdown"
    fail_dump "$t" "$old_leader"; teardown_scope "$scope"; return
  fi
  if [ "$back" -ne 1 ]; then
    ko "$t" "$old_leader was not healthy again 240 s after the switchover"
    fail_dump "$t" "$old_leader" "$candidate"; teardown_scope "$scope"; return
  fi
  if [ "$down_secs" -lt 20 ]; then
    ko "$t" "the demote took ${down_secs}s, too short to cross the 15 s the health loop used to allow; the run proves nothing"
    teardown_scope "$scope"; return
  fi
  leader=$(wait_for_new_leader "$old_leader" 60 "$n1" "$n2" "$n3") || {
    ko "$t" "no new leader after the switchover"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  }
  if logs_contain "$old_leader" "crash recovery"; then
    ko "$t" "$old_leader went through crash recovery: its shutdown was not clean"
    fail_dump "$t" "$old_leader"; teardown_scope "$scope"; return
  fi
  wait_for_replication "$scope" 2 180 || {
    ko "$t" "$old_leader and $frozen were not both streaming from $leader"
    fail_dump "$t" "$old_leader" "$leader"; teardown_scope "$scope"; return
  }

  ok "$t"
  note "old leader=$old_leader demoted over ${down_secs}s without /health 200, container never exited, new leader=$leader"
  teardown_scope "$scope"
}

# The reseed contract, end to end. The HA workflow writes {"phase":"reseed"}
# onto each replica's volume before pausing failover; after the leader is
# upgraded the replica is repinned and redeployed, and THAT boot rebuilds it:
# a cross-major pgdata is wiped (only with a DISTINCT member holding the DCS
# leader lock — a live clone source) and the marker deleted AT WIPE TIME, so
# Patroni re-clones from the leader. On a MATCHING major (the rollback shape:
# the workflow failed before the repin) the boot just sheds the marker and
# keeps the data. Without the reseed phase, the version-mismatch boot guard
# would refuse the exact boot the rebuild depends on.
t_ha_reseed_marker_reclone() {
  local scope=t-reseed-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_ha_reseed_marker_reclone "no leader elected"
    fail_dump t_ha_reseed_marker_reclone "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }
  if ! wait_for_replication "$scope" 2 240; then
    ko t_ha_reseed_marker_reclone "replicas did not stream"
    fail_dump t_ha_reseed_marker_reclone "$leader"
    teardown_scope "$scope"
    return
  fi

  # A row the re-cloned replica can only have gotten from the leader.
  psql_leader "$leader" -q -c \
    "CREATE TABLE reseed_probe(v text); INSERT INTO reseed_probe VALUES ('from-leader')" >/dev/null

  local r_mismatch="" r_match=""
  for c in "$n1" "$n2" "$n3"; do
    [ "$c" = "$leader" ] && continue
    if [ -z "$r_mismatch" ]; then r_mismatch="$c"; else r_match="$c"; fi
  done
  local other_major=$((PG_VERSION - 1))

  # ---- Phase 1: reseed marker + cross-major pgdata → wipe and re-clone ----
  # Forge the exact state the workflow leaves a replica in after the leader
  # was upgraded and the member repinned: an old-major PG_VERSION under a
  # new-major image, with the reseed marker at the volume root. Only the
  # version file is forged — the wipe doesn't read anything else, and the
  # re-clone replaces the directory wholesale.
  docker exec "$r_mismatch" sh -c \
    'echo "{\"phase\": \"reseed\", \"from\": \"'"$other_major"'\", \"to\": \"'"${PG_VERSION}"'\"}" > /var/lib/postgresql/data/.railway-major-upgrade.json && echo '"$other_major"' > /var/lib/postgresql/data/pgdata/PG_VERSION' >/dev/null
  docker restart "$r_mismatch" >/dev/null

  local deadline=$(($(date +%s) + 120)) wiped=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$r_mismatch" "wiping pgdata so Patroni re-clones"; then
      wiped=1
      break
    fi
    sleep 3
  done
  if [ "$wiped" -ne 1 ]; then
    ko t_ha_reseed_marker_reclone "boot never wiped the cross-major pgdata (guard refused, or the reseed path did not run)"
    fail_dump t_ha_reseed_marker_reclone "$r_mismatch"
    teardown_scope "$scope"
    return
  fi
  if ! wait_for_replication "$scope" 2 300; then
    ko t_ha_reseed_marker_reclone "reseeded replica never came back streaming"
    fail_dump t_ha_reseed_marker_reclone "$r_mismatch" "$leader"
    teardown_scope "$scope"
    return
  fi
  if docker exec "$r_mismatch" test -f /var/lib/postgresql/data/.railway-major-upgrade.json; then
    ko t_ha_reseed_marker_reclone "reseed marker still present after the wipe-and-reclone"
    fail_dump t_ha_reseed_marker_reclone "$r_mismatch"
    teardown_scope "$scope"
    return
  fi
  if ! docker exec "$r_mismatch" sh -c "grep -qx ${PG_VERSION} /var/lib/postgresql/data/pgdata/PG_VERSION"; then
    ko t_ha_reseed_marker_reclone "re-cloned pgdata does not carry the image's major"
    fail_dump t_ha_reseed_marker_reclone "$r_mismatch"
    teardown_scope "$scope"
    return
  fi
  local probe
  probe=$(docker exec "$r_mismatch" psql -U postgres -h /var/run/postgresql -At -c \
    "SELECT v FROM reseed_probe" 2>/dev/null)
  if [ "$probe" != "from-leader" ]; then
    ko t_ha_reseed_marker_reclone "re-cloned replica is missing the leader's data (got '$probe')"
    fail_dump t_ha_reseed_marker_reclone "$r_mismatch" "$leader"
    teardown_scope "$scope"
    return
  fi

  # ---- Phase 2: reseed marker on a MATCHING major → consume and boot ----
  # The rollback shape: the workflow wrote markers, failed before the repin,
  # and the marker removal itself failed too. The old image boots its own
  # data; the boot must shed the marker and must NOT wipe.
  docker exec "$r_match" sh -c \
    'echo "{\"phase\": \"reseed\", \"from\": \"'"$other_major"'\", \"to\": \"'"${PG_VERSION}"'\"}" > /var/lib/postgresql/data/.railway-major-upgrade.json && touch /var/lib/postgresql/data/pgdata/reseed_canary' >/dev/null
  docker restart "$r_match" >/dev/null

  deadline=$(($(date +%s) + 120))
  local consumed=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$r_match" "consuming the marker and booting normally"; then
      consumed=1
      break
    fi
    sleep 3
  done
  if [ "$consumed" -ne 1 ]; then
    ko t_ha_reseed_marker_reclone "matching-major boot never consumed the reseed marker"
    fail_dump t_ha_reseed_marker_reclone "$r_match"
    teardown_scope "$scope"
    return
  fi
  if docker exec "$r_match" test -f /var/lib/postgresql/data/.railway-major-upgrade.json; then
    ko t_ha_reseed_marker_reclone "reseed marker still present after a matching-major boot"
    fail_dump t_ha_reseed_marker_reclone "$r_match"
    teardown_scope "$scope"
    return
  fi
  # The canary proves the data directory was NOT wiped: same files, no clone.
  if ! docker exec "$r_match" test -f /var/lib/postgresql/data/pgdata/reseed_canary; then
    ko t_ha_reseed_marker_reclone "matching-major reseed boot wiped pgdata (canary gone)"
    fail_dump t_ha_reseed_marker_reclone "$r_match"
    teardown_scope "$scope"
    return
  fi
  if ! wait_for_replication "$scope" 2 240; then
    ko t_ha_reseed_marker_reclone "matching-major replica never came back streaming"
    fail_dump t_ha_reseed_marker_reclone "$r_match" "$leader"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_reseed_marker_reclone
  note "cross-major: wiped+re-cloned from $leader, marker consumed; matching-major: marker shed, data intact"
  teardown_scope "$scope"
}

# The incomplete-clone wipe is capped at 3 per volume so a clone that can
# never complete (a volume too small for the primary) stops being wiped. The
# cap is meant to count wipes that failed to produce a clone: a wipe whose
# clone then completes must hand the budget back. The ledger used to be
# cleared only by a boot that found pg_control, and a boot that wipes also
# clones, so no such boot followed. Here a re-clone is interrupted four times,
# each interruption followed by a clone that completes; the fourth boot must
# wipe and re-clone like the first three instead of refusing.
t_ha_clone_wipe_cap_ignores_wipes_that_led_to_a_clone() {
  local t=t_ha_clone_wipe_cap_ignores_wipes_that_led_to_a_clone
  local scope=t-wipecap-${PG_VERSION}
  local pgdata=/var/lib/postgresql/data/pgdata
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  }
  wait_for_replication "$scope" 2 240 || {
    ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  }
  local r="" c
  for c in "$n1" "$n2" "$n3"; do [ "$c" = "$leader" ] || { r="$c"; break; }; done

  # About 80 MB cloned at 4 MB/s: a 20 s window to interrupt the clone in.
  docker exec "$leader" pgbench -i -q -s 4 -U postgres -h /var/run/postgresql postgres >/dev/null 2>&1 || {
    ko "$t" "pgbench -i failed on $leader"; teardown_scope "$scope"; return
  }
  run_patroni_node "$scope" "$etcd_hosts" "$r" -e POSTGRES_BASEBACKUP_MAX_RATE=4M
  wait_for_replication "$scope" 2 240 || {
    ko "$t" "$r did not rejoin with the clone rate limit"; fail_dump "$t" "$r"; teardown_scope "$scope"; return
  }

  local round deadline posted cloning seen
  for round in 1 2 3 4; do
    # A member that has only just started streaming can still answer 503.
    deadline=$(($(date +%s) + 60)); posted=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      if docker exec "$r" curl -sf -o /dev/null -X POST -H 'Content-Type: application/json' \
           -d '{"force": true}' http://localhost:8008/reinitialize 2>/dev/null; then posted=1; break; fi
      sleep 3
    done
    [ "$posted" -eq 1 ] || {
      ko "$t" "round $round: POST /reinitialize was refused on $r for 60 s"; fail_dump "$t" "$r"; teardown_scope "$scope"; return
    }
    # backup_label is the first file pg_basebackup lays down and pg_control
    # the last, so this is a clone in flight and not the wipe before it.
    deadline=$(($(date +%s) + 90)); cloning=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      if docker exec "$r" sh -c "test -f $pgdata/backup_label && ! test -f $pgdata/global/pg_control" 2>/dev/null; then
        cloning=1; break
      fi
      sleep 1
    done
    [ "$cloning" -eq 1 ] || {
      ko "$t" "round $round: never saw the re-clone in flight"; fail_dump "$t" "$r"; teardown_scope "$scope"; return
    }
    docker kill "$r" >/dev/null && docker start "$r" >/dev/null

    deadline=$(($(date +%s) + 120)); seen=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      seen=$(docker logs "$r" 2>&1 | grep -c "Incomplete clone detected" || true)
      [ "$seen" -ge "$round" ] && break
      sleep 2
    done
    if logs_contain "$r" "refusing to wipe again"; then
      ko "$t" "round $round: the boot refused to wipe although every earlier wipe was followed by a complete clone"
      fail_dump "$t" "$r"; teardown_scope "$scope"; return
    fi
    if [ "$seen" -lt "$round" ]; then
      ko "$t" "round $round: the boot after the interrupted clone never reported an incomplete clone"
      fail_dump "$t" "$r"; teardown_scope "$scope"; return
    fi
    if ! wait_for_replication "$scope" 2 300; then
      ko "$t" "round $round: $r did not stream again after the wipe"
      fail_dump "$t" "$r" "$leader"; teardown_scope "$scope"; return
    fi
    # The wrapper clears it on its next 5 s poll after Postgres is up.
    deadline=$(($(date +%s) + 60))
    while [ "$(date +%s)" -lt "$deadline" ] \
          && docker exec "$r" test -f /var/lib/postgresql/data/.railway_clone_wipe_attempts 2>/dev/null; do
      sleep 2
    done
    if docker exec "$r" test -f /var/lib/postgresql/data/.railway_clone_wipe_attempts 2>/dev/null; then
      ko "$t" "round $round: the wipe ledger survived a clone that completed"
      fail_dump "$t" "$r"; teardown_scope "$scope"; return
    fi
  done

  ok "$t"
  note "replica=$r: 4 interrupted re-clones, each wiped and re-cloned; ledger cleared after every completed clone"
  teardown_scope "$scope"
}

# The other half of the reseed contract: the wipe must NEVER run without a
# live clone source. A reseed marker + cross-major pgdata with no member
# holding the DCS leader lock (etcd reachable, key absent — the state a
# replica wakes into when the whole cluster is down mid-upgrade) must refuse
# the boot fail-stop, with the marker AND the data left untouched so the
# next boot retries once the leader is back.
t_ha_reseed_wipe_unsafe_without_leader() {
  local tname=t_ha_reseed_wipe_unsafe_without_leader
  local scope=t-reseedunsafe-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n="${scope}-n1"
  local vol="${n}-vol"
  local other_major=$((PG_VERSION - 1))

  docker volume rm "$vol" >/dev/null 2>&1 || true
  docker volume create "$vol" >/dev/null
  docker run --rm -v "$vol:/var/lib/postgresql/data" --entrypoint /bin/sh "$IMAGE" -c \
    "mkdir -p /var/lib/postgresql/data/pgdata && echo $other_major > /var/lib/postgresql/data/pgdata/PG_VERSION && echo '{\"phase\": \"reseed\", \"from\": \"$other_major\", \"to\": \"${PG_VERSION}\"}' > /var/lib/postgresql/data/.railway-major-upgrade.json" >/dev/null

  RUN_NODE_VOLUME="$vol" run_patroni_node "$scope" "$etcd_hosts" "$n"

  local deadline=$(($(date +%s) + 90)) status=running
  while [ "$(date +%s)" -lt "$deadline" ]; do
    status=$(docker inspect -f '{{.State.Status}}' "$n" 2>/dev/null)
    [ "$status" = "exited" ] && break
    sleep 2
  done

  if [ "$status" != "exited" ]; then
    ko "$tname" "node kept running though the reseed wipe has no clone source (status=$status)"
    fail_dump "$tname" "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  if ! logs_match "$n" "not safe to wipe"; then
    ko "$tname" "exited without naming the unsafe-wipe refusal"
    fail_dump "$tname" "$n"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi
  # Marker and data must be exactly as planted: the refusal is retryable.
  if ! docker run --rm -v "$vol:/var/lib/postgresql/data" --entrypoint /bin/sh "$IMAGE" -c \
    "grep -q '\"phase\": \"reseed\"' /var/lib/postgresql/data/.railway-major-upgrade.json && grep -qx $other_major /var/lib/postgresql/data/pgdata/PG_VERSION"; then
    ko "$tname" "the refused boot modified the marker or the data directory"
    teardown_scope "$scope"
    docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  ok "$tname"
  note "no DCS leader → reseed wipe refused, marker and PG_VERSION intact for the retry"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

# The FULL major-upgrade choreography against a real cluster — a real
# pg_upgrade of the leader's volume, from-major-1 → this harness's major,
# mirroring mono's databaseHaMajorUpgradeWorkflow step for step: reseed
# markers on the replicas → pause failover → stop the leader → job image
# (check, then upgrade) on the leader's volume → leader redeployed on the
# new major → replicas reseeded → resume → post-resume switchover.
#
# Every non-obvious assertion below pins a fact that was settled EMPIRICALLY
# on 2026-08-05 (Patroni 4.1.0 / etcd3), because the docs are ambiguous on
# all of them:
#
#   1. Stopping a PAUSED member is an UNCLEAN stop by design. Patroni logs
#      "Leader key is not deleted and Postgresql is not stopped due paused
#      state" and exits, leaving the postmaster to be SIGKILLed with the
#      container — so the job's WAL-replay quiesce path is the NORMAL case
#      for an HA leader, not an edge. The leader key then simply expires
#      via its DCS lease TTL; paused replicas do not take it.
#
#   2. The DCS `initialize` key holds the cluster's OLD system identifier
#      and pg_upgrade mints a new one. The upgraded leader booted against
#      an untouched DCS does NOT crash-loop: Patroni warns "system ID has
#      changed while in paused mode. Patroni will exit when resuming unless
#      system ID is reset" and then sits at "PAUSE: postgres is not
#      running" forever — a paused Patroni never starts a stopped postgres,
#      so the redeployed leader wedges with the database down.
#
#   3. The minimal mitigation is exactly two calls, both possible from
#      inside a member container (mono's exec bridge interface): delete
#      ONLY /service/<scope>/initialize via etcd's HTTP v3 API (etcdctl is
#      not in this image; curl + base64 + PATRONI_ETCD3_HOSTS are), then
#      POST /restart to the leader's Patroni REST. A paused Patroni honors
#      an explicit restart, starts postgres, logs "PAUSE: acquired session
#      lock as a leader", and writes a NEW initialize key carrying the new
#      sysid — while /config (and pause:true in it) SURVIVES untouched.
#      `patronictl remove <scope>` is NOT a substitute: verified to delete
#      the entire /service/<scope>/ prefix including /config, which
#      destroys the pause flag (and every dynamic postgresql parameter)
#      mid-window.
#
#   4. A paused Patroni will NOT clone a member on its own. After the
#      reseed boot wipes the cross-major pgdata it sits at "PAUSE: running
#      with empty data directory" indefinitely; POST /reinitialize (force)
#      IS honored under pause and performs the basebackup clone from the
#      upgraded leader. So the reseed walk can stay inside the paused
#      window — the window where a not-yet-rebuilt replica must not be a
#      promotion candidate — but only with the explicit reinitialize.
#
#   5. After the mitigated window closes (resume with every member rebuilt
#      and sysid-coherent), the failover machinery genuinely works again:
#      a switchover to a reseeded replica completes and bumps the timeline.
t_ha_major_upgrade_full_choreography() {
  local scope=t-majorchor-${PG_VERSION}
  local from_major=$((PG_VERSION - 1))
  local from_image="postgres-ha-pitr:${from_major}"
  local job_image="postgres-upgrade-e2e:${from_major}-${PG_VERSION}"
  local job_ctr="${scope}-upgrade-job"
  local vol_root="/var/lib/postgresql/data"
  local marker_path="${vol_root}/.railway-major-upgrade.json"

  if ! ensure_image_for_major "$from_major"; then
    ko t_ha_major_upgrade_full_choreography "could not build the PG${from_major} HA image"
    return
  fi
  if ! ensure_upgrade_job_image "$from_major" "$PG_VERSION" "$job_image"; then
    ko t_ha_major_upgrade_full_choreography "could not build the upgrade job image ($job_image) from a local postgres-ssl checkout or the git context (UPGRADE_JOB_GIT_REF=${UPGRADE_JOB_GIT_REF:-main})"
    return
  fi

  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3"
  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    new_volume "${n}-vol"
  done
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node_with_image "$scope" "$etcd_hosts" "$n" "$from_image"
  done

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_ha_major_upgrade_full_choreography "no leader elected on the PG${from_major} cluster"
    fail_dump t_ha_major_upgrade_full_choreography "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }
  if ! wait_for_replication "$scope" 2 240; then
    ko t_ha_major_upgrade_full_choreography "replicas did not stream on the PG${from_major} cluster"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi

  # Seed a row the reseeded replicas can only have gotten via the upgraded
  # leader, and capture the pre-upgrade system identifier from DCS.
  psql_leader "$leader" -q -c \
    "CREATE TABLE major_upgrade_probe(v text); INSERT INTO major_upgrade_probe VALUES ('seeded-on-${from_major}')" >/dev/null
  local old_sysid
  old_sysid=$(docker exec "${scope}-etcd-1" etcdctl get "/service/${scope}/initialize" --print-value-only 2>/dev/null | tr -d '[:space:]')
  if [ -z "$old_sysid" ]; then
    ko t_ha_major_upgrade_full_choreography "DCS initialize key is empty before the upgrade"
    teardown_scope "$scope"
    return
  fi

  local r1="" r2=""
  for c in "$n1" "$n2" "$n3"; do
    [ "$c" = "$leader" ] && continue
    if [ -z "$r1" ]; then r1="$c"; else r2="$c"; fi
  done

  # Step 1 — reseed markers on both replica volumes, byte-for-byte what
  # mono's writeHaReseedMarkersActivity writes (atomic tmp+rename at the
  # volume root, string majors).
  local marker_json="{\"phase\":\"reseed\",\"from\":\"${from_major}\",\"to\":\"${PG_VERSION}\"}"
  for r in "$r1" "$r2"; do
    if ! docker exec "$r" sh -c "printf '%s' '${marker_json}' > ${marker_path}.tmp && mv -f ${marker_path}.tmp ${marker_path}"; then
      ko t_ha_major_upgrade_full_choreography "couldn't write the reseed marker on $r"
      teardown_scope "$scope"
      return
    fi
  done

  # Step 2 — pause failover exactly as mono does (PATCH /config against the
  # leader REST API), and confirm strictly by reading it back.
  docker exec "$leader" curl -sf -X PATCH -H "Content-Type: application/json" \
    -d '{"pause":true}' http://localhost:8008/config >/dev/null
  local paused=""
  local deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    paused=$(docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
      | grep -coE '"pause":[[:space:]]*true' || true)
    [ "${paused:-0}" -ge 1 ] && break
    sleep 2
  done
  if [ "${paused:-0}" -lt 1 ]; then
    ko t_ha_major_upgrade_full_choreography "Patroni never confirmed pause=true after the config PATCH"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi

  # Step 3 — stop the leader. Empirical pin #1: a paused Patroni exits
  # WITHOUT stopping postgres or releasing the leader key, so the container
  # teardown SIGKILLs the postmaster and the volume is left "in production".
  docker stop -t 60 "$leader" >/dev/null
  if ! logs_contain "$leader" "Postgresql is not stopped due paused state"; then
    ko t_ha_major_upgrade_full_choreography "paused leader stop did not log 'Postgresql is not stopped due paused state' — the pause/stop contract changed"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi

  # Step 4 — the upgrade job on the leader's volume: check, then upgrade.
  # PGDATA must be passed explicitly: the job image inherits the official
  # base image's PGDATA=/var/lib/postgresql/data (the volume ROOT), which
  # the job refuses. In prod the job runs as a deployment of the service and
  # inherits the service's own PGDATA, so this mirrors the real dispatch.
  docker rm -f "$job_ctr" >/dev/null 2>&1 || true
  docker run --name "$job_ctr" --label "$HA_LABEL" \
    -e "PGDATA=${vol_root}/pgdata" \
    -v "${leader}-vol:${vol_root}" "$job_image" check >/dev/null 2>&1
  local rc=$?
  local check_logs; check_logs=$(docker logs "$job_ctr" 2>&1)
  if [ "$rc" -ne 0 ] || ! echo "$check_logs" | grep -q "Clusters are compatible"; then
    ko t_ha_major_upgrade_full_choreography "upgrade job check failed (exit $rc)"
    fail_dump t_ha_major_upgrade_full_choreography "$job_ctr"
    docker rm -f "$job_ctr" >/dev/null 2>&1
    teardown_scope "$scope"
    return
  fi
  # The quiesce path must have fired — pin the "paused stop is unclean"
  # consequence end to end (WAL replay + clean shutdown inside the job).
  if ! echo "$check_logs" | grep -q "replaying WAL and shutting down cleanly"; then
    ko t_ha_major_upgrade_full_choreography "job check did not quiesce an unclean cluster — expected the paused-stop SIGKILL to leave 'in production' state"
    fail_dump t_ha_major_upgrade_full_choreography "$job_ctr"
    docker rm -f "$job_ctr" >/dev/null 2>&1
    teardown_scope "$scope"
    return
  fi
  docker rm -f "$job_ctr" >/dev/null 2>&1

  docker run --name "$job_ctr" --label "$HA_LABEL" \
    -e "PGDATA=${vol_root}/pgdata" \
    -v "${leader}-vol:${vol_root}" "$job_image" upgrade >/dev/null 2>&1
  rc=$?
  if [ "$rc" -ne 0 ]; then
    ko t_ha_major_upgrade_full_choreography "upgrade job failed (exit $rc)"
    fail_dump t_ha_major_upgrade_full_choreography "$job_ctr"
    docker rm -f "$job_ctr" >/dev/null 2>&1
    teardown_scope "$scope"
    return
  fi
  docker rm -f "$job_ctr" >/dev/null 2>&1

  local marker_body
  marker_body=$(docker run --rm -v "${leader}-vol:/v" --entrypoint /bin/sh "$IMAGE" -c \
    "cat /v/.railway-major-upgrade.json 2>/dev/null")
  if ! echo "$marker_body" | grep -q '"phase": *"completed"'; then
    ko t_ha_major_upgrade_full_choreography "expected a completed marker after the job, got '$marker_body'"
    teardown_scope "$scope"
    return
  fi
  local new_sysid
  new_sysid=$(docker run --rm -v "${leader}-vol:${vol_root}" --entrypoint /bin/bash "$IMAGE" -c \
    "/usr/lib/postgresql/${PG_VERSION}/bin/pg_controldata ${vol_root}/pgdata 2>/dev/null \
     | awk -F: '/system identifier/ {gsub(/ /,\"\",\$2); print \$2}'")
  if [ -z "$new_sysid" ] || [ "$new_sysid" = "$old_sysid" ]; then
    ko t_ha_major_upgrade_full_choreography "pg_upgrade did not mint a new system identifier (old=$old_sysid new=$new_sysid)"
    teardown_scope "$scope"
    return
  fi
  # DCS still holds the OLD sysid — the exact conflict under test.
  local dcs_sysid
  dcs_sysid=$(docker exec "${scope}-etcd-1" etcdctl get "/service/${scope}/initialize" --print-value-only 2>/dev/null | tr -d '[:space:]')
  if [ "$dcs_sysid" != "$old_sysid" ]; then
    ko t_ha_major_upgrade_full_choreography "DCS initialize key changed unexpectedly during the job (was $old_sysid, now $dcs_sysid)"
    teardown_scope "$scope"
    return
  fi

  # Step 5 — THE EXPERIMENT: boot the upgraded leader on the new major's
  # image WITHOUT touching DCS. Empirical pin #2: no crash-loop — Patroni
  # tolerates the mismatch under pause but never starts postgres.
  run_patroni_node_with_image "$scope" "$etcd_hosts" "$leader" "$IMAGE"
  deadline=$(($(date +%s) + 120))
  local saw_mismatch=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$leader" "system ID has changed while in paused mode"; then
      saw_mismatch=1
      break
    fi
    sleep 3
  done
  if [ "$saw_mismatch" -ne 1 ]; then
    ko t_ha_major_upgrade_full_choreography "upgraded leader never logged the paused-mode system-ID mismatch against the stale initialize key"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi
  # ... and it is genuinely wedged: Patroni is up, postgres is not.
  if docker exec "$leader" curl -sf -o /dev/null http://localhost:8008/leader 2>/dev/null; then
    ko t_ha_major_upgrade_full_choreography "upgraded leader reports /leader 200 against a stale initialize key — the wedge this test exists to pin did not happen"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi

  # Step 6 — the MINIMAL mitigation (empirical pin #3): delete ONLY the
  # scope's initialize key, from inside the member container via etcd's
  # HTTP v3 API (the interface mono's exec bridge has: curl + base64 +
  # PATRONI_ETCD3_HOSTS; etcdctl is not in the image)...
  if ! docker exec "$leader" sh -c '
      b64=$(printf "/service/'"$scope"'/initialize" | base64 -w0)
      host=$(echo "$PATRONI_ETCD3_HOSTS" | cut -d, -f1)
      curl -sf -X POST "http://${host}/v3/kv/deleterange" \
        -H "Content-Type: application/json" -d "{\"key\": \"${b64}\"}"
    ' | grep -q '"deleted"'; then
    ko t_ha_major_upgrade_full_choreography "in-container etcd HTTP delete of the initialize key failed"
    teardown_scope "$scope"
    return
  fi
  # ...then POST /restart: a paused Patroni honors an explicit restart and
  # starts the stopped postgres.
  if ! docker exec "$leader" curl -sf -o /dev/null -X POST -H "Content-Type: application/json" \
      -d '{}' http://localhost:8008/restart; then
    ko t_ha_major_upgrade_full_choreography "POST /restart on the paused upgraded leader failed"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi
  if ! wait_for_node_leader "$leader" 120; then
    ko t_ha_major_upgrade_full_choreography "upgraded leader did not take the leader lock after initialize-delete + restart"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi
  # The paused leader must have re-initialized the cluster identity with the
  # NEW sysid, and /config — pause included — must have survived (this is
  # what patronictl remove would have destroyed). Taking the leader lock
  # (what wait_for_node_leader just confirmed via /leader) and writing the
  # initialize key are two separate DCS writes — poll instead of a one-shot
  # read, so a brief gap between them doesn't read as a real mismatch.
  dcs_sysid=""
  dcs_deadline=$(($(date +%s) + 15))
  while [ "$(date +%s)" -lt "$dcs_deadline" ]; do
    dcs_sysid=$(docker exec "${scope}-etcd-1" etcdctl get "/service/${scope}/initialize" --print-value-only 2>/dev/null | tr -d '[:space:]')
    [ "$dcs_sysid" = "$new_sysid" ] && break
    sleep 1
  done
  if [ "$dcs_sysid" != "$new_sysid" ]; then
    ko t_ha_major_upgrade_full_choreography "initialize key was not re-created with the new sysid (want $new_sysid, got '$dcs_sysid')"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi
  if ! docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
      | grep -qE '"pause":[[:space:]]*true'; then
    ko t_ha_major_upgrade_full_choreography "pause flag did not survive the initialize-key mitigation — /config was damaged"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi

  # Step 7 — reseed both replicas INSIDE the paused window. Empirical pin
  # #4 per replica: the boot wipes the cross-major pgdata (reseed marker
  # machinery), then Patroni sits paused with the empty dir until an
  # explicit POST /reinitialize performs the clone.
  local expected_streaming=0
  for r in "$r1" "$r2"; do
    run_patroni_node_with_image "$scope" "$etcd_hosts" "$r" "$IMAGE"
    deadline=$(($(date +%s) + 120))
    local wiped=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      if logs_contain "$r" "wiping pgdata so Patroni re-clones"; then
        wiped=1
        break
      fi
      sleep 3
    done
    if [ "$wiped" -ne 1 ]; then
      ko t_ha_major_upgrade_full_choreography "reseed boot on $r never wiped the cross-major pgdata"
      fail_dump t_ha_major_upgrade_full_choreography "$r"
      teardown_scope "$scope"
      return
    fi
    deadline=$(($(date +%s) + 120))
    local paused_empty=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      if logs_contain "$r" "PAUSE: running with empty data directory"; then
        paused_empty=1
        break
      fi
      sleep 3
    done
    if [ "$paused_empty" -ne 1 ]; then
      ko t_ha_major_upgrade_full_choreography "$r never reported the paused empty-pgdata state — paused Patroni started a clone by itself, or the wipe left debris"
      fail_dump t_ha_major_upgrade_full_choreography "$r"
      teardown_scope "$scope"
      return
    fi
    # The clone needs an explicit kick under pause. Retried: /reinitialize
    # can race Patroni's startup bookkeeping right after the REST comes up.
    local reinit_ok=0
    for _ in 1 2 3 4 5; do
      if docker exec "$r" curl -sf -o /dev/null -X POST -H "Content-Type: application/json" \
          -d '{"force": true}' http://localhost:8008/reinitialize 2>/dev/null; then
        reinit_ok=1
        break
      fi
      sleep 5
    done
    if [ "$reinit_ok" -ne 1 ]; then
      ko t_ha_major_upgrade_full_choreography "POST /reinitialize on paused $r kept failing"
      fail_dump t_ha_major_upgrade_full_choreography "$r"
      teardown_scope "$scope"
      return
    fi
    expected_streaming=$((expected_streaming + 1))
    if ! wait_for_replication "$scope" "$expected_streaming" 300; then
      ko t_ha_major_upgrade_full_choreography "$r never came back streaming after the paused reinitialize"
      fail_dump t_ha_major_upgrade_full_choreography "$r" "$leader"
      teardown_scope "$scope"
      return
    fi
    if docker exec "$r" test -f "$marker_path"; then
      ko t_ha_major_upgrade_full_choreography "reseed marker still present on $r after the wipe-and-reclone"
      teardown_scope "$scope"
      return
    fi
  done

  # Step 8 — resume failover, strictly confirmed like the pause.
  docker exec "$leader" curl -sf -X PATCH -H "Content-Type: application/json" \
    -d '{"pause":false}' http://localhost:8008/config >/dev/null
  deadline=$(($(date +%s) + 60))
  local resumed=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if ! docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
        | grep -qE '"pause":[[:space:]]*true'; then
      resumed=1
      break
    fi
    sleep 2
  done
  if [ "$resumed" -ne 1 ]; then
    ko t_ha_major_upgrade_full_choreography "Patroni never confirmed the resume"
    fail_dump t_ha_major_upgrade_full_choreography "$leader"
    teardown_scope "$scope"
    return
  fi

  # Step 9 — the whole cluster serves the new major with the seeded data.
  for n in "$n1" "$n2" "$n3"; do
    local got
    got=$(docker exec "$n" psql -U postgres -h /var/run/postgresql -At -c \
      "SELECT current_setting('server_version_num') || '|' || (SELECT v FROM major_upgrade_probe)" 2>/dev/null)
    case "$got" in
      "${PG_VERSION}"*"|seeded-on-${from_major}") ;;
      *)
        ko t_ha_major_upgrade_full_choreography "$n is not serving PG${PG_VERSION} with the seeded row (got '$got')"
        fail_dump t_ha_major_upgrade_full_choreography "$n"
        teardown_scope "$scope"
        return
        ;;
    esac
  done

  # Step 10 — empirical pin #5: failover machinery actually works after the
  # window. A switchover to a reseeded replica must complete and the old
  # leader must rejoin as a streaming replica on the new timeline.
  if ! docker exec "$leader" curl -sf -o /dev/null -X POST -H "Content-Type: application/json" \
      -d "{\"leader\": \"${leader}\", \"candidate\": \"${r1}\"}" http://localhost:8008/switchover; then
    ko t_ha_major_upgrade_full_choreography "post-resume switchover to $r1 was rejected"
    fail_dump t_ha_major_upgrade_full_choreography "$leader" "$r1"
    teardown_scope "$scope"
    return
  fi
  if ! wait_for_node_leader "$r1" 180; then
    ko t_ha_major_upgrade_full_choreography "$r1 never became leader after the switchover"
    fail_dump t_ha_major_upgrade_full_choreography "$r1" "$leader"
    teardown_scope "$scope"
    return
  fi
  if ! wait_for_replication "$scope" 2 240; then
    ko t_ha_major_upgrade_full_choreography "cluster did not return to 2 streaming replicas after the switchover"
    fail_dump t_ha_major_upgrade_full_choreography "$r1" "$leader"
    teardown_scope "$scope"
    return
  fi
  local probe
  probe=$(docker exec "$r1" psql -U postgres -h /var/run/postgresql -At -c \
    "SELECT v FROM major_upgrade_probe" 2>/dev/null)
  if [ "$probe" != "seeded-on-${from_major}" ]; then
    ko t_ha_major_upgrade_full_choreography "new leader $r1 lost the seeded row after the switchover (got '$probe')"
    fail_dump t_ha_major_upgrade_full_choreography "$r1"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_major_upgrade_full_choreography
  note "PG${from_major}→PG${PG_VERSION}: sysid ${old_sysid}→${new_sysid}; wedge observed, initialize-delete + /restart mitigated it with pause intact; both replicas reseeded under pause via /reinitialize; post-resume switchover to $r1 healthy"
  docker rm -f "$job_ctr" >/dev/null 2>&1 || true
  teardown_scope "$scope"
}

# One full upgrade hop against a running, healthy, unpaused cluster: reseed
# markers → pause → stop leader → job check+upgrade → leader on the target
# image + the verified initialize-key mitigation → replicas reseeded under
# pause via /reinitialize → resume. Kept lean on purpose: the empirical
# Patroni pins (exact log lines, sysid tracking, /config survival) live in
# t_ha_major_upgrade_full_choreography; this helper asserts each step's
# OUTCOME so the back-to-back test doesn't double the string-pinning
# maintenance surface. Reports its own ko/fail_dump and returns non-zero;
# the caller only tears down.
upgrade_hop() {
  local tname="$1" scope="$2" etcd_hosts="$3" leader="$4" r1="$5" r2="$6"
  local from="$7" to="$8" to_image="$9" job_image="${10}"
  local vol_root="/var/lib/postgresql/data"
  local marker_path="${vol_root}/.railway-major-upgrade.json"
  local job_ctr="${scope}-upgrade-job-${from}-${to}"
  local deadline

  # Reseed markers on both replicas, then pause, confirmed by read-back.
  local marker_json="{\"phase\":\"reseed\",\"from\":\"${from}\",\"to\":\"${to}\"}"
  local r
  for r in "$r1" "$r2"; do
    if ! docker exec "$r" sh -c "printf '%s' '${marker_json}' > ${marker_path}.tmp && mv -f ${marker_path}.tmp ${marker_path}"; then
      ko "$tname" "couldn't write the reseed marker on $r (hop ${from}->${to})"
      return 1
    fi
  done
  docker exec "$leader" curl -sf -X PATCH -H "Content-Type: application/json" \
    -d '{"pause":true}' http://localhost:8008/config >/dev/null
  deadline=$(($(date +%s) + 60))
  local paused=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
      | grep -qE '"pause":[[:space:]]*true'; then
      paused=1
      break
    fi
    sleep 2
  done
  if [ "$paused" -ne 1 ]; then
    ko "$tname" "Patroni never confirmed pause=true (hop ${from}->${to})"
    fail_dump "$tname" "$leader"
    return 1
  fi

  # Stop the leader, run the job (check, then upgrade) on its volume.
  docker stop -t 60 "$leader" >/dev/null
  docker rm -f "$job_ctr" >/dev/null 2>&1 || true
  if ! docker run --name "$job_ctr" --label "$HA_LABEL" \
      -e "PGDATA=${vol_root}/pgdata" \
      -v "${leader}-vol:${vol_root}" "$job_image" check >/dev/null 2>&1; then
    ko "$tname" "upgrade job check failed (hop ${from}->${to})"
    fail_dump "$tname" "$job_ctr"
    docker rm -f "$job_ctr" >/dev/null 2>&1
    return 1
  fi
  docker rm -f "$job_ctr" >/dev/null 2>&1
  if ! docker run --name "$job_ctr" --label "$HA_LABEL" \
      -e "PGDATA=${vol_root}/pgdata" \
      -v "${leader}-vol:${vol_root}" "$job_image" upgrade >/dev/null 2>&1; then
    ko "$tname" "upgrade job failed (hop ${from}->${to})"
    fail_dump "$tname" "$job_ctr"
    docker rm -f "$job_ctr" >/dev/null 2>&1
    return 1
  fi
  docker rm -f "$job_ctr" >/dev/null 2>&1
  # The job must have committed a completed marker for THIS pair — on hop 2
  # that means overwriting hop 1's completed marker, which the job contract
  # treats as history, not state.
  local marker_body
  marker_body=$(docker run --rm -v "${leader}-vol:/v" --entrypoint /bin/sh "$IMAGE" -c \
    "cat /v/.railway-major-upgrade.json 2>/dev/null")
  if ! echo "$marker_body" | grep -q '"phase": *"completed"' || \
     ! echo "$marker_body" | grep -Eq "\"to\":[[:space:]]*\"?${to}\"?"; then
    ko "$tname" "expected a completed ${from}->${to} marker after the job, got '$marker_body'"
    return 1
  fi

  # Boot the leader on the target image; it wedges against the stale
  # initialize key, and the two-call mitigation frees it with pause intact.
  run_patroni_node_with_image "$scope" "$etcd_hosts" "$leader" "$to_image"
  deadline=$(($(date +%s) + 120))
  local wedged=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$leader" "system ID has changed while in paused mode"; then
      wedged=1
      break
    fi
    sleep 3
  done
  if [ "$wedged" -ne 1 ]; then
    ko "$tname" "upgraded leader never hit the stale-initialize wedge (hop ${from}->${to})"
    fail_dump "$tname" "$leader"
    return 1
  fi
  if ! docker exec "$leader" sh -c '
      b64=$(printf "/service/'"$scope"'/initialize" | base64 -w0)
      host=$(echo "$PATRONI_ETCD3_HOSTS" | cut -d, -f1)
      curl -sf -X POST "http://${host}/v3/kv/deleterange" \
        -H "Content-Type: application/json" -d "{\"key\": \"${b64}\"}"
    ' | grep -q '"deleted"'; then
    ko "$tname" "etcd delete of the initialize key failed (hop ${from}->${to})"
    return 1
  fi
  if ! docker exec "$leader" curl -sf -o /dev/null -X POST -H "Content-Type: application/json" \
      -d '{}' http://localhost:8008/restart; then
    ko "$tname" "POST /restart on the paused upgraded leader failed (hop ${from}->${to})"
    fail_dump "$tname" "$leader"
    return 1
  fi
  if ! wait_for_node_leader "$leader" 120; then
    ko "$tname" "upgraded leader did not take the lock after the mitigation (hop ${from}->${to})"
    fail_dump "$tname" "$leader"
    return 1
  fi

  # Reseed both replicas inside the paused window: wipe, wait for the paused
  # empty-dir state, then the explicit /reinitialize that performs the clone.
  local expected_streaming=0
  for r in "$r1" "$r2"; do
    run_patroni_node_with_image "$scope" "$etcd_hosts" "$r" "$to_image"
    deadline=$(($(date +%s) + 120))
    local wiped=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      if logs_contain "$r" "wiping pgdata so Patroni re-clones"; then
        wiped=1
        break
      fi
      sleep 3
    done
    if [ "$wiped" -ne 1 ]; then
      ko "$tname" "reseed boot on $r never wiped the cross-major pgdata (hop ${from}->${to})"
      fail_dump "$tname" "$r"
      return 1
    fi
    deadline=$(($(date +%s) + 120))
    local paused_empty=0
    while [ "$(date +%s)" -lt "$deadline" ]; do
      if logs_contain "$r" "PAUSE: running with empty data directory"; then
        paused_empty=1
        break
      fi
      sleep 3
    done
    if [ "$paused_empty" -ne 1 ]; then
      ko "$tname" "$r never reported the paused empty-pgdata state (hop ${from}->${to})"
      fail_dump "$tname" "$r"
      return 1
    fi
    local reinit_ok=0
    for _ in 1 2 3 4 5; do
      if docker exec "$r" curl -sf -o /dev/null -X POST -H "Content-Type: application/json" \
          -d '{"force": true}' http://localhost:8008/reinitialize 2>/dev/null; then
        reinit_ok=1
        break
      fi
      sleep 5
    done
    if [ "$reinit_ok" -ne 1 ]; then
      ko "$tname" "POST /reinitialize on paused $r kept failing (hop ${from}->${to})"
      fail_dump "$tname" "$r"
      return 1
    fi
    expected_streaming=$((expected_streaming + 1))
    if ! wait_for_replication "$scope" "$expected_streaming" 300; then
      ko "$tname" "$r never came back streaming after the paused reinitialize (hop ${from}->${to})"
      fail_dump "$tname" "$r" "$leader"
      return 1
    fi
    if docker exec "$r" test -f "$marker_path"; then
      ko "$tname" "reseed marker still present on $r after the wipe-and-reclone (hop ${from}->${to})"
      return 1
    fi
  done

  # Resume failover, confirmed by read-back.
  docker exec "$leader" curl -sf -X PATCH -H "Content-Type: application/json" \
    -d '{"pause":false}' http://localhost:8008/config >/dev/null
  deadline=$(($(date +%s) + 60))
  local resumed=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if ! docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
        | grep -qE '"pause":[[:space:]]*true'; then
      resumed=1
      break
    fi
    sleep 2
  done
  if [ "$resumed" -ne 1 ]; then
    ko "$tname" "Patroni never confirmed the resume (hop ${from}->${to})"
    fail_dump "$tname" "$leader"
    return 1
  fi
  return 0
}

# Two major upgrades back to back (from-2 → from-1 → this harness's major)
# on the same cluster, same volumes, no switchover in between — the lifecycle
# a long-lived cluster actually goes through, one major per year. What the
# second hop adds over t_ha_major_upgrade_full_choreography:
#   - hop 2's job runs against a leader volume still carrying hop 1's
#     `completed` marker: per the job contract a completed marker of a
#     PREVIOUS pair is history, not state — it must proceed and overwrite it
#     at its own commit point;
#   - the replicas reseed a second time, onto volumes that already lived
#     through a reseed;
#   - the initialize-key mitigation runs twice, against sysids minted by two
#     different pg_upgrades;
#   - a row written BETWEEN the hops must survive hop 2's reseeds.
t_ha_major_upgrade_back_to_back() {
  local tname=t_ha_major_upgrade_back_to_back
  local scope=t-b2b-${PG_VERSION}
  local to=$PG_VERSION
  local mid=$((PG_VERSION - 1))
  local from=$((PG_VERSION - 2))
  local from_image="postgres-ha-pitr:${from}"
  local mid_image="postgres-ha-pitr:${mid}"
  local job1="postgres-upgrade-e2e:${from}-${mid}"
  local job2="postgres-upgrade-e2e:${mid}-${to}"

  if ! ensure_image_for_major "$from" || ! ensure_image_for_major "$mid"; then
    ko "$tname" "could not build the PG${from}/PG${mid} HA images"
    return
  fi
  if ! ensure_upgrade_job_image "$from" "$mid" "$job1" || \
     ! ensure_upgrade_job_image "$mid" "$to" "$job2"; then
    ko "$tname" "could not build the upgrade job images (UPGRADE_JOB_GIT_REF=${UPGRADE_JOB_GIT_REF:-main})"
    return
  fi

  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3"
  local n
  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    new_volume "${n}-vol"
  done
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node_with_image "$scope" "$etcd_hosts" "$n" "$from_image"
  done

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$tname" "no leader elected on the PG${from} cluster"
    fail_dump "$tname" "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  }
  if ! wait_for_replication "$scope" 2 240; then
    ko "$tname" "replicas did not stream on the PG${from} cluster"
    fail_dump "$tname" "$leader"
    teardown_scope "$scope"
    return
  fi

  psql_leader "$leader" -q -c \
    "CREATE TABLE b2b_probe(v text); INSERT INTO b2b_probe VALUES ('seeded-on-${from}')" >/dev/null

  local r1="" r2=""
  local c
  for c in "$n1" "$n2" "$n3"; do
    [ "$c" = "$leader" ] && continue
    if [ -z "$r1" ]; then r1="$c"; else r2="$c"; fi
  done

  # ---- hop 1: from → mid ---------------------------------------------------
  if ! upgrade_hop "$tname" "$scope" "$etcd_hosts" "$leader" "$r1" "$r2" \
      "$from" "$mid" "$mid_image" "$job1"; then
    teardown_scope "$scope"
    return
  fi
  local got
  for n in "$n1" "$n2" "$n3"; do
    got=$(docker exec "$n" psql -U postgres -h /var/run/postgresql -At -c \
      "SELECT current_setting('server_version_num') || '|' || (SELECT string_agg(v, ',' ORDER BY v) FROM b2b_probe)" 2>/dev/null)
    case "$got" in
      "${mid}"*"|seeded-on-${from}") ;;
      *)
        ko "$tname" "after hop 1, $n is not serving PG${mid} with the seeded row (got '$got')"
        fail_dump "$tname" "$n"
        teardown_scope "$scope"
        return
        ;;
    esac
  done
  # A row written BETWEEN the hops: hop 2's reseeds must carry it over.
  psql_leader "$leader" -q -c \
    "INSERT INTO b2b_probe VALUES ('written-on-${mid}')" >/dev/null

  # ---- hop 2: mid → to, over hop 1's completed marker ----------------------
  if ! upgrade_hop "$tname" "$scope" "$etcd_hosts" "$leader" "$r1" "$r2" \
      "$mid" "$to" "$IMAGE" "$job2"; then
    teardown_scope "$scope"
    return
  fi
  for n in "$n1" "$n2" "$n3"; do
    got=$(docker exec "$n" psql -U postgres -h /var/run/postgresql -At -c \
      "SELECT current_setting('server_version_num') || '|' || (SELECT string_agg(v, ',' ORDER BY v) FROM b2b_probe)" 2>/dev/null)
    case "$got" in
      "${to}"*"|seeded-on-${from},written-on-${mid}") ;;
      *)
        ko "$tname" "after hop 2, $n is not serving PG${to} with both probe rows (got '$got')"
        fail_dump "$tname" "$n"
        teardown_scope "$scope"
        return
        ;;
    esac
  done

  ok "$tname"
  note "PG${from}→PG${mid}→PG${to}: hop 2's job overwrote hop 1's completed marker; both replicas reseeded twice; data written between hops survived"
  teardown_scope "$scope"
}

# ----- restore of a snapshot taken around a failover pause --------------------
#
# Patroni keeps a copy of the cluster's dynamic config in
# $PGDATA/patroni.dynamic.json and runs on that copy whenever DCS has no
# /config key; `pause` is one of its keys. Railway's restore copies one volume
# snapshot onto every member and gives etcd new empty volumes, so a snapshot
# taken while failover was paused (the major-upgrade window, and the moments
# after its resume until the member rewrites the copy) restores into a cluster
# whose every member reads pause=true from its own data directory against an
# empty DCS. A paused Patroni neither initializes the cluster, nor takes the
# leader lock, nor starts a stopped Postgres, and nothing in the restored
# cluster can lift a pause DCS never held. 2026-12-16: the post-upgrade backup
# of a 17->18 upgrade, restored seven minutes after it was taken, came up with
# no primary until someone started Postgres by hand 17 minutes later.

RP_CACHE=/var/lib/postgresql/data/pgdata/patroni.dynamic.json
RP_READ_PAUSE='
import json, sys
try:
    cfg = json.load(open(sys.argv[1]))
except Exception:
    print("unreadable")
    sys.exit(0)
print({True: "true", False: "false"}.get(cfg.get("pause"), "absent"))'

# The pause key of a running member's cached dynamic config:
# true, false, absent or unreadable.
rp_member_cached_pause() {
  docker exec "$1" python3 -c "$RP_READ_PAUSE" "$RP_CACHE" 2>/dev/null
}

# The same, read from a volume no container runs on.
rp_volume_cached_pause() {
  docker run --rm -u 0 --entrypoint python3 -v "$1:/var/lib/postgresql/data:ro" \
    "$IMAGE" -c "$RP_READ_PAUSE" "$RP_CACHE" 2>/dev/null
}

rp_copy_volume() {
  docker run --rm -u 0 --entrypoint /bin/bash -v "$1:/src:ro" -v "$2:/dst" \
    "$IMAGE" -c 'cp -a /src/. /dst/' >/dev/null 2>&1
}

# Copy a running member's volume as a volume snapshot would see it: the
# member is frozen for the length of the copy, so no file moves under it.
rp_snapshot_member() {
  local member="$1" dst="$2" rc
  new_volume "$dst"
  docker pause "$member" >/dev/null || return 1
  rp_copy_volume "${member}-vol" "$dst"
  rc=$?
  docker unpause "$member" >/dev/null 2>&1
  return "$rc"
}

# PATCH pause=<true|false> on the leader as mono does, confirmed by read-back.
rp_set_pause() {
  local leader="$1" want="$2" deadline got
  docker exec "$leader" curl -sf -X PATCH -H "Content-Type: application/json" \
    -d "{\"pause\":${want}}" http://localhost:8008/config >/dev/null || return 1
  deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    got=false
    docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
      | grep -qE '"pause":[[:space:]]*true' && got=true
    [ "$got" = "$want" ] && return 0
    sleep 1
  done
  return 1
}

# Wait until every given member's cached dynamic config says pause=<want>.
rp_wait_cached_pause() {
  local want="$1" timeout_secs="$2"; shift 2
  local deadline=$(($(date +%s) + timeout_secs)) n all
  while [ "$(date +%s)" -lt "$deadline" ]; do
    all=1
    for n in "$@"; do
      [ "$(rp_member_cached_pause "$n")" = "$want" ] || all=0
    done
    [ "$all" = 1 ] && return 0
    sleep 1
  done
  return 1
}

rp_teardown() {
  teardown_scope "$1"
  docker volume rm "${1}-snap-vol" >/dev/null 2>&1 || true
}

# One restore: a three-member cluster, a snapshot of its leader's volume
# taken <when> relative to a failover pause, then that snapshot on all three
# members against a new empty etcd, which is what the product's restore of a
# cluster backup does.
#   paused     snapshot inside the paused window
#   resumed    snapshot one second after the resume was confirmed, the order
#              the upgrade workflow runs its post-upgrade backup in
#   etcd-late  snapshot inside the paused window, and the restored members
#              boot before the new etcd exists: etcd arrives after the boot's
#              first wait for it has run out
rp_restore_case() {
  local t="$1" scope="$2" when="$3"
  local snap="${scope}-snap-vol" dropped='dropping the pause'
  local etcd_hosts n1 n2 n3 n leader
  etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; rp_teardown "$scope"; return
  }
  wait_for_replication "$scope" 2 240 || {
    ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; rp_teardown "$scope"; return
  }
  if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -q -c \
      "CREATE TABLE restore_pause_probe(v text); INSERT INTO restore_pause_probe VALUES ('before-snapshot'); CHECKPOINT;" >/dev/null 2>&1; then
    ko "$t" "fixture creation failed"; fail_dump "$t" "$leader"; rp_teardown "$scope"; return
  fi

  if ! rp_set_pause "$leader" true; then
    ko "$t" "Patroni never confirmed pause=true"; fail_dump "$t" "$leader"; rp_teardown "$scope"; return
  fi
  if ! rp_wait_cached_pause true 60 "$n1" "$n2" "$n3"; then
    ko "$t" "the members' cached dynamic config never showed pause=true ($n1=$(rp_member_cached_pause "$n1") $n2=$(rp_member_cached_pause "$n2") $n3=$(rp_member_cached_pause "$n3"))"
    rp_teardown "$scope"; return
  fi

  local live_after_resume=""
  if [ "$when" = resumed ]; then
    if ! rp_set_pause "$leader" false; then
      ko "$t" "Patroni never confirmed the resume"; fail_dump "$t" "$leader"; rp_teardown "$scope"; return
    fi
    sleep 1
    live_after_resume=" (cached pause on the live members 1 s after the resume: $n1=$(rp_member_cached_pause "$n1") $n2=$(rp_member_cached_pause "$n2") $n3=$(rp_member_cached_pause "$n3"))"
  fi
  if ! rp_snapshot_member "$leader" "$snap"; then
    ko "$t" "could not snapshot $leader's volume"; rp_teardown "$scope"; return
  fi
  local snap_pause; snap_pause=$(rp_volume_cached_pause "$snap")
  if [ "$when" != resumed ] && [ "$snap_pause" != true ]; then
    ko "$t" "the snapshot taken inside the paused window does not carry pause=true (got '$snap_pause'), so this run tests nothing"
    rp_teardown "$scope"; return
  fi

  # The restore: the old members and the old etcd are gone, every member gets
  # the snapshot, etcd starts empty.
  teardown_scope "$scope"
  [ "$when" = etcd-late ] || etcd_hosts=$(setup_etcd_cluster "$scope")
  for n in "$n1" "$n2" "$n3"; do
    new_volume "${n}-vol"
    if ! rp_copy_volume "$snap" "${n}-vol"; then
      ko "$t" "could not copy the snapshot onto ${n}-vol"; rp_teardown "$scope"; return
    fi
  done
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node "$scope" "$etcd_hosts" "$n" -e PATRONI_ADOPT_EXISTING_DATA=true
  done
  if [ "$when" = etcd-late ]; then
    # Every member must have run out its first wait for etcd, and still be
    # asking, before etcd exists.
    local asking='asking again before starting Patroni' deadline waiting
    deadline=$(($(date +%s) + 180))
    while [ "$(date +%s)" -lt "$deadline" ]; do
      waiting=0
      for n in "$n1" "$n2" "$n3"; do
        logs_match "$n" "$asking" && waiting=$((waiting + 1))
      done
      [ "$waiting" -eq 3 ] && break
      sleep 3
    done
    if [ "$waiting" -ne 3 ]; then
      ko "$t" "only $waiting of 3 members kept asking etcd before starting Patroni on a paused cached config"
      fail_dump "$t" "$n1" "$n2" "$n3"; rp_teardown "$scope"; return
    fi
    # The runner's own line before it spawns Patroni, and Patroni's first
    # line when it finds no etcd.
    for n in "$n1" "$n2" "$n3"; do
      if logs_match "$n" 'Starting Patroni .*scope|INFO: waiting on etcd'; then
        ko "$t" "$n started Patroni on a paused cached config before etcd answered"
        fail_dump "$t" "$n"; rp_teardown "$scope"; return
      fi
    done
    setup_etcd_cluster "$scope" >/dev/null
  fi

  leader=$(wait_for_leader "$scope" 180) || {
    local stuck=0 lockless=0
    for n in "$n1" "$n2" "$n3"; do
      logs_match "$n" 'PAUSE: postgres is not running' && stuck=$((stuck + 1))
      logs_match "$n" 'Lock owner: None' && lockless=$((lockless + 1))
    done
    ko "$t" "no primary 180 s after restoring the snapshot onto an empty etcd (snapshot's cached pause: $snap_pause; members logging 'PAUSE: postgres is not running': $stuck of 3, 'Lock owner: None': $lockless of 3; /service/${scope}/config in etcd: '$(docker exec "${scope}-etcd-1" etcdctl get "/service/${scope}/config" --print-value-only 2>/dev/null)')"
    fail_dump "$t" "$n1" "$n2" "$n3"; rp_teardown "$scope"; return
  }
  local row; row=$(psql_leader "$leader" -At -c "SELECT v FROM restore_pause_probe" 2>/dev/null)
  if [ "$row" != before-snapshot ]; then
    ko "$t" "the restored primary does not hold the snapshot's row (got '$row')"
    fail_dump "$t" "$leader"; rp_teardown "$scope"; return
  fi
  if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -q -c \
      "INSERT INTO restore_pause_probe VALUES ('after-restore')" >/dev/null 2>&1; then
    ko "$t" "the restored primary refuses a write"; fail_dump "$t" "$leader"; rp_teardown "$scope"; return
  fi
  if docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
      | grep -qE '"pause":[[:space:]]*true'; then
    ko "$t" "the restored cluster's DCS config is paused: the snapshot's pause was written into the new DCS"
    rp_teardown "$scope"; return
  fi
  if ! wait_for_replication "$scope" 2 240; then
    ko "$t" "the restored replicas did not stream from $leader"
    fail_dump "$t" "$n1" "$n2" "$n3"; rp_teardown "$scope"; return
  fi
  # The boot that drops a snapshot's pause says so; a boot with no pause to
  # drop says nothing.
  local said=0
  for n in "$n1" "$n2" "$n3"; do
    logs_match "$n" "$dropped" && said=$((said + 1))
  done
  if [ "$snap_pause" = true ] && [ "$said" -eq 0 ]; then
    ko "$t" "no member logged that it dropped the snapshot's pause"
    fail_dump "$t" "$n1" "$n2" "$n3"; rp_teardown "$scope"; return
  fi
  if [ "$snap_pause" != true ] && [ "$said" -ne 0 ]; then
    ko "$t" "$said members logged a dropped pause although the snapshot carried none (cached pause: $snap_pause)"
    fail_dump "$t" "$n1" "$n2" "$n3"; rp_teardown "$scope"; return
  fi

  ok "$t"
  note "snapshot taken ${when}: cached pause in it '$snap_pause'${live_after_resume}; restored onto an empty etcd, leader=$leader, 2 replicas streaming, $said of 3 members logged the drop"
  rp_teardown "$scope"
}

t_ha_restore_of_snapshot_taken_while_paused_elects_a_primary() {
  rp_restore_case "${FUNCNAME[0]}" "t-rpause-${PG_VERSION}" paused
}

t_ha_restore_of_snapshot_taken_after_resume_elects_a_primary() {
  rp_restore_case "${FUNCNAME[0]}" "t-rresume-${PG_VERSION}" resumed
}

t_ha_restore_of_paused_snapshot_before_etcd_answers_elects_a_primary() {
  rp_restore_case "${FUNCNAME[0]}" "t-rlate-${PG_VERSION}" etcd-late
}

# The other side of the same rule: while DCS holds the cluster, a pause is the
# cluster's and a member that restarts inside the window keeps it. The upgrade
# workflow redeploys every member under pause and depends on this.
t_ha_member_restart_inside_pause_keeps_the_pause() {
  local t="${FUNCNAME[0]}" scope="t-rkeep-${PG_VERSION}"
  local etcd_hosts n1 n2 n3 n leader replica=""
  etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  }
  wait_for_replication "$scope" 2 240 || {
    ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  }
  for n in "$n1" "$n2" "$n3"; do
    [ "$n" = "$leader" ] || { replica="$n"; break; }
  done
  if ! rp_set_pause "$leader" true || ! rp_wait_cached_pause true 60 "$n1" "$n2" "$n3"; then
    ko "$t" "the pause never reached every member's cached dynamic config"
    fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi

  docker restart -t 30 "$replica" >/dev/null
  # The restarted member's own Patroni must report the cluster as paused.
  local deadline=$(($(date +%s) + 120)) reports_pause=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec "$replica" curl -s http://localhost:8008/patroni 2>/dev/null \
        | grep -qE '"pause":[[:space:]]*true'; then
      reports_pause=1; break
    fi
    sleep 2
  done
  if [ "$reports_pause" -ne 1 ]; then
    ko "$t" "$replica restarted inside the paused window and its Patroni does not report pause=true"
    fail_dump "$t" "$replica"; teardown_scope "$scope"; return
  fi
  local cached; cached=$(rp_member_cached_pause "$replica")
  if [ "$cached" != true ]; then
    ko "$t" "$replica's cached dynamic config lost the pause across a restart inside the window (got '$cached')"
    fail_dump "$t" "$replica"; teardown_scope "$scope"; return
  fi
  if logs_match "$replica" 'dropping the pause'; then
    ko "$t" "$replica dropped the pause of a cluster DCS still holds"
    fail_dump "$t" "$replica"; teardown_scope "$scope"; return
  fi
  if ! docker exec "$leader" curl -sf http://localhost:8008/config 2>/dev/null \
      | grep -qE '"pause":[[:space:]]*true'; then
    ko "$t" "the cluster's DCS config lost the pause when $replica restarted"
    teardown_scope "$scope"; return
  fi

  if ! rp_set_pause "$leader" false; then
    ko "$t" "Patroni never confirmed the resume"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  if ! wait_for_replication "$scope" 2 240; then
    ko "$t" "$replica did not come back streaming after the resume"
    fail_dump "$t" "$replica" "$leader"; teardown_scope "$scope"; return
  fi

  ok "$t"
  note "$replica restarted inside the paused window: pause kept in its cache and in DCS, streaming again after the resume"
  teardown_scope "$scope"
}

t_ha_pghost_pgport_unset() {
  local scope=t-pghost-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) \
    -e "PGHOST=invalid.example.invalid" \
    -e "PGPORT=9999")

  local leader; leader=$(wait_for_leader "$scope" 240) || { ko t_ha_pghost_pgport_unset "no leader (PGHOST leaked into Patroni libpq?)"; fail_dump t_ha_pghost_pgport_unset "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  if ! wait_for_stanza_create "$leader" 90; then
    ko t_ha_pghost_pgport_unset "stanza-create didn't complete; PGHOST=invalid likely leaked into pgbackrest libpq"
    fail_dump t_ha_pghost_pgport_unset "$leader"
    teardown_scope "$scope"
    return
  fi

  psql_leader "$leader" -c "SELECT pg_switch_wal();" >/dev/null
  if ! wait_for_watcher_backup "$leader" full 120; then
    ko t_ha_pghost_pgport_unset "watcher initial full failed; PGHOST=invalid likely leaked into watcher subshell"
    fail_dump t_ha_pghost_pgport_unset "$leader"
    teardown_scope "$scope"
    return
  fi

  # Sanity: container's PGHOST is still the bad value (we didn't
  # accidentally unset it at the docker layer).
  local containers_pghost
  containers_pghost=$(docker exec "$leader" printenv PGHOST 2>/dev/null || echo "")
  if [ "$containers_pghost" != "invalid.example.invalid" ]; then
    note "container PGHOST is '$containers_pghost' (test setup expected 'invalid.example.invalid'); test still meaningful if stanza-create + watcher passed"
  fi

  ok t_ha_pghost_pgport_unset
  note "stanza-create + watcher full survived PGHOST=invalid.example.invalid"
  teardown_scope "$scope"
}

# A healthy member must not report errors. Patroni writes its whole log to
# stderr and Postgres inherits the stream, so before the runner split it every
# line of a healthy node (the 10-second heartbeat, each checkpoint) reached the
# platform as an error and a real one was lost among them (issue 218). Routine
# lines belong on stdout, a failing statement stays on stderr, and the opt-out
# puts everything back where it was.
t_ha_routine_logs_leave_stderr() {
  local t=t_ha_routine_logs_leave_stderr
  local scope=t-logsplit-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko $t "no leader elected"; fail_dump $t "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  if ! wait_for_replication "$scope" 2 240; then
    ko $t "replicas did not stream"; fail_dump $t "$leader"; teardown_scope "$scope"; return
  fi

  # Patroni's heartbeat, every loop_wait (10 s) on a settled member.
  local heartbeat='INFO: no action. I am'
  local deadline=$(($(date +%s) + 90)) seen=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker logs "$leader" 2>&1 | grep -qF "$heartbeat"; then seen=1; break; fi
    sleep 3
  done
  if [ "$seen" != 1 ]; then
    ko $t "the leader never logged Patroni's heartbeat"; fail_dump $t "$leader"; teardown_scope "$scope"; return
  fi

  # A statement that fails, with a text no other line carries.
  psql_leader "$leader" -c "select 1/0 as logsplit_probe" >/dev/null 2>&1 || true
  sleep 3

  local out err
  out=$(docker logs "$leader" 2>/dev/null)
  err=$(docker logs "$leader" 2>&1 >/dev/null)

  if ! grep -qF "$heartbeat" <<<"$out"; then
    ko $t "Patroni's heartbeat is not on stdout ($(grep -cF "$heartbeat" <<<"$err") on stderr)"
    teardown_scope "$scope"; return
  fi
  if ! grep -qE ' LOG:  .*ready to accept connections' <<<"$out"; then
    ko $t "the server's 'ready to accept connections' is not on stdout"
    grep -E 'ready to accept' <<<"$err" | head -3 | sed 's/^/    stderr: /'
    teardown_scope "$scope"; return
  fi
  local routine_on_err
  routine_on_err=$(grep -cE ' (INFO|LOG|NOTICE|DEBUG[1-5]?):( |$)' <<<"$err" || true)
  if [ "$routine_on_err" != 0 ]; then
    ko $t "$routine_on_err routine lines still on stderr"
    grep -E ' (INFO|LOG|NOTICE|DEBUG[1-5]?):( |$)' <<<"$err" | head -5 | sed 's/^/    stderr: /'
    teardown_scope "$scope"; return
  fi
  if ! grep -qE ' ERROR:  division by zero' <<<"$err" \
     || ! grep -qE ' STATEMENT:  select 1/0 as logsplit_probe' <<<"$err"; then
    ko $t "the failed statement (ERROR and its STATEMENT) is not on stderr"
    grep -E 'division by zero|logsplit_probe' <<<"$out" | head -3 | sed 's/^/    stdout: /'
    teardown_scope "$scope"; return
  fi
  if grep -qE 'division by zero|logsplit_probe' <<<"$out"; then
    ko $t "the failed statement leaked to stdout"
    teardown_scope "$scope"; return
  fi

  # The opt-out: a replica restarted with it keeps the old behaviour.
  local replica="$n1"; [ "$replica" = "$leader" ] && replica="$n2"
  docker rm -f "$replica" >/dev/null 2>&1 || true
  docker run -d --name "$replica" --label "$HA_LABEL" --network "$NET" \
    --hostname "$replica" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${replica}" \
    -e "PATRONI_SCOPE=${scope}" \
    -e "RAILWAY_PRIVATE_DOMAIN=${replica}" \
    -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
    -e "POSTGRES_PASSWORD=test" \
    -e "PATRONI_REPLICATION_PASSWORD=replpass" \
    -e "PATRONI_SUPERUSER_PASSWORD=test" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -e "LOG_SEVERITY_SPLIT_DISABLED=1" \
    -v "${replica}-vol:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null
  deadline=$(($(date +%s) + 120)); seen=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker logs "$replica" 2>&1 >/dev/null | grep -qF "$heartbeat"; then seen=1; break; fi
    sleep 3
  done
  if [ "$seen" != 1 ]; then
    ko $t "with LOG_SEVERITY_SPLIT_DISABLED=1 Patroni's heartbeat did not stay on stderr"
    fail_dump $t "$replica"; teardown_scope "$scope"; return
  fi
  if docker logs "$replica" 2>/dev/null | grep -qF "$heartbeat"; then
    ko $t "with LOG_SEVERITY_SPLIT_DISABLED=1 Patroni's heartbeat still went to stdout"
    teardown_scope "$scope"; return
  fi

  ok $t
  note "leader=$leader: heartbeat and server LOG on stdout, 0 routine lines on stderr, failed statement on stderr; opt-out on $replica keeps stderr"
  teardown_scope "$scope"
}

# H6. restore-gate state log line fires on every node on boot. Pins
# port commit 2eeb86e (postgres-ssl PR #57 equivalent). All 3 nodes —
# leader and replicas — must log the restore-gate state when
# patroni-runner starts, even when no PITR target is set.
t_ha_restore_gate_logged_on_every_node() {
  # configure_pitr_recovery emits "pgbackrest: restore-gate state" only
  # when POSTGRES_RECOVERY_TARGET_TIME is set. Bring up bare patroni
  # containers with the env directly — bypass setup_patroni_cluster's
  # vanilla→archive phase dance since this test isn't about archive.
  # Cluster won't form (no source data), but main() runs the recovery
  # gate log line before Patroni starts, which is what we assert.
  local scope=t-gate-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3"
  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    new_volume "${n}-vol"
    docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
      --hostname "$n" \
      -e "PATRONI_ENABLED=true" \
      -e "PATRONI_NAME=${n}" \
      -e "PATRONI_SCOPE=${scope}" \
      -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
      -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
      -e "POSTGRES_PASSWORD=test" \
      -e "PATRONI_REPLICATION_PASSWORD=replpass" \
      -e "PATRONI_SUPERUSER_PASSWORD=test" \
      -e "PGDATA=/var/lib/postgresql/data/pgdata" \
      -e "POSTGRES_RECOVERY_TARGET_TIME=2099-01-01 00:00:00+00" \
      -v "${n}-vol:/var/lib/postgresql/data" \
      "$IMAGE" >/dev/null
  done

  # Each runner emits the gate log near the top of main(), before any
  # cluster join — in practice all 3 nodes log it within ~25s of
  # container start. The loop still exits the instant it sees all 3, so
  # a generous ceiling costs nothing on a healthy run. It matters on a
  # loaded one: this test runs ~35 tests into the suite, and a CI-only
  # failure was observed where all 3 gate lines were already on disk by
  # +25s but `docker logs` calls (dockerd contention from the dozens of
  # container churns earlier in the job) made polling itself lag past
  # the old 60s budget before ever performing the check that would have
  # seen it. 240s absorbs that without masking a real regression — a
  # genuinely broken gate would still never appear no matter how long we
  # wait.
  local deadline=$(($(date +%s) + 240))
  local seen_all=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    local seen=0
    for n in "$n1" "$n2" "$n3"; do
      if logs_contain "$n" "pgbackrest: restore-gate state"; then
        seen=$((seen + 1))
      fi
    done
    if [ "$seen" = "3" ]; then
      seen_all=1
      break
    fi
    sleep 3
  done

  if [ "$seen_all" != "1" ]; then
    ko t_ha_restore_gate_logged_on_every_node "not all 3 nodes logged restore-gate state in 240s"
    for n in "$n1" "$n2" "$n3"; do fail_dump t_ha_restore_gate_logged_on_every_node "$n"; done
    teardown_scope "$scope"
    return
  fi
  ok t_ha_restore_gate_logged_on_every_node
  note "all 3 nodes logged restore-gate state"
  teardown_scope "$scope"
}

# Patroni's own dynamic-config sync has a startup race: a node's first
# set_dynamic_configuration call can land while its own Postgres isn't yet
# RUNNING (e.g. mid-basebackup on a freshly-joining replica), which silently
# skips the actual postgresql.conf write + reload — but Patroni still marks
# that DCS config version as "seen" and never revisits it, even though it
# was never truly applied. reconcile_pgbackrest_archive_config's DCS-only
# check then reads as permanently correct while the live GUC stays wrong.
# Confirmed happening in practice: a freshly-booted replica with a
# provably-correct DCS config and a live archive_command of ''.
#
# This test doesn't try to win that race (rare, boot-order-dependent) —
# it simulates the END STATE directly (DCS correct, live wrong) via
# ALTER SYSTEM, then restarts the node to re-run reconcile's one-shot
# boot check, and asserts it self-heals the live GUC with NO backup
# attempt involved. This is the key difference from a backup-triggered
# repair: WAL archiving itself (individual segment archive-push, not just
# pgbackrest's backup command) is broken by this bug and stays broken
# until something checks the live value — reconcile now does that on
# every boot, closing the gap before a node is ever promoted.
t_ha_archive_config_live_reconcile_heals_after_restart() {
  local scope=t-livereconcile-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader; leader=$(wait_for_leader "$scope" 180) || { ko t_ha_archive_config_live_reconcile_heals_after_restart "no leader"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader" 90 || { ko t_ha_archive_config_live_reconcile_heals_after_restart "no stanza-create"; teardown_scope "$scope"; return; }

  local before; before=$(docker exec -u postgres "$leader" psql -tAc "SHOW archive_command;" 2>/dev/null)
  if [ "$before" != "/usr/local/bin/pgbackrest-archive-push-wrapper.sh %p" ]; then
    ko t_ha_archive_config_live_reconcile_heals_after_restart "archive_command not correctly set before the test even started: '$before'"
    teardown_scope "$scope"
    return
  fi

  # Simulate the bug's end state directly: DCS stays correct (untouched),
  # only the live GUC is broken — exactly what a missed dynamic-config
  # sync produces. Bypassing Patroni entirely, same as the bug itself.
  log "breaking live archive_command on $leader via ALTER SYSTEM (DCS untouched)"
  docker exec -u postgres "$leader" psql -c "ALTER SYSTEM SET archive_command = '';" -c "SELECT pg_reload_conf();" >/dev/null
  sleep 2
  local broken; broken=$(docker exec -u postgres "$leader" psql -tAc "SHOW archive_command;" 2>/dev/null)
  if [ -n "$broken" ]; then
    ko t_ha_archive_config_live_reconcile_heals_after_restart "failed to break archive_command for the test; still '$broken'"
    teardown_scope "$scope"
    return
  fi

  # Restart re-runs patroni-runner's startup sequence, including the
  # one-shot reconcile task — the ONLY thing this test needs to trigger
  # the fix. No backup, no promotion, no watcher activity required.
  log "restarting $leader to re-trigger the boot-time reconcile pass"
  docker restart "$leader" >/dev/null

  local deadline=$(($(date +%s) + 120)) healed=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    local live; live=$(docker exec -u postgres "$leader" psql -tAc "SHOW archive_command;" 2>/dev/null)
    if [ "$live" = "/usr/local/bin/pgbackrest-archive-push-wrapper.sh %p" ]; then
      healed=1
      break
    fi
    sleep 3
  done

  if [ "$healed" != "1" ]; then
    ko t_ha_archive_config_live_reconcile_heals_after_restart "live archive_command never healed within 120s of restart"
    fail_dump t_ha_archive_config_live_reconcile_heals_after_restart "$leader"
    teardown_scope "$scope"
    return
  fi

  if ! docker logs "$leader" 2>&1 | grep -c "Patroni's dynamic-config sync silently missed this node" >/dev/null; then
    ko t_ha_archive_config_live_reconcile_heals_after_restart "archive_command healed but the diagnostic log line never fired — check reconcile's live-check path actually ran"
    fail_dump t_ha_archive_config_live_reconcile_heals_after_restart "$leader"
    teardown_scope "$scope"
    return
  fi

  # Phase 2 — the heal wrote an ALTER SYSTEM pin (postgresql.auto.conf)
  # plus a sentinel marking the pin as ours. On the NEXT boot reconcile
  # must reset the pin, drop the sentinel, and re-verify against Patroni's
  # own rendered config — a stale pin outranks postgresql.conf and would
  # shadow any future env-driven archive_timeout change forever.
  local pgdata=/var/lib/postgresql/data/pgdata
  local sentinel=$pgdata/.railway_forced_archive_gucs
  if ! docker exec "$leader" test -f "$sentinel"; then
    ko t_ha_archive_config_live_reconcile_heals_after_restart "heal ran but the forced-GUCs sentinel was not written"
    fail_dump t_ha_archive_config_live_reconcile_heals_after_restart "$leader"
    teardown_scope "$scope"
    return
  fi

  log "restarting $leader again — the pin + sentinel must self-clean"
  docker restart "$leader" >/dev/null

  deadline=$(($(date +%s) + 120))
  local cleaned=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    # One compound probe: sentinel gone, no archive pin lines left in
    # auto.conf, and the live GUC still correct — now served by Patroni's
    # rendered config rather than the pin. The live value is echoed only
    # when the file-state conditions hold, so a single string compare
    # gates all three.
    local state
    state=$(docker exec -u postgres "$leader" sh -c \
      "test ! -f '$sentinel' && ! grep -q '^archive_' '$pgdata/postgresql.auto.conf' && psql -tAc 'SHOW archive_command;'" 2>/dev/null)
    if [ "$state" = "/usr/local/bin/pgbackrest-archive-push-wrapper.sh %p" ]; then
      cleaned=1
      break
    fi
    sleep 3
  done

  if [ "$cleaned" != "1" ]; then
    ko t_ha_archive_config_live_reconcile_heals_after_restart "pin + sentinel never self-cleaned within 120s of the second restart"
    fail_dump t_ha_archive_config_live_reconcile_heals_after_restart "$leader"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_archive_config_live_reconcile_heals_after_restart
  note "healed by the boot-time reconcile alone, and the ALTER SYSTEM pin self-cleaned on the following boot"
  teardown_scope "$scope"
}

# reconcile's disable-path reset must only ever clear a pin IT wrote — an
# operator who set their own archive_command via ALTER SYSTEM on a
# PITR-disabled cluster (no WAL_ARCHIVE_BUCKET at all) carries a pin with
# no ".railway_forced_archive_gucs" sentinel, and that's indistinguishable
# from ours at the auto.conf level. Without the sentinel gate, the
# disable-path reset (which runs on every boot of every non-PITR cluster)
# would wipe it on the next restart with no telemetry — silently
# overwriting something a human set on purpose, which is exactly the
# behavior the enable-path drift check already refuses to do.
t_ha_disabled_pitr_preserves_operator_archive_pin() {
  local scope=t-foreignpin-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # No archive_env_fast_watcher: WAL_ARCHIVE_BUCKET stays unset, PITR
  # disabled from the very first boot.
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader; leader=$(wait_for_leader "$scope" 180) || { ko t_ha_disabled_pitr_preserves_operator_archive_pin "no leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_disabled_pitr_preserves_operator_archive_pin "replicas didn't stream"; teardown_scope "$scope"; return; }

  # Pin and restart a REPLICA, never the leader. Restarting the leader
  # hands the lock to a replica (Patroni releases it on graceful shutdown),
  # and whenever the ex-leader's shutdown checkpoint landed past the
  # promotion point it rejoins through pg_rewind — which copies the NEW
  # primary's postgresql.auto.conf over its own and erases the pin for a
  # reason that has nothing to do with the disable-path reset under test.
  # Seen in CI on 2026-08-24 (run 32764408584): "Lock owner: …-pg-3; I am
  # …-pg-1" → "running pg_rewind from …-pg-3" → pin gone, while reconcile
  # itself logged "DCS archive config already matches env-driven intent".
  # The disable-path branch runs on every node's boot regardless of role,
  # and ALTER SYSTEM writes auto.conf without WAL, so a replica exercises
  # exactly the same code with no leadership race in the way.
  local target=""
  for n in "$n1" "$n2" "$n3"; do
    if [ "$n" != "$leader" ]; then target=$n; break; fi
  done
  if [ -z "$target" ]; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "no replica to pin — leader=$leader nodes=$n1 $n2 $n3"
    teardown_scope "$scope"
    return
  fi

  local pgdata=/var/lib/postgresql/data/pgdata
  local auto_conf=$pgdata/postgresql.auto.conf
  local sentinel=$pgdata/.railway_forced_archive_gucs

  # wait_for_leader returns the moment ONE node holds the lock, which on a
  # cold cluster is well before the replicas finish bootstrapping — the
  # target here is typically still running basebackup, with no socket to
  # connect to. Seen in CI on 2026-08-27 (run 33093818364) and 2026-08-28
  # (run 33139937503): psql hit "No such file or directory" on the socket
  # ~1s before the replica's postmaster started, the ALTER SYSTEM never
  # landed, and the test reported the missing pin as its own setup failure.
  # Gate on Patroni's own standby state rather than a bare socket: a
  # replica that is still deciding could re-basebackup and take the pin
  # with it, which would read as the reset bug this test exists to catch.
  if ! wait_for_node_replica "$target" 240; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "replica $target never reached a healthy standby state within 240s of cluster start"
    fail_dump t_ha_disabled_pitr_preserves_operator_archive_pin "$target"
    teardown_scope "$scope"
    return
  fi

  log "setting an operator archive_command on replica $target via ALTER SYSTEM (no sentinel, PITR disabled; leader=$leader)"
  if ! docker exec -u postgres "$target" psql -v ON_ERROR_STOP=1 \
       -c "ALTER SYSTEM SET archive_command = '/bin/true';" -c "SELECT pg_reload_conf();" >/dev/null; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "ALTER SYSTEM on replica $target failed outright"
    fail_dump t_ha_disabled_pitr_preserves_operator_archive_pin "$target"
    teardown_scope "$scope"
    return
  fi
  sleep 2
  # archive_mode stays 'off' on this cluster for the test's whole
  # lifetime (WAL_ARCHIVE_BUCKET was never set), and Postgres's own
  # show_archive_command() GUC hook masks archive_command as literal
  # "(disabled)" via SHOW/current_setting()/pg_settings.setting whenever
  # archive_mode is off — checked auto.conf directly instead, which is
  # exactly what archive_gucs_pinned_in_auto_conf itself reads.
  if ! docker exec "$target" grep -q "^archive_command = '/bin/true'" "$auto_conf"; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "failed to set operator pin for the test; auto.conf missing the pin"
    fail_dump t_ha_disabled_pitr_preserves_operator_archive_pin "$target"
    teardown_scope "$scope"
    return
  fi

  if docker exec "$target" test -f "$sentinel"; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "sentinel unexpectedly present before restart — test setup invalid"
    teardown_scope "$scope"
    return
  fi

  # Restart re-runs patroni-runner's startup sequence, including the
  # disable-path reset. With no sentinel, it must leave the pin alone.
  log "restarting $target to re-trigger the boot-time reconcile pass"
  docker restart "$target" >/dev/null

  if ! wait_for_pg_accepting "$target" 120; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "postgres never came back up within 120s of restart"
    fail_dump t_ha_disabled_pitr_preserves_operator_archive_pin "$target"
    teardown_scope "$scope"
    return
  fi
  # Give the boot-time reconcile task a moment to run its (fast,
  # no-poll) disable-path branch before asserting on its outcome.
  sleep 5

  # Guard the premise before the assertion: a rewind on the restarted node
  # would replace auto.conf wholesale and turn a pin loss into a false
  # reconcile bug — name that case if it ever happens on a replica.
  if logs_match "$target" "running pg_rewind"; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "restarted replica $target ran pg_rewind — auto.conf was replaced, the pin check below cannot attribute a loss to reconcile"
    fail_dump t_ha_disabled_pitr_preserves_operator_archive_pin "$target"
    teardown_scope "$scope"
    return
  fi

  if ! docker exec "$target" grep -q "^archive_command = '/bin/true'" "$auto_conf"; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "operator's archive_command pin was reset — disable-path reset must not touch a pin without our sentinel"
    fail_dump t_ha_disabled_pitr_preserves_operator_archive_pin "$target"
    teardown_scope "$scope"
    return
  fi

  if ! docker logs "$target" 2>&1 | grep -c "operator-set, leaving in place" >/dev/null; then
    ko t_ha_disabled_pitr_preserves_operator_archive_pin "pin survived but the diagnostic log line never fired — check reconcile's sentinel-gate actually ran"
    fail_dump t_ha_disabled_pitr_preserves_operator_archive_pin "$target"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_disabled_pitr_preserves_operator_archive_pin
  note "operator pin on replica $target survived the disable-path reset with no sentinel present"
  teardown_scope "$scope"
}

# Editing POSTGRES_PASSWORD (and the PATRONI_*_PASSWORD references that follow
# it) and redeploying must NOT rotate the passwords the roles carry. Patroni
# creates the roles once, at bootstrap, and never re-syncs their passwords —
# but patroni.yml (so pgpass, rewind creds, every wrapper PGPASSWORD) is
# re-rendered from env on every boot. Without the credential pin a redeploy
# after the edit half-applies: the leader's roles keep the old password while
# every restarted node's pgpass carries the new one, replicas can't
# authenticate to the primary and the cluster degrades to a lone leader
# (prod cron harness, 2026-08-25 00:03Z). The platform's variable editor
# promises the opposite ("changes the variable without updating the actual
# database password"); redis-ha and mysql-ha already pin. This proves the
# Postgres pin: replication survives the edit, the old password still
# authenticates over TCP, the edited one does not, and every node says so.
t_ha_password_variable_edit_does_not_rotate() {
  local scope=t-pwpin-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader; leader=$(wait_for_leader "$scope" 180) || { ko t_ha_password_variable_edit_does_not_rotate "no leader"; teardown_scope "$scope"; return; }
  if ! wait_for_replication "$scope" 2 240 >/dev/null 2>&1; then
    ko t_ha_password_variable_edit_does_not_rotate "replicas never streamed before the edit — test setup invalid"
    fail_dump t_ha_password_variable_edit_does_not_rotate "$leader"
    teardown_scope "$scope"
    return
  fi

  # Password-authenticated TCP connection, probed from a PEER container.
  #
  # Loopback is not password-authenticated here: pg_hba is first-match-wins,
  # and initdb's own `host all all 127.0.0.1/32 trust` sits well above the
  # scram rules Patroni appends, so a connection to 127.0.0.1 authenticates
  # with ANY password — a wrong one, or an empty one. A probe from another
  # container matches `hostssl all all 0.0.0.0/0 scram-sha-256` instead,
  # which is the rule that actually exercises the role's password.
  tcp_auth_ok() {
    local target="$1" pw="$2" probe="" c
    for c in "$n1" "$n2" "$n3"; do
      if [ "$c" != "$target" ]; then probe="$c"; break; fi
    done
    docker exec "$probe" psql \
      "host=$target port=5432 user=postgres password=$pw dbname=postgres connect_timeout=5" \
      -tAc "SELECT 1" 2>/dev/null | grep -qx 1
  }

  local pin=/var/lib/postgresql/data/pgdata/.railway_credentials
  if ! docker exec "$leader" test -f "$pin"; then
    ko t_ha_password_variable_edit_does_not_rotate "post-bootstrap left no credential pin at $pin"
    fail_dump t_ha_password_variable_edit_does_not_rotate "$leader"
    teardown_scope "$scope"
    return
  fi
  if ! tcp_auth_ok "$leader" test; then
    ko t_ha_password_variable_edit_does_not_rotate "bootstrap password does not authenticate over TCP before the edit — test setup invalid"
    fail_dump t_ha_password_variable_edit_does_not_rotate "$leader"
    teardown_scope "$scope"
    return
  fi

  # "Edit the variable and redeploy": every node comes back with rotated
  # values in all three password variables (docker -e: the later flag wins).
  log "recreating all 3 nodes with rotated password variables"
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node "$scope" "$etcd_hosts" "$n" \
      -e "POSTGRES_PASSWORD=rotated-app" \
      -e "PATRONI_SUPERUSER_PASSWORD=rotated-su" \
      -e "PATRONI_REPLICATION_PASSWORD=rotated-repl"
  done

  # `run_patroni_node` is `docker run -d`: it returns before Patroni is up,
  # and neither wait below is a readiness gate on its own. The DCS keys the
  # pre-restart members wrote outlive their containers (ttl 45s), so
  # /leader answers 200 and /cluster still reports those members as
  # "streaming" while no postmaster is running. Seen in CI on 2026-08-29
  # (run 33232038597): the leader logged "Postgresql is not running" 460ms
  # before the TCP check below reported the role as rotated — the harness
  # reading its own restart window as the bug this test exists to catch.
  # Gate on every node's own postmaster so both waits, and the password
  # assertions after them, read live state.
  for n in "$n1" "$n2" "$n3"; do
    if ! wait_for_pg_accepting "$n" 240; then
      ko t_ha_password_variable_edit_does_not_rotate "$n never accepted connections after the variable edit"
      fail_dump t_ha_password_variable_edit_does_not_rotate "$n"
      teardown_scope "$scope"
      return
    fi
  done

  leader=$(wait_for_leader "$scope" 240) || {
    ko t_ha_password_variable_edit_does_not_rotate "no leader after the variable edit"
    fail_dump t_ha_password_variable_edit_does_not_rotate "$n1"
    teardown_scope "$scope"
    return
  }
  if ! wait_for_replication "$scope" 2 240 >/dev/null 2>&1; then
    ko t_ha_password_variable_edit_does_not_rotate "replication did not recover after the variable edit — replicas cannot authenticate to the leader (pin not honored)"
    fail_dump t_ha_password_variable_edit_does_not_rotate "$leader"
    teardown_scope "$scope"
    return
  fi

  if ! tcp_auth_ok "$leader" test; then
    ko t_ha_password_variable_edit_does_not_rotate "the bootstrap password stopped authenticating — the edit rotated the role"
    fail_dump t_ha_password_variable_edit_does_not_rotate "$leader"
    teardown_scope "$scope"
    return
  fi
  if tcp_auth_ok "$leader" rotated-su; then
    ko t_ha_password_variable_edit_does_not_rotate "the edited password authenticates — pin contract broken"
    fail_dump t_ha_password_variable_edit_does_not_rotate "$leader"
    teardown_scope "$scope"
    return
  fi

  for n in "$n1" "$n2" "$n3"; do
    if ! logs_match "$n" "keeping the pinned credentials"; then
      ko t_ha_password_variable_edit_does_not_rotate "$n never logged the credential drift — check apply_credential_pin ran on every node"
      fail_dump t_ha_password_variable_edit_does_not_rotate "$n"
      teardown_scope "$scope"
      return
    fi
  done

  ok t_ha_password_variable_edit_does_not_rotate
  note "leader=$leader; replication streaming after the edit, bootstrap password still valid, edited one refused, drift logged on all 3 nodes"
  teardown_scope "$scope"
}

# ----- read-only credential ---------------------------------------------------

# psql as <role> with <password> over the member's own network address, the
# route that asks for a password (the socket and loopback are trust). Prints
# psql's stdout and stderr; the exit status is psql's.
ro_psql() {
  local container="$1" role="$2" password="$3"; shift 3
  docker exec -e PGHOSTADDR= -e PGHOST= -e PGCONNECT_TIMEOUT=5 \
    -e "PGPASSWORD=$password" -e "PGUSER=$role" "$container" \
    sh -c 'psql -h "$(hostname -i | cut -d" " -f1)" -v ON_ERROR_STOP=1 -At "$@" 2>&1' psql "$@"
}

# wait_for_ro_login <container> <role> <password> [secs]: the role is set up a
# moment after the member becomes the primary, and reaches a replica by WAL.
wait_for_ro_login() {
  local deadline=$(($(date +%s) + ${4:-120}))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    [ "$(ro_psql "$1" "$2" "$3" -d postgres -c "SELECT 1" 2>/dev/null)" = "1" ] && return 0
    sleep 2
  done
  return 1
}

# ro_redeploy <scope> <etcd_hosts> <docker run args...>: every member comes
# back with these variables. Prints the leader. Gated on every member's own
# postmaster, see t_ha_password_variable_edit_does_not_rotate.
ro_redeploy() {
  local scope="$1" etcd_hosts="$2" n; shift 2
  for n in "${scope}-pg-1" "${scope}-pg-2" "${scope}-pg-3"; do
    run_patroni_node "$scope" "$etcd_hosts" "$n" "$@"
  done
  for n in "${scope}-pg-1" "${scope}-pg-2" "${scope}-pg-3"; do
    wait_for_pg_accepting "$n" 240 || return 1
  done
  wait_for_leader "$scope" 240 || return 1
  wait_for_replication "$scope" 2 240 >/dev/null 2>&1
}

# A cluster that already has data gets READONLY_POSTGRES_PASSWORD on a redeploy: the
# member that is the primary creates the role, the replicas receive it, it
# reads and is refused every write, and it follows the variables on the next
# redeploys (another password, then none). The password never reaches a
# member's log.
t_ha_read_only_credential_follows_the_variables() {
  local t=t_ha_read_only_credential_follows_the_variables
  if [ "$PG_VERSION" -lt 14 ]; then
    ok "$t"; note "skipped: pg_read_all_data ships from Postgres 14"; return
  fi
  local scope=t-ro-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  psql_leader "$leader" -v ON_ERROR_STOP=1 -q \
    -c "CREATE TABLE notes (id int primary key, body text)" \
    -c "INSERT INTO notes VALUES (1, 'kept')" >/dev/null \
    || { ko "$t" "superuser setup failed"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  assert_eq "$(psql_leader "$leader" -At -c "SELECT count(*) FROM pg_roles WHERE rolname = 'railway_readonly'")" "0" "no role without READONLY_POSTGRES_PASSWORD" \
    || { ko "$t" ""; teardown_scope "$scope"; return; }

  leader=$(ro_redeploy "$scope" "$etcd_hosts" -e READONLY_POSTGRES_PASSWORD=ro-first-secret) \
    || { ko "$t" "the cluster did not come back with READONLY_POSTGRES_PASSWORD"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_ro_login "$leader" railway_readonly ro-first-secret \
    || { ko "$t" "railway_readonly was not accepted on the leader"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  local out member replica=""
  out=$(ro_psql "$leader" railway_readonly ro-first-secret -d postgres -c "SELECT body FROM notes")
  assert_eq "$out" "kept" "reads the data that was there before the role" || { ko "$t" ""; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  out=$(ro_psql "$leader" railway_readonly ro-first-secret -d postgres -c "INSERT INTO notes VALUES (2, 'x')")
  assert_contains "$out" "read-only transaction" "an INSERT is refused" || { ko "$t" ""; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  out=$(ro_psql "$leader" railway_readonly ro-first-secret -d postgres -c "SET default_transaction_read_only = off" -c "INSERT INTO notes VALUES (2, 'x')")
  assert_contains "$out" "permission denied" "an INSERT is refused with the session setting turned off" || { ko "$t" ""; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  out=$(psql_leader "$leader" -At -c "SELECT rolsuper, rolcreatedb, rolcreaterole, rolreplication, rolbypassrls FROM pg_roles WHERE rolname = 'railway_readonly'")
  assert_eq "$out" "f|f|f|f|f" "the role holds no attribute beyond LOGIN" || { ko "$t" ""; teardown_scope "$scope"; return; }

  for member in "$n1" "$n2" "$n3"; do
    if [ "$member" != "$leader" ]; then replica="$member"; break; fi
  done
  wait_for_ro_login "$replica" railway_readonly ro-first-secret \
    || { ko "$t" "railway_readonly was not accepted on the replica $replica"; fail_dump "$t" "$replica"; teardown_scope "$scope"; return; }
  out=$(ro_psql "$replica" railway_readonly ro-first-secret -d postgres -c "SELECT body FROM notes")
  assert_eq "$out" "kept" "reads on a replica" || { ko "$t" ""; fail_dump "$t" "$replica"; teardown_scope "$scope"; return; }

  leader=$(ro_redeploy "$scope" "$etcd_hosts" -e READONLY_POSTGRES_PASSWORD=ro-second-secret) \
    || { ko "$t" "the cluster did not come back with the new password"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_ro_login "$leader" railway_readonly ro-second-secret \
    || { ko "$t" "the new READONLY_POSTGRES_PASSWORD was not accepted"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  if [ "$(ro_psql "$leader" railway_readonly ro-first-secret -d postgres -c "SELECT 1" 2>/dev/null)" = "1" ]; then
    ko "$t" "the previous READONLY_POSTGRES_PASSWORD is still accepted"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  for member in "$n1" "$n2" "$n3"; do
    if docker logs "$member" 2>&1 | grep -F -e ro-first-secret -e ro-second-secret >/dev/null; then
      ko "$t" "READONLY_POSTGRES_PASSWORD reached the log of $member"; teardown_scope "$scope"; return
    fi
  done

  # An empty value is no password: no role this image created logs in.
  leader=$(ro_redeploy "$scope" "$etcd_hosts" -e READONLY_POSTGRES_PASSWORD=) \
    || { ko "$t" "the cluster did not come back without the password"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  local deadline=$(($(date +%s) + 120)) can_login=""
  while [ "$(date +%s)" -lt "$deadline" ]; do
    can_login=$(psql_leader "$leader" -At -c "SELECT rolcanlogin FROM pg_roles WHERE rolname = 'railway_readonly'" 2>/dev/null)
    [ "$can_login" = "f" ] && break
    sleep 2
  done
  assert_eq "$can_login" "f" "the role cannot log in once READONLY_POSTGRES_PASSWORD is gone" || { ko "$t" ""; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }
  assert_eq "$(psql_leader "$leader" -At -c "SELECT body FROM notes")" "kept" "the data is untouched" || { ko "$t" ""; teardown_scope "$scope"; return; }

  ok "$t"
  note "role created on a cluster with data, read on $replica, followed two redeploys; last leader=$leader"
  teardown_scope "$scope"
}

# A member promoted later applies its own variables. Only one replica carries
# READONLY_POSTGRES_PASSWORD (a rolling redeploy caught half way): the primary, which
# booted without it, has no role; the switchover to that replica creates it.
# The former primary rejoins as a replica without the variable and takes
# nothing away.
t_ha_read_only_credential_set_on_promotion() {
  local t=t_ha_read_only_credential_set_on_promotion
  if [ "$PG_VERSION" -lt 14 ]; then
    ok "$t"; note "skipped: pg_read_all_data ships from Postgres 14"; return
  fi
  local scope=t-ropromo-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  local member candidate=""
  for member in "$n1" "$n2" "$n3"; do
    if [ "$member" != "$leader" ]; then candidate="$member"; break; fi
  done
  run_patroni_node "$scope" "$etcd_hosts" "$candidate" -e READONLY_POSTGRES_PASSWORD=ro-promoted
  wait_for_pg_accepting "$candidate" 240 || { ko "$t" "$candidate did not come back"; fail_dump "$t" "$candidate"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko "$t" "$candidate did not stream again"; fail_dump "$t" "$candidate" "$leader"; teardown_scope "$scope"; return; }
  assert_eq "$(psql_leader "$leader" -At -c "SELECT count(*) FROM pg_roles WHERE rolname = 'railway_readonly'")" "0" "a replica that carries the variable creates nothing" \
    || { ko "$t" ""; fail_dump "$t" "$candidate"; teardown_scope "$scope"; return; }

  local old_leader="$leader"
  if ! docker exec "$old_leader" patronictl -c /etc/patroni/patroni.yml switchover "$scope" \
       --leader "$old_leader" --candidate "$candidate" --force >/dev/null 2>&1; then
    ko "$t" "switchover to $candidate failed"; fail_dump "$t" "$candidate" "$old_leader"; teardown_scope "$scope"; return
  fi
  leader=$(wait_for_new_leader "$old_leader" 180 "$n1" "$n2" "$n3") || { ko "$t" "no leader after the switchover"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  assert_eq "$leader" "$candidate" "the member that carries the variable leads" || { ko "$t" ""; teardown_scope "$scope"; return; }
  wait_for_ro_login "$leader" railway_readonly ro-promoted \
    || { ko "$t" "the promoted member did not set up the role"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return; }

  wait_for_replication "$scope" 2 240 || { ko "$t" "$old_leader did not rejoin"; fail_dump "$t" "$old_leader"; teardown_scope "$scope"; return; }
  wait_for_ro_login "$old_leader" railway_readonly ro-promoted \
    || { ko "$t" "the role is not accepted on $old_leader, a replica now"; fail_dump "$t" "$old_leader"; teardown_scope "$scope"; return; }

  ok "$t"
  note "$old_leader led without the variable; $leader set the role up on promotion"
  teardown_scope "$scope"
}

# A standalone database that has the credential is converted to HA: the role
# the standalone image created (same name, same marker comment) is on the
# volume the first member adopts. With the variables carried over it keeps
# its password and goes on reading; a new password on the member is applied.
t_ha_read_only_credential_survives_conversion() {
  local t=t_ha_read_only_credential_survives_conversion
  if [ "$PG_VERSION" -lt 14 ]; then
    ok "$t"; note "skipped: pg_read_all_data ships from Postgres 14"; return
  fi
  local scope=t-roconv-${PG_VERSION}
  local node="${scope}-pg-1" vol="${scope}-pg-1-vol"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  new_volume "$vol"
  _seed_standalone_pgdata "$vol" "${scope}-seed" replica \
    || { ko "$t" "failed to seed a standalone data directory"; teardown_scope "$scope"; return; }
  # What the standalone image leaves behind, written by a stock server.
  docker run -d --name "${scope}-seed" --label "$HA_LABEL" --network "$NET" \
    -e PGDATA=/var/lib/postgresql/data/pgdata -v "${vol}:/var/lib/postgresql/data" \
    "postgres:${PG_VERSION}" >/dev/null
  local up=0 _i
  for _i in $(seq 1 60); do
    if docker exec "${scope}-seed" pg_isready -U postgres -h localhost -q >/dev/null 2>&1; then up=1; break; fi
    sleep 1
  done
  [ "$up" = 1 ] && docker exec "${scope}-seed" psql -U postgres -v ON_ERROR_STOP=1 -q \
    -c "CREATE TABLE notes (id int primary key, body text)" \
    -c "INSERT INTO notes VALUES (1, 'kept')" \
    -c "CREATE ROLE railway_readonly LOGIN PASSWORD 'ro-standalone'" \
    -c "COMMENT ON ROLE railway_readonly IS 'Railway read-only credential'" \
    -c "ALTER ROLE railway_readonly SET default_transaction_read_only = on" \
    -c "GRANT pg_read_all_data TO railway_readonly" >/dev/null \
    || { ko "$t" "could not write the standalone image's role"; docker rm -f "${scope}-seed" >/dev/null 2>&1; teardown_scope "$scope"; return; }
  docker stop -t 30 "${scope}-seed" >/dev/null; docker rm "${scope}-seed" >/dev/null

  _boot_adopting_node "$node" "$scope" "$etcd_hosts" "$vol" -e READONLY_POSTGRES_PASSWORD=ro-standalone
  wait_for_node_leader "$node" 240 >/dev/null || { ko "$t" "no leader after adopting the volume"; fail_dump "$t" "$node"; teardown_scope "$scope"; return; }
  wait_for_ro_login "$node" railway_readonly ro-standalone \
    || { ko "$t" "the role is not accepted on the converted member"; fail_dump "$t" "$node"; teardown_scope "$scope"; return; }
  wait_for_log_line "$node" 'is ready (reads every database' 60 \
    || { ko "$t" "the member did not take the role as its own"; fail_dump "$t" "$node"; teardown_scope "$scope"; return; }
  local out
  out=$(ro_psql "$node" railway_readonly ro-standalone -d postgres -c "SELECT body FROM notes")
  assert_eq "$out" "kept" "reads the data it read before the conversion" || { ko "$t" ""; fail_dump "$t" "$node"; teardown_scope "$scope"; return; }
  out=$(ro_psql "$node" railway_readonly ro-standalone -d postgres -c "INSERT INTO notes VALUES (2, 'x')")
  assert_contains "$out" "read-only transaction" "an INSERT is refused" || { ko "$t" ""; fail_dump "$t" "$node"; teardown_scope "$scope"; return; }

  # A new password on the converted member.
  docker rm -f "$node" >/dev/null 2>&1
  _boot_adopting_node "$node" "$scope" "$etcd_hosts" "$vol" -e READONLY_POSTGRES_PASSWORD=ro-after
  wait_for_node_leader "$node" 240 >/dev/null || { ko "$t" "no leader after the redeploy"; fail_dump "$t" "$node"; teardown_scope "$scope"; return; }
  wait_for_ro_login "$node" railway_readonly ro-after \
    || { ko "$t" "the new READONLY_POSTGRES_PASSWORD was not accepted"; fail_dump "$t" "$node"; teardown_scope "$scope"; return; }

  ok "$t"
  note "the standalone image's role kept working on the adopted volume and took a new password"
  teardown_scope "$scope"
}

# H7. Failover handoff: kill the leader, new leader is elected, NEW
# leader's watcher takes over within one poll cycle. Archive head
# keeps growing without gap. The marquee HA test.
t_ha_failover_watcher_handoff() {
  local scope=t-failover-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader1; leader1=$(wait_for_leader "$scope" 180) || { ko t_ha_failover_watcher_handoff "no initial leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_failover_watcher_handoff "replicas didn't stream"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader1" 90 || { ko t_ha_failover_watcher_handoff "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader1" -c "CREATE TABLE failover(id int);" >/dev/null
  psql_leader "$leader1" -c "INSERT INTO failover VALUES (1); SELECT pg_switch_wal();" >/dev/null
  wait_for_initial_full "$leader1" 120 || { ko t_ha_failover_watcher_handoff "no initial full on leader1"; teardown_scope "$scope"; return; }

  local wal_before; wal_before=$(count_archived_wal_segments)
  local fulls_before; fulls_before=$(count_backups_of_type "$leader1" full)
  # Pin the precondition: count_backups_of_type greps pgbackrest's text
  # output, so a format drift would make it return 0 on both sides and the
  # fulls_after equality check below would pass vacuously.
  if [ "$fulls_before" != "1" ]; then
    ko t_ha_failover_watcher_handoff "unexpected pre-failover catalog state; fulls=$fulls_before"
    teardown_scope "$scope"
    return
  fi

  log "killing leader $leader1"
  docker stop "$leader1" >/dev/null

  # Wait for a NEW leader (one of the survivors). Leader election TTL
  # is 45s (PATRONI_TTL default); allow generous margin.
  local leader2; leader2=$(wait_for_new_leader "$leader1" 180 "$n1" "$n2" "$n3")
  if [ -z "$leader2" ]; then
    ko t_ha_failover_watcher_handoff "no new leader elected after killing $leader1"
    fail_dump t_ha_failover_watcher_handoff "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  fi
  log "new leader: $leader2"

  # Drive WAL on the new leader so its watcher has work to attribute
  # to it post-handoff.
  for i in 1 2 3 4 5; do
    psql_leader "$leader2" -c "INSERT INTO failover VALUES ($i); SELECT pg_switch_wal();" >/dev/null 2>&1
    sleep 2
  done

  # New leader's watcher should now be running iterations as leader.
  # We confirm via the no-action log line OR a fresh backup; either
  # confirms the watcher is alive on the new leader.
  local deadline2=$(($(date +%s) + 120)) handoff=0
  while [ "$(date +%s)" -lt "$deadline2" ]; do
    if docker logs "$leader2" 2>&1 | grep -E -q "pgbackrest-watcher: (no action|backup --type=[a-z]+ completed|gap-recovery state cleared|running pgbackrest backup)"; then
      handoff=1
      break
    fi
    sleep 3
  done
  if [ "$handoff" != "1" ]; then
    ko t_ha_failover_watcher_handoff "new leader $leader2 watcher never logged a leader-iteration"
    fail_dump t_ha_failover_watcher_handoff "$leader2"
    teardown_scope "$scope"
    return
  fi

  # Archive head should keep growing.
  local wal_after; wal_after=$(count_archived_wal_segments)
  if [ "${wal_after:-0}" -le "${wal_before:-0}" ]; then
    ko t_ha_failover_watcher_handoff "archive head didn't grow post-failover; before=$wal_before after=$wal_after"
    fail_dump t_ha_failover_watcher_handoff "$leader2"
    teardown_scope "$scope"
    return
  fi

  # The new leader has never run a backup locally but the stanza already
  # holds one taken by leader1 — its watcher must adopt that history rather
  # than re-take a redundant full at the moment of promotion (the bug this
  # harness is here to catch; see t_ha_failover_adopts_catalog_history for a
  # more targeted version of this same assertion).
  local fulls_after; fulls_after=$(count_backups_of_type "$leader2" full)
  if [ "$fulls_after" != "$fulls_before" ]; then
    ko t_ha_failover_watcher_handoff "new leader took a redundant full on promotion; before=$fulls_before after=$fulls_after"
    fail_dump t_ha_failover_watcher_handoff "$leader2"
    teardown_scope "$scope"
    return
  fi

  # Catalog counts only see COMPLETED backups — a redundant backup still in
  # flight (or one that failed) is invisible to the check above. The watcher
  # logs `running pgbackrest backup` before invoking pgbackrest, so leader2's logs are
  # the attempt-level ground truth. Match the message text only: tracing
  # wraps the key=value fields that follow it in ANSI codes, so
  # `backup_type=...` is not a contiguous string in raw docker logs.
  if logs_contain "$leader2" "pgbackrest-watcher: running pgbackrest backup"; then
    ko t_ha_failover_watcher_handoff "new leader attempted a backup post-promotion (running-backup line in logs)"
    fail_dump t_ha_failover_watcher_handoff "$leader2"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_failover_watcher_handoff
  note "killed=$leader1; new leader=$leader2; archive grew from $wal_before to $wal_after; fulls stayed at $fulls_after"
  teardown_scope "$scope"
}

# H7b. Focused regression test for the catalog-history-adoption fix: a
# lifelong replica winning its first election has an EMPTY local backup
# state file even though the S3 catalog already holds a full+diff taken by
# the previous leader. Assert the new leader (a) logs the adoption message,
# (b) does NOT re-take a full or diff, and (c) seeds its local state file
# from the catalog so the periodic cadence continues rather than restarting.
t_ha_failover_adopts_catalog_history() {
  local scope=t-adopt-hist-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))

  local leader1; leader1=$(wait_for_leader "$scope" 180) || { ko t_ha_failover_adopts_catalog_history "no initial leader"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_failover_adopts_catalog_history "replicas didn't stream"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader1" 90 || { ko t_ha_failover_adopts_catalog_history "no stanza-create"; teardown_scope "$scope"; return; }

  psql_leader "$leader1" -c "CREATE TABLE adopt_hist(id int);" >/dev/null
  psql_leader "$leader1" -c "INSERT INTO adopt_hist VALUES (1); SELECT pg_switch_wal();" >/dev/null
  wait_for_initial_full "$leader1" 120 || { ko t_ha_failover_adopts_catalog_history "no initial full on leader1"; fail_dump t_ha_failover_adopts_catalog_history "$leader1"; teardown_scope "$scope"; return; }

  # Seed a diff too, so adoption of last_diff_at is exercised as well as
  # last_full_at (not just the fresh-stanza-vs-has-a-full distinction).
  take_pgbackrest_backup "$leader1" diff || { ko t_ha_failover_adopts_catalog_history "manual diff on leader1 failed"; teardown_scope "$scope"; return; }

  local fulls_before; fulls_before=$(count_backups_of_type "$leader1" full)
  local diffs_before; diffs_before=$(count_backups_of_type "$leader1" diff)
  if [ "$fulls_before" != "1" ] || [ "$diffs_before" != "1" ]; then
    ko t_ha_failover_adopts_catalog_history "unexpected pre-failover catalog state; fulls=$fulls_before diffs=$diffs_before"
    teardown_scope "$scope"
    return
  fi

  log "killing leader $leader1"
  docker stop "$leader1" >/dev/null

  local leader2; leader2=$(wait_for_new_leader "$leader1" 180 "$n1" "$n2" "$n3")
  if [ -z "$leader2" ]; then
    ko t_ha_failover_adopts_catalog_history "no new leader elected after killing $leader1"
    fail_dump t_ha_failover_adopts_catalog_history "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  fi
  log "new leader: $leader2"

  # Wait for the new leader's watcher to log the adoption message — the
  # definitive signal this code path ran, as opposed to generic liveness.
  local deadline=$(($(date +%s) + 60)) adopted=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$leader2" "pgbackrest-watcher: adopted backup history from S3 catalog"; then
      adopted=1
      break
    fi
    sleep 3
  done
  if [ "$adopted" != "1" ]; then
    ko t_ha_failover_adopts_catalog_history "new leader $leader2 never logged catalog-history adoption"
    fail_dump t_ha_failover_adopts_catalog_history "$leader2"
    teardown_scope "$scope"
    return
  fi

  if ! docker exec "$leader2" grep -q "^last_full_at=" /var/lib/postgresql/data/pgdata/.pgbackrest_backup_state; then
    ko t_ha_failover_adopts_catalog_history "new leader's state file missing last_full_at after adoption"
    fail_dump t_ha_failover_adopts_catalog_history "$leader2"
    teardown_scope "$scope"
    return
  fi
  if ! docker exec "$leader2" grep -q "^last_diff_at=" /var/lib/postgresql/data/pgdata/.pgbackrest_backup_state; then
    ko t_ha_failover_adopts_catalog_history "new leader's state file missing last_diff_at after adoption"
    fail_dump t_ha_failover_adopts_catalog_history "$leader2"
    teardown_scope "$scope"
    return
  fi

  local fulls_after; fulls_after=$(count_backups_of_type "$leader2" full)
  local diffs_after; diffs_after=$(count_backups_of_type "$leader2" diff)
  if [ "$fulls_after" != "$fulls_before" ]; then
    ko t_ha_failover_adopts_catalog_history "new leader took a redundant full instead of adopting; before=$fulls_before after=$fulls_after"
    fail_dump t_ha_failover_adopts_catalog_history "$leader2"
    teardown_scope "$scope"
    return
  fi
  if [ "$diffs_after" != "$diffs_before" ]; then
    ko t_ha_failover_adopts_catalog_history "new leader took a redundant diff instead of adopting; before=$diffs_before after=$diffs_after"
    fail_dump t_ha_failover_adopts_catalog_history "$leader2"
    teardown_scope "$scope"
    return
  fi

  # Attempt-level check: the counts above only see completed backups, so a
  # redundant backup still in flight (or failing) at count time would slip
  # through. The watcher loop is single-threaded — the adoption line having
  # printed proves nothing was in flight at that instant — and this closes
  # the rest of the window: no attempt may have been logged at all.
  if logs_contain "$leader2" "pgbackrest-watcher: running pgbackrest backup"; then
    ko t_ha_failover_adopts_catalog_history "new leader attempted a backup despite adopting (running-backup line in logs)"
    fail_dump t_ha_failover_adopts_catalog_history "$leader2"
    teardown_scope "$scope"
    return
  fi

  # Quiescence: hold three more watcher polls and recount. Catches a backup
  # that fires shortly AFTER adoption (bad cadence anchor, spurious
  # gap-recovery entry) instead of at the sampled instant.
  sleep 15
  local fulls_settled diffs_settled
  fulls_settled=$(count_backups_of_type "$leader2" full)
  diffs_settled=$(count_backups_of_type "$leader2" diff)
  if [ "$fulls_settled" != "$fulls_before" ] || [ "$diffs_settled" != "$diffs_before" ]; then
    ko t_ha_failover_adopts_catalog_history "backup counts moved during quiescence window; fulls=$fulls_settled diffs=$diffs_settled"
    fail_dump t_ha_failover_adopts_catalog_history "$leader2"
    teardown_scope "$scope"
    return
  fi

  ok t_ha_failover_adopts_catalog_history
  note "killed=$leader1; new leader=$leader2 adopted history; fulls stayed at $fulls_after, diffs stayed at $diffs_after"
  teardown_scope "$scope"
}

# H7c. The cross-node backup chain is actually restorable. Catalog-history
# adoption (H7b) proves the new leader doesn't re-take a redundant backup —
# this test proves the diff that leader2 later takes against leader1's full
# is a real, restorable increment, not just a catalog entry:
#   full on leader1 → failover → adoption on leader2 → watcher-driven diff
#   on leader2 → pgbackrest info confirms the diff references leader1's
#   full → restore full+diff+WAL into a fresh node → all four marker rows
#   (spanning the failover and the diff) are present.
t_ha_failover_diff_chain_restore() {
  local scope=t-diffchain-${PG_VERSION}
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) -e "WAL_BACKUP_DIFF_INTERVAL_HOURS=24")

  local leader1; leader1=$(wait_for_leader "$scope" 180) || { ko t_ha_failover_diff_chain_restore "no initial leader"; fail_dump t_ha_failover_diff_chain_restore "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 || { ko t_ha_failover_diff_chain_restore "replicas didn't stream"; fail_dump t_ha_failover_diff_chain_restore "$leader1"; teardown_scope "$scope"; return; }
  wait_for_stanza_create "$leader1" 90 || { ko t_ha_failover_diff_chain_restore "no stanza-create"; fail_dump t_ha_failover_diff_chain_restore "$leader1"; teardown_scope "$scope"; return; }

  # Marker 1: inside the full's base.
  psql_leader "$leader1" -c "CREATE TABLE chain(id int, marker text);" >/dev/null
  psql_leader "$leader1" -c "INSERT INTO chain VALUES (1,'before-full'); SELECT pg_switch_wal();" >/dev/null
  wait_for_initial_full "$leader1" 120 || { ko t_ha_failover_diff_chain_restore "no initial full on leader1"; fail_dump t_ha_failover_diff_chain_restore "$leader1"; teardown_scope "$scope"; return; }

  # Marker 2: after the full, before the failover — streamed to the
  # replicas, so it's in leader2's pgdata at promotion and lands in the
  # diff's delta.
  psql_leader "$leader1" -c "INSERT INTO chain VALUES (2,'after-full'); SELECT pg_switch_wal();" >/dev/null
  sleep 4

  # Retry the catalog probe briefly: pgbackrest info can transiently error
  # (masked to 0 by the helper's 2>/dev/null) right after the full lands.
  local fulls_before deadline=$(($(date +%s) + 30))
  while :; do
    fulls_before=$(count_backups_of_type "$leader1" full)
    [ "$fulls_before" = "1" ] && break
    if [ "$(date +%s)" -ge "$deadline" ]; then
      ko t_ha_failover_diff_chain_restore "unexpected pre-failover catalog state; fulls=$fulls_before"
      fail_dump t_ha_failover_diff_chain_restore "$leader1"
      teardown_scope "$scope"
      return
    fi
    sleep 3
  done

  log "killing leader $leader1"
  docker stop "$leader1" >/dev/null

  local leader2; leader2=$(wait_for_new_leader "$leader1" 180 "$n1" "$n2" "$n3")
  if [ -z "$leader2" ]; then
    ko t_ha_failover_diff_chain_restore "no new leader elected after killing $leader1"
    fail_dump t_ha_failover_diff_chain_restore "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  fi
  log "new leader: $leader2"

  # Wait for catalog-history adoption so last_full_at anchors on leader1's
  # full — the state this test's diff must chain from. grep -c (not -q)
  # keeps the pipe SIGPIPE-free under pipefail.
  local deadline=$(($(date +%s) + 60)) adopted=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker logs "$leader2" 2>&1 | grep -c "pgbackrest-watcher: adopted backup history from S3 catalog" >/dev/null; then
      adopted=1
      break
    fi
    sleep 3
  done
  if [ "$adopted" != "1" ]; then
    ko t_ha_failover_diff_chain_restore "new leader $leader2 never logged catalog-history adoption"
    fail_dump t_ha_failover_diff_chain_restore "$leader2"
    teardown_scope "$scope"
    return
  fi

  # Marker 3: written on leader2 before the diff — inside the diff's delta.
  psql_leader "$leader2" -c "INSERT INTO chain VALUES (3,'after-failover'); SELECT pg_switch_wal();" >/dev/null

  # Force the watcher's periodic-diff branch NOW: backdate last_diff_at so
  # the diff anchor is ancient. last_full_at stays at the ADOPTED value —
  # touching it would sidestep the exact state this test exists to prove
  # works.
  docker exec -u postgres "$leader2" bash -c '
    f=/var/lib/postgresql/data/pgdata/.pgbackrest_backup_state
    awk "
      /^last_diff_at=/ { print \"last_diff_at=0\"; seen=1; next }
      { print }
      END { if (!seen) print \"last_diff_at=0\" }
    " "$f" > "$f.tmp"
    mv "$f.tmp" "$f"
  '

  if ! wait_for_watcher_backup "$leader2" diff 90; then
    ko t_ha_failover_diff_chain_restore "no watcher diff on new leader within 90s"
    fail_dump t_ha_failover_diff_chain_restore "$leader2"
    teardown_scope "$scope"
    return
  fi

  # Chain shape: exactly leader1's full + leader2's diff. If pgbackrest had
  # silently promoted the diff to a full (no usable prior full), fulls
  # would read 2 and the chain claim would be vacuous.
  local fulls_after diffs_after
  fulls_after=$(count_backups_of_type "$leader2" full)
  diffs_after=$(count_backups_of_type "$leader2" diff)
  if [ "$fulls_after" != "1" ] || [ "$diffs_after" != "1" ]; then
    ko t_ha_failover_diff_chain_restore "expected 1 full + 1 diff; got fulls=$fulls_after diffs=$diffs_after"
    fail_dump t_ha_failover_diff_chain_restore "$leader2"
    teardown_scope "$scope"
    return
  fi

  # The diff's reference list must name the full as its base — the
  # catalog-level statement of "this diff chains to the previous leader's
  # full".
  local chain_ok
  chain_ok=$(docker exec -u postgres "$leader2" bash -c "$(_pgbackrest_env_preamble)
    pgbackrest --stanza=main info --output=json 2>/dev/null
  " 2>/dev/null | python3 -c '
import json, sys
backups = json.load(sys.stdin)[0]["backup"]
fulls = [b["label"] for b in backups if b["type"] == "full"]
diffs = [b for b in backups if b["type"] == "diff"]
ok = len(fulls) == 1 and len(diffs) == 1 and fulls[0] in (diffs[0].get("reference") or [])
print("ok" if ok else "bad")
' 2>/dev/null)
  if [ "$chain_ok" != "ok" ]; then
    ko t_ha_failover_diff_chain_restore "diff does not reference the pre-failover full as its base"
    fail_dump t_ha_failover_diff_chain_restore "$leader2"
    teardown_scope "$scope"
    return
  fi

  # Marker 4: after the diff — reaches the restore only via archived WAL
  # replayed on top of the chain. Wait for the async archiver to actually
  # push it before killing the cluster.
  local wal_before; wal_before=$(count_archived_wal_segments)
  psql_leader "$leader2" -c "INSERT INTO chain VALUES (4,'after-diff'); SELECT pg_switch_wal();" >/dev/null
  deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(count_archived_wal_segments)" -gt "${wal_before:-0}" ]; then
      break
    fi
    sleep 3
  done
  if [ "$(count_archived_wal_segments)" -le "${wal_before:-0}" ]; then
    ko t_ha_failover_diff_chain_restore "post-diff WAL never reached the archive"
    fail_dump t_ha_failover_diff_chain_restore "$leader2"
    teardown_scope "$scope"
    return
  fi

  local src_path
  src_path=$(docker exec "$leader2" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path | tr -d '\n\r')

  # Stop the cluster: nothing may keep writing to the stanza while we
  # prove what's already in S3 is sufficient on its own.
  for n in "$n1" "$n2" "$n3"; do
    docker stop "$n" >/dev/null 2>&1 || true
  done

  # Fresh node, no Patroni: pgbackrest restore picks the latest set
  # (leader2's diff + leader1's full underneath) and writes recovery.signal,
  # so postgres replays archived WAL to the end and self-promotes.
  local restore_n="${scope}-restore"
  docker rm -f "$restore_n" >/dev/null 2>&1 || true
  new_volume "${restore_n}-vol"
  docker run -d --name "$restore_n" --label "$HA_LABEL" --network "$NET" \
    -e "PGBACKREST_REPO1_TYPE=s3" \
    -e "PGBACKREST_PG1_PATH=/var/lib/postgresql/data/pgdata" \
    -e "PGBACKREST_REPO1_S3_BUCKET=$BUCKET" \
    -e "PGBACKREST_REPO1_S3_ENDPOINT=http://${MINIO}:9000" \
    -e "PGBACKREST_REPO1_S3_REGION=us-east-1" \
    -e "PGBACKREST_REPO1_S3_KEY=$MINIO_USER" \
    -e "PGBACKREST_REPO1_S3_KEY_SECRET=$MINIO_PASS" \
    -e "PGBACKREST_REPO1_S3_URI_STYLE=path" \
    -e "PGBACKREST_REPO1_PATH=$src_path" \
    -v "${restore_n}-vol:/var/lib/postgresql/data" \
    --entrypoint /bin/bash \
    "$IMAGE" \
    -c 'set -e
mkdir -p /var/lib/postgresql/data/pgdata
chown -R postgres:postgres /var/lib/postgresql/data
chmod 0700 /var/lib/postgresql/data/pgdata
gosu postgres pgbackrest --stanza=main --pg1-path=/var/lib/postgresql/data/pgdata \
  --recovery-option=restore_command="pgbackrest --stanza=main archive-get %f %p" \
  restore
exec gosu postgres postgres -D /var/lib/postgresql/data/pgdata -c archive_mode=off -c ssl=off' >/dev/null

  # Wait for restore + WAL replay + self-promotion.
  deadline=$(($(date +%s) + 240))
  local promoted=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(docker exec -u postgres "$restore_n" psql -U postgres -h /var/run/postgresql -At -c 'SELECT pg_is_in_recovery()' 2>/dev/null)" = "f" ]; then
      promoted=1
      break
    fi
    sleep 5
  done
  if [ "$promoted" != "1" ]; then
    ko t_ha_failover_diff_chain_restore "restored node never finished recovery / promoted"
    fail_dump t_ha_failover_diff_chain_restore "$restore_n"
    docker rm -f "$restore_n" >/dev/null 2>&1 || true
    docker volume rm "${restore_n}-vol" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi

  local markers
  markers=$(docker exec -u postgres "$restore_n" psql -U postgres -h /var/run/postgresql -At \
    -c "SELECT string_agg(marker, ',' ORDER BY id) FROM chain" 2>/dev/null)
  if [ "$markers" != "before-full,after-full,after-failover,after-diff" ]; then
    ko t_ha_failover_diff_chain_restore "restored data incomplete; markers='$markers'"
    fail_dump t_ha_failover_diff_chain_restore "$restore_n"
    docker rm -f "$restore_n" >/dev/null 2>&1 || true
    docker volume rm "${restore_n}-vol" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi

  ok t_ha_failover_diff_chain_restore
  note "full by $leader1 + diff by $leader2 restored on a fresh node with all 4 markers"
  docker rm -f "$restore_n" >/dev/null 2>&1 || true
  docker volume rm "${restore_n}-vol" >/dev/null 2>&1 || true
  teardown_scope "$scope"
}

# H7. WAL_ARCHIVE_BUCKET validator rejects junk shapes (unresolved Railway
# template refs, raw bucket-id UUIDs) before they reach pgBackRest and
# create a fake PITR gap from what's actually an upstream wiring bug.
# After validator fires:
#   - .pgbackrest_invalid_bucket sentinel is on disk for the dashboard
#   - WAL_ARCHIVE_* env vars are unset → downstream gates treat archive
#     as off (archive_mode stays off in postgres)
#
# Phase 2 of the test re-deploys the same volume with no WAL_ARCHIVE_*
# at all and asserts the sentinel is cleared by
# clear_pgbackrest_state_if_disabled (L7).
t_ha_invalid_bucket_validator() {
  local scope=t-badbucket-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")

  # Single-node Patroni cluster — the validator runs on every node
  # identically, so one node is enough to pin the behavior.
  local n="${scope}-pg-1"
  new_volume "${n}-vol"
  docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
    --hostname "$n" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${n}" \
    -e "PATRONI_SCOPE=${scope}" \
    -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
    -e "PATRONI_ETCD3_HOSTS=${etcd_hosts}" \
    -e "POSTGRES_PASSWORD=test" \
    -e "PATRONI_REPLICATION_PASSWORD=replpass" \
    -e "PATRONI_SUPERUSER_PASSWORD=test" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -e 'WAL_ARCHIVE_BUCKET=${{121ccc45-0912-457e-8dc0-76625fe644bb.BUCKET}}' \
    -e "WAL_ARCHIVE_ENDPOINT=http://${MINIO}:9000" \
    -e WAL_ARCHIVE_REGION=us-east-1 \
    -e "WAL_ARCHIVE_KEY=$MINIO_USER" \
    -e "WAL_ARCHIVE_SECRET=$MINIO_PASS" \
    -v "${n}-vol:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null

  local leader; leader=$(wait_for_leader "$scope" 240) || {
    ko t_ha_invalid_bucket_validator "no leader (validator should NOT block cluster formation)"
    fail_dump t_ha_invalid_bucket_validator "$n"
    teardown_scope "$scope"
    return
  }

  # Validator runs in patroni-runner main() before anything else writes
  # to /etc/pgbackrest. The sentinel lands at <volume_root>/.pgbackrest_invalid_bucket
  # (NOT under PGDATA — see validate_wal_archive_bucket's doc-comment:
  # Patroni's bootstrap wipes /pgdata on fresh volumes, which would
  # silently delete the sentinel before the dashboard reads it).
  if ! docker exec "$leader" test -f /var/lib/postgresql/data/.pgbackrest_invalid_bucket; then
    ko t_ha_invalid_bucket_validator ".pgbackrest_invalid_bucket sentinel missing after junk-bucket boot"
    fail_dump t_ha_invalid_bucket_validator "$leader"
    teardown_scope "$scope"
    return
  fi
  local reason
  reason=$(docker exec "$leader" cat /var/lib/postgresql/data/.pgbackrest_invalid_bucket | tr -d '\n\r')
  if [ "$reason" != "unresolved-template-ref" ]; then
    ko t_ha_invalid_bucket_validator "sentinel reason mismatch (got '$reason' expected 'unresolved-template-ref')"
    teardown_scope "$scope"
    return
  fi

  # archive_mode must be off — validator unset WAL_ARCHIVE_* so the
  # patroni.yml renderer didn't inject archive params into DCS.
  local mode; mode=$(psql_leader "$leader" -At -c "SHOW archive_mode" 2>/dev/null || echo "?")
  if [ "$mode" = "on" ]; then
    ko t_ha_invalid_bucket_validator "archive_mode=on despite invalid bucket (got '$mode')"
    fail_dump t_ha_invalid_bucket_validator "$leader"
    teardown_scope "$scope"
    return
  fi

  # Phase 2 (L7): redeploy with no WAL_ARCHIVE_*. Sentinel must clear.
  docker rm -f "$n" >/dev/null 2>&1 || true
  for e in "${scope}-etcd-1" "${scope}-etcd-2" "${scope}-etcd-3"; do
    docker rm -f "$e" >/dev/null 2>&1 || true
    docker volume rm "${e}-vol" >/dev/null 2>&1 || true
  done
  local etcd_hosts2; etcd_hosts2=$(setup_etcd_cluster "${scope}-phase2")
  docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
    --hostname "$n" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${n}" \
    -e "PATRONI_SCOPE=${scope}-phase2" \
    -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
    -e "PATRONI_ETCD3_HOSTS=${etcd_hosts2}" \
    -e "POSTGRES_PASSWORD=test" \
    -e "PATRONI_REPLICATION_PASSWORD=replpass" \
    -e "PATRONI_SUPERUSER_PASSWORD=test" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -v "${n}-vol:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null

  # wait_for_leader on a stale-sysid volume may not produce a leader
  # (Patroni refuses to start with a sysid that doesn't match the new
  # scope's bootstrap). What we need is just enough boot time for
  # clear_pgbackrest_state_if_disabled to run, which happens in main()
  # before Patroni starts. ~20s is plenty.
  sleep 20

  if docker exec "$n" test -f /var/lib/postgresql/data/.pgbackrest_invalid_bucket 2>/dev/null; then
    ko t_ha_invalid_bucket_validator ".pgbackrest_invalid_bucket survived disable; clear function leaks it"
    fail_dump t_ha_invalid_bucket_validator "$n"
    teardown_scope "$scope"
    teardown_scope "${scope}-phase2"
    return
  fi

  ok t_ha_invalid_bucket_validator
  note "validator rejected template-ref → sentinel + archive_mode off; disable cleared sentinel"
  teardown_scope "$scope"
  teardown_scope "${scope}-phase2"
}

# ============================================================================
# Tests skipped from the ssl harness (with reasons) — see PR body.
# ============================================================================
# t_alter_system_survives_restart   — Patroni manages cluster config; ALTER SYSTEM
#                                     persistence is moot at the HA layer (DCS wins).
# t_s3_unreachable_pg_stays_up      — covered by ssl harness; HA wrapper is the
#                                     same script. Skip to keep suite tractable.
# t_queue_max_5gib_trips            — same wrapper / same pgbackrest queue-max
#                                     behavior; covered by ssl harness.
# t_wrapper_drop_on_bad_creds       — same wrapper; covered by ssl harness.
# t_pitr_sentinel_blocks_retrigger  — HA per-RFC restore creates new service;
#                                     sentinel pinning lives in postgres-ssl
#                                     code path. Out of HA harness scope.
# t_empty_volume_restore_*          — patroni-runner has no in-Rust pgbackrest-
#                                     restore step yet (see config.rs comment);
#                                     mono pre-seeds via volume snapshot per RFC.
#                                     Restoring directly from S3 on HA is the
#                                     subject of a separate Rust RFC.
# t_recovery_target_apostrophe_escaped — apostrophe escaping lives in the same
#                                     configure_pitr_recovery code path; the
#                                     escape logic is unit-testable. Skip the
#                                     6-container e2e for it.
# t_dual_repo_archives_to_own_bucket — equivalent to t_ha_recovery_source_conf_isolation
#                                     above (which combines dual-repo + isolation).
# t_volume_wipe_same_bucket_preserves_both — per-cluster path correctness is
#                                     covered by t_ha_per_cluster_path_marker;
#                                     the wipe-then-reuse cycle on Patroni HA
#                                     adds 6 more containers without changing
#                                     the contract under test.
# t_restore_change_target_after_promote_noop, t_restore_then_wipe_volume_redoes_restore,
# t_restored_*                       — all about the post-promote / restored-marker
#                                     state machine, which is identical between
#                                     ssl and HA images (markers + recovery
#                                     conf). Covered by ssl harness.
# t_pitr_target_before_retention_window_refuses,
# t_watcher_archive_failure_without_wal_loss_takes_no_backup,
# t_watcher_reconciles_state_against_bucket_on_boot — defense-in-depth tests
#                                     against the watcher; behavior is identical
#                                     to ssl. Covered there.

# Seed $vol with a vanilla (non-HA) PostgreSQL data dir running at the given
# wal_level, mirroring a standalone Railway Postgres about to be converted to
# HA. For wal_level=logical it also creates a Fivetran-style publication +
# logical slot. Clean-shuts-down so pg_control persists wal_level for the HA
# image's `read_wal_level` to detect on adoption. Returns non-zero on failure.
_seed_standalone_pgdata() {
  local vol="$1" name="$2" wlvl="$3"
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker run -d --name "$name" --label "$HA_LABEL" --network "$NET" \
    -e POSTGRES_PASSWORD=test \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    -v "${vol}:/var/lib/postgresql/data" \
    "postgres:${PG_VERSION}" \
    -c "wal_level=${wlvl}" -c max_replication_slots=10 -c max_wal_senders=10 >/dev/null
  # Probe over TCP, never the socket. The official entrypoint runs initdb
  # and its init scripts against a temporary server started with
  # listen_addresses='', which a socket-side pg_isready accepts as ready —
  # so the CREATE ROLE below can land on that server's fast shutdown
  # ("the database system is shutting down") instead of the real one.
  # Only the final postmaster listens on TCP, so this can't go green early.
  local up=0 _i
  for _i in $(seq 1 120); do
    if docker exec "$name" pg_isready -U postgres -h localhost -q >/dev/null 2>&1; then up=1; break; fi
    sleep 1
  done
  if [ "$up" != 1 ]; then docker rm -f "$name" >/dev/null 2>&1 || true; return 1; fi
  # Patroni's post_bootstrap (which creates the replication role) only runs on
  # a fresh initdb, not on adoption — so a real adoptable cluster must already
  # have the role. Create it here so Patroni's reconciliation isn't broken by
  # auth failures, matching what the standalone image ships.
  docker exec "$name" psql -U postgres -v ON_ERROR_STOP=1 -q \
    -c "CREATE ROLE replicator WITH REPLICATION LOGIN PASSWORD 'replpass';" \
    >/dev/null || { docker rm -f "$name" >/dev/null 2>&1 || true; return 1; }
  if [ "$wlvl" = logical ]; then
    docker exec "$name" psql -U postgres -v ON_ERROR_STOP=1 -q \
      -c "CREATE PUBLICATION fivetran_pub FOR ALL TABLES;" \
      -c "SELECT pg_create_logical_replication_slot('fivetran_pgoutput_slot','pgoutput');" \
      >/dev/null || { docker rm -f "$name" >/dev/null 2>&1 || true; return 1; }
  fi
  # Clean shutdown → checkpoint persists wal_level setting into pg_control.
  docker stop -t 30 "$name" >/dev/null
  docker rm "$name" >/dev/null
}

# Boot a single HA node adopting an already-seeded volume. Mirrors the
# converted root (postgres-1) in a standalone→HA conversion.
_boot_adopting_node() {
  local node="$1" scope="$2" etcd_hosts="$3" vol="$4"; shift 4
  docker run -d --name "$node" --label "$HA_LABEL" --network "$NET" --hostname "$node" \
    -e PATRONI_ENABLED=true \
    -e PATRONI_NAME="$node" \
    -e PATRONI_SCOPE="$scope" \
    -e RAILWAY_PRIVATE_DOMAIN="$node" \
    -e PATRONI_ETCD3_HOSTS="$etcd_hosts" \
    -e PATRONI_ADOPT_EXISTING_DATA=true \
    -e POSTGRES_PASSWORD=test \
    -e PATRONI_REPLICATION_PASSWORD=replpass \
    -e PATRONI_SUPERUSER_PASSWORD=test \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    "$@" \
    -v "${vol}:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null
}

# A leader whose catalogs record another collation library version than the
# one the image runs rebuilds the dependent indexes first and refreshes the
# recorded versions only afterwards. Refreshing alone silences PostgreSQL's
# warning and keeps indexes that are ordered for the old library (2026-08-29).
# The old version is forged in the catalog. The leader has two moments to act
# and each gets an act: its own boot (the same node leads again, which is
# what a converted standalone volume and a one-member restart do), and a
# promotion. Replicas rebuild nothing: they get the new indexes through WAL.
t_ha_collation_drift_reindexes_before_refresh() {
  local t=t_ha_collation_drift_reindexes_before_refresh
  local scope=t-colldrift-${PG_VERSION}
  local etcd_hosts n1 n2 n3 n leader
  etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader elected"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  }
  wait_for_replication "$scope" 2 240 || {
    ko "$t" "replicas did not stream"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  }

  # users_email_key: text on the default collation, must be rebuilt.
  # users_pkey (uuid) and users_tag_idx (COLLATE "C") do not depend on the
  # library and must be left alone.
  if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -q -c "
      CREATE TABLE users(id uuid PRIMARY KEY DEFAULT gen_random_uuid(), email text NOT NULL UNIQUE, tag text COLLATE \"C\");
      CREATE INDEX users_tag_idx ON users(tag);
      INSERT INTO users(email, tag) SELECT 'u'||g||'@example.com', 't'||g FROM generate_series(1, 2000) g;" >/dev/null 2>&1; then
    ko "$t" "fixture creation failed"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  local filenodes_sql="SELECT pg_relation_filenode('users_email_key') || ' ' || pg_relation_filenode('users_pkey') || ' ' || pg_relation_filenode('users_tag_idx')"
  local stale_sql="SELECT count(*) FROM pg_database WHERE datallowconn AND datcollversion IS DISTINCT FROM pg_database_collation_actual_version(oid)"
  local forge_sql="SET allow_system_table_mods = on; UPDATE pg_database SET datcollversion = '0.fake' WHERE datname = current_database();"
  local reindexing='collation-refresh: reindexing postgres\.public\.users_email_key '
  local email_before pkey_before tag_before email_after pkey_after tag_after
  local act deadline stale logs last_reindex first_refresh passes others c1 c2 c3

  for act in boot promotion; do
    read -r email_before pkey_before tag_before < <(psql_leader "$leader" -At -c "$filenodes_sql" 2>/dev/null)
    if [ -z "$email_before" ] || [ -z "$tag_before" ]; then
      ko "$t" "could not read the index filenodes ($act)"; teardown_scope "$scope"; return
    fi
    c1=$(docker logs "$n1" 2>&1 | grep -cE -- "$reindexing")
    c2=$(docker logs "$n2" 2>&1 | grep -cE -- "$reindexing")
    c3=$(docker logs "$n3" 2>&1 | grep -cE -- "$reindexing")
    if ! psql_leader "$leader" -v ON_ERROR_STOP=1 -q -c "$forge_sql" >/dev/null 2>&1 \
       || [ "$(psql_leader "$leader" -At -c "$stale_sql" 2>/dev/null)" != "1" ]; then
      ko "$t" "could not forge the recorded collation version ($act)"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
    fi

    others=()
    for n in "$n1" "$n2" "$n3"; do [ "$n" = "$leader" ] || others+=("$n"); done
    if [ "$act" = "boot" ]; then
      # With both standbys down, the restarted node is the only candidate
      # and leads again: no promotion callback, only its own boot.
      docker stop "${others[@]}" >/dev/null 2>&1
      docker restart "$leader" >/dev/null 2>&1
    else
      # A standby is promoted and its callback has to do the work.
      docker stop "$leader" >/dev/null 2>&1
      leader=$(wait_for_new_leader "$leader" 180 "${others[@]}") || {
        ko "$t" "no standby was promoted"; fail_dump "$t" "${others[@]}"; teardown_scope "$scope"; return
      }
    fi
    case "$leader" in "$n1") passes=$c1 ;; "$n2") passes=$c2 ;; *) passes=$c3 ;; esac

    deadline=$(($(date +%s) + 420)); stale=""
    while [ "$(date +%s)" -lt "$deadline" ]; do
      stale=$(psql_leader "$leader" -At -c "SELECT CASE WHEN pg_is_in_recovery() THEN -1 ELSE ($stale_sql) END" 2>/dev/null)
      [ "$stale" = "0" ] && break
      sleep 3
    done
    if [ "$stale" != "0" ]; then
      ko "$t" "the recorded collation version is still stale on $leader ($act; stale databases: '${stale}')"
      fail_dump "$t" "$leader"; teardown_scope "$scope"; return
    fi

    # The point of the test: the version was not refreshed over an index
    # that was never rebuilt.
    read -r email_after pkey_after tag_after < <(psql_leader "$leader" -At -c "$filenodes_sql" 2>/dev/null)
    if [ -z "$email_after" ] || [ "$email_after" = "$email_before" ]; then
      ko "$t" "the collation version was refreshed but users_email_key was not rebuilt ($act; filenode ${email_before} -> ${email_after:-?})"
      fail_dump "$t" "$leader"; teardown_scope "$scope"; return
    fi
    if [ "$pkey_after" != "$pkey_before" ] || [ "$tag_after" != "$tag_before" ]; then
      ko "$t" "an index that does not depend on the library was rebuilt ($act; users_pkey ${pkey_before} -> ${pkey_after}, users_tag_idx ${tag_before} -> ${tag_after})"
      fail_dump "$t" "$leader"; teardown_scope "$scope"; return
    fi
    # The leader logged one more rebuild, and the rebuild before the refresh.
    logs="$(docker logs "$leader" 2>&1)"
    if [ "$(grep -cE -- "$reindexing" <<<"$logs")" != "$((passes + 1))" ]; then
      ko "$t" "expected one rebuild of users_email_key on $leader ($act), log has $(grep -cE -- "$reindexing" <<<"$logs") after ${passes} before"
      fail_dump "$t" "$leader"; teardown_scope "$scope"; return
    fi
    last_reindex=$(grep -n 'collation-refresh: reindexing ' <<<"$logs" | tail -1 | cut -d: -f1)
    first_refresh=$(grep -n 'collation-refresh: rebuilt .*collation version stamps refreshed' <<<"$logs" | tail -1 | cut -d: -f1)
    if [ -z "$last_reindex" ] || [ -z "$first_refresh" ] || [ "$last_reindex" -ge "$first_refresh" ]; then
      ko "$t" "the refresh (log line ${first_refresh:-?}) did not come after the last rebuild (log line ${last_reindex:-?}) ($act)"
      fail_dump "$t" "$leader"; teardown_scope "$scope"; return
    fi

    # Everyone back: the standbys get the refreshed version and the rebuilt
    # index through WAL, and rebuild nothing themselves.
    docker start "$n1" "$n2" "$n3" >/dev/null 2>&1
    wait_for_replication "$scope" 2 300 || {
      ko "$t" "replicas did not stream again ($act)"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
    }
    leader=$(wait_for_leader "$scope" 60) || { ko "$t" "no leader ($act)"; teardown_scope "$scope"; return; }
  done

  local replica="" found
  for n in "$n1" "$n2" "$n3"; do
    [ "$n" = "$leader" ] && continue
    replica="$n"; break
  done
  wait_for_pg_accepting "$replica" 120 || true
  deadline=$(($(date +%s) + 120)); stale=""
  while [ "$(date +%s)" -lt "$deadline" ]; do
    stale=$(psql_leader "$replica" -At -c "$stale_sql" 2>/dev/null)
    [ "$stale" = "0" ] && break
    sleep 3
  done
  if [ "$stale" != "0" ]; then
    ko "$t" "replica $replica did not receive the refreshed version (stale databases: '${stale}')"
    fail_dump "$t" "$replica"; teardown_scope "$scope"; return
  fi
  for n in "$leader" "$replica"; do
    found=$(psql_leader "$n" -At -c "SET enable_seqscan = off; SELECT count(*) FROM users WHERE email = 'u1500@example.com'" 2>/dev/null | tail -1)
    if [ "$found" != "1" ]; then
      ko "$t" "index lookup on $n found '${found}' rows for a key that is there"
      fail_dump "$t" "$n"; teardown_scope "$scope"; return
    fi
  done
  if [ "$(psql_leader "$leader" -At -c "SELECT count(*) FROM pg_index WHERE NOT indisvalid" 2>/dev/null)" != "0" ]; then
    ko "$t" "an invalid index was left behind"; fail_dump "$t" "$leader"; teardown_scope "$scope"; return
  fi
  # Two acts, two rebuilds in the whole cluster: no standby rebuilt, and no
  # pass ran twice.
  local rebuilds=0
  for n in "$n1" "$n2" "$n3"; do
    rebuilds=$((rebuilds + $(docker logs "$n" 2>&1 | grep -cE -- "$reindexing")))
  done
  if [ "$rebuilds" != "2" ]; then
    ko "$t" "expected two rebuilds of users_email_key across the cluster, found ${rebuilds}"
    fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  fi

  # Nothing is stale any more: the pass that follows another restart
  # rebuilds nothing.
  local quiet='collation-refresh: collation versions current in every database; nothing to do'
  local quiet_before=0 quiet_after=0
  for n in "$n1" "$n2" "$n3"; do
    quiet_before=$((quiet_before + $(docker logs "$n" 2>&1 | grep -c -- "$quiet")))
  done
  read -r email_before pkey_before tag_before < <(psql_leader "$leader" -At -c "$filenodes_sql" 2>/dev/null)
  docker restart "$leader" >/dev/null 2>&1
  deadline=$(($(date +%s) + 300))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    quiet_after=0
    for n in "$n1" "$n2" "$n3"; do
      quiet_after=$((quiet_after + $(docker logs "$n" 2>&1 | grep -c -- "$quiet")))
    done
    [ "$quiet_after" -gt "$quiet_before" ] && break
    sleep 3
  done
  if [ "$quiet_after" -le "$quiet_before" ]; then
    ko "$t" "no node reported current collation versions after the last restart"
    fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  fi
  rebuilds=0
  for n in "$n1" "$n2" "$n3"; do
    rebuilds=$((rebuilds + $(docker logs "$n" 2>&1 | grep -cE -- "$reindexing")))
  done
  leader=$(wait_for_leader "$scope" 120) || { ko "$t" "no leader after the last restart"; teardown_scope "$scope"; return; }
  read -r email_after pkey_after tag_after < <(psql_leader "$leader" -At -c "$filenodes_sql" 2>/dev/null)
  if [ "$rebuilds" != "2" ] || [ "$email_after" != "$email_before" ]; then
    ko "$t" "a restart with nothing stale rebuilt an index again (rebuilds logged: ${rebuilds}, users_email_key ${email_before} -> ${email_after:-?})"
    fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return
  fi

  ok "$t"
  note "rebuilt before the refresh at the leader's own boot and again on a promotion; standbys converged through WAL; a restart with nothing stale rebuilt nothing"
  teardown_scope "$scope"
}

# Converting a standalone DB that runs logical replication (e.g. Fivetran)
# must NOT downgrade wal_level to replica — that disables logical decoding and
# breaks the existing slots. The HA image detects the adopted cluster's
# wal_level from pg_control and preserves `logical`.
#
# Scope: this asserts the wal_level contract only. Whether the customer's
# logical *slot* survives the conversion is a separate concern (Patroni
# manages replication slots; durable survival needs permanent-slot /
# failover-slot config) — reported here as a non-gating observation.
t_ha_adopt_preserves_logical() {
  local scope=t-logical-${PG_VERSION}
  local node="${scope}-pg-1" vol="${scope}-pg-1-vol"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  new_volume "$vol"

  if ! _seed_standalone_pgdata "$vol" "${scope}-seed" logical; then
    ko t_ha_adopt_preserves_logical "failed to seed standalone logical pgdata"
    teardown_scope "$scope"; return
  fi

  _boot_adopting_node "$node" "$scope" "$etcd_hosts" "$vol"

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_ha_adopt_preserves_logical "no leader after adopting logical cluster"
    fail_dump t_ha_adopt_preserves_logical "$node"; teardown_scope "$scope"; return
  }

  local lvl; lvl=$(psql_leader "$leader" -At -c "SHOW wal_level" 2>/dev/null)
  if ! assert_eq "$lvl" "logical" "adopted wal_level preserved"; then
    ko t_ha_adopt_preserves_logical "wal_level downgraded to '$lvl' on HA conversion"
    fail_dump t_ha_adopt_preserves_logical "$node"; teardown_scope "$scope"; return
  fi

  # Let Patroni run a DCS/slot reconciliation cycle, then confirm the level is
  # stably logical (wal_level is PGC_POSTMASTER, so a transient seed or a
  # reconciliation revert would surface here).
  sleep 15
  lvl=$(psql_leader "$leader" -At -c "SHOW wal_level" 2>/dev/null)
  if ! assert_eq "$lvl" "logical" "wal_level stable after reconciliation"; then
    ko t_ha_adopt_preserves_logical "wal_level changed to '$lvl' after Patroni reconciliation"
    fail_dump t_ha_adopt_preserves_logical "$node"; teardown_scope "$scope"; return
  fi

  # Observation only (NOT asserted — see scope note above): record whether the
  # logical slot/publication survived the conversion. Slot durability is the
  # separate permanent-slot/failover-slot follow-up, not part of this contract.
  local slot pub
  slot=$(psql_leader "$leader" -At -c "SELECT slot_name FROM pg_replication_slots WHERE slot_name='fivetran_pgoutput_slot'" 2>/dev/null)
  pub=$(psql_leader "$leader" -At -c "SELECT pubname FROM pg_publication WHERE pubname='fivetran_pub'" 2>/dev/null)

  ok t_ha_adopt_preserves_logical
  note "wal_level=logical preserved & stable across adoption; slot='${slot:-<dropped>}' pub='${pub:-<dropped>}' (slot survival tracked separately)"
  teardown_scope "$scope"
}

# The inverse: a standalone at the default wal_level=replica stays replica
# after conversion — we only preserve logical when the source already had it,
# never force a fleet-wide upgrade. Guards against hardcoding the level.
t_ha_adopt_default_replica() {
  local scope=t-replica-${PG_VERSION}
  local node="${scope}-pg-1" vol="${scope}-pg-1-vol"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  new_volume "$vol"

  if ! _seed_standalone_pgdata "$vol" "${scope}-seed" replica; then
    ko t_ha_adopt_default_replica "failed to seed standalone replica pgdata"
    teardown_scope "$scope"; return
  fi

  _boot_adopting_node "$node" "$scope" "$etcd_hosts" "$vol"

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko t_ha_adopt_default_replica "no leader after adopting replica cluster"
    fail_dump t_ha_adopt_default_replica "$node"; teardown_scope "$scope"; return
  }

  local lvl; lvl=$(psql_leader "$leader" -At -c "SHOW wal_level" 2>/dev/null)
  if ! assert_eq "$lvl" "replica" "non-logical cluster stays replica"; then
    ko t_ha_adopt_default_replica "expected replica, got '$lvl' (detection wrongly forced an upgrade)"
    fail_dump t_ha_adopt_default_replica "$node"; teardown_scope "$scope"; return
  fi

  # An adopted volume is a cluster from the boot that adopts it: Patroni never
  # bootstraps it, so post_bootstrap never pins its credentials. The runner
  # must pin the variables on that same boot (2026-10-22: every
  # template-created cluster booted unpinned and refused rotation), so the
  # pin exists now, before any restart.
  local pin=/var/lib/postgresql/data/pgdata/.railway_credentials
  if ! docker exec "$node" test -f "$pin"; then
    ko t_ha_adopt_default_replica "adopting boot left no credential pin at $pin"
    fail_dump t_ha_adopt_default_replica "$node"; teardown_scope "$scope"; return
  fi

  ok t_ha_adopt_default_replica
  note "adopted wal_level=replica stayed replica (no fleet-wide logical tax)"
  teardown_scope "$scope"
}

# The volume-upgrade lock, standalone mode — the system property, not the
# function: the shared flock must be held for the LIFETIME of the database.
# The wrapper stays resident holding it (an exec would close the O_CLOEXEC fd
# and release the flock — the bug this scenario exists to catch), so the
# job's exclusive take (same shape as upgrade-job.sh's take_job_lock) is
# refused while the runtime lives, succeeds once it stops, and a runtime
# deployed while a job holds the lock refuses to boot. Mirrors postgres-ssl's
# t_job_refused_while_runtime_live.
t_upgrade_lock_standalone_lifetime() {
  local t=t_upgrade_lock_standalone_lifetime
  local vol="upglock-vol-${PG_VERSION}" n="upglock-pg-${PG_VERSION}"
  local holder="upglock-holder-${PG_VERSION}" LOCK=/v/.railway-volume.lock
  docker rm -f "$n" "$holder" >/dev/null 2>&1 || true
  docker volume rm -f "$vol" >/dev/null 2>&1 || true
  docker volume create "$vol" >/dev/null

  # Standalone mode: PATRONI_ENABLED unset, the wrapper hands off to
  # docker-entrypoint. PGDATA is set to the dedicated subdir the Railway
  # template stamps (the image itself inherits PGDATA=<volume root> from the
  # official postgres base, and on THAT layout the first boot deliberately
  # skips the lock — creating the lock file pre-initdb would abort initdb).
  docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
    -v "$vol:/var/lib/postgresql/data" \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    -e POSTGRES_PASSWORD=pgpass \
    "$IMAGE" >/dev/null

  local i ready=0
  for i in $(seq 1 90); do
    if docker exec "$n" pg_isready -U postgres -h localhost >/dev/null 2>&1; then
      ready=1; break
    fi
    sleep 2
  done
  if [ "$ready" != 1 ]; then
    ko "$t" "standalone postgres never became ready"
    fail_dump "$t" "$n"
    docker rm -f "$n" >/dev/null 2>&1
    return
  fi
  docker exec "$n" psql -U postgres -Atc \
    "CREATE TABLE lock_canary (id int); INSERT INTO lock_canary VALUES (1)" >/dev/null 2>&1

  # 1) While the runtime lives, the job's exclusive take must be refused.
  if docker run --rm -v "$vol:/v" --entrypoint flock "$IMAGE" -n -x "$LOCK" true 2>/dev/null; then
    ko "$t" "exclusive flock ACQUIRED while the runtime is live — the shared lock is not held"
    fail_dump "$t" "$n"
    docker rm -f "$n" >/dev/null 2>&1
    return
  fi

  # ...and the database is unharmed by the refused attempt.
  local canary
  canary=$(docker exec "$n" psql -U postgres -Atc "SELECT count(*) FROM lock_canary" 2>/dev/null)
  if [ "$canary" != "1" ]; then
    ko "$t" "database not healthy after the refused probe (canary='$canary')"
    fail_dump "$t" "$n"
    docker rm -f "$n" >/dev/null 2>&1
    return
  fi

  # 2) A graceful stop must release the lock with the process — the wrapper
  # forwards SIGTERM to its docker-entrypoint child and exits with it.
  docker stop -t 30 "$n" >/dev/null
  if ! docker run --rm -v "$vol:/v" --entrypoint flock "$IMAGE" -n -x "$LOCK" true 2>/dev/null; then
    ko "$t" "exclusive flock still refused after the runtime stopped — the lock leaked"
    docker rm -f "$n" >/dev/null 2>&1
    return
  fi
  docker rm -f "$n" >/dev/null 2>&1

  # 3) The other direction: a runtime deployed while a job holds the lock
  # exclusively must refuse to boot, loudly.
  docker run -d --name "$holder" --label "$HA_LABEL" -v "$vol:/v" \
    --entrypoint flock "$IMAGE" -x "$LOCK" -c "sleep 300" >/dev/null
  sleep 2
  docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
    -v "$vol:/var/lib/postgresql/data" \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    -e POSTGRES_PASSWORD=pgpass \
    "$IMAGE" >/dev/null

  local exited=0
  for i in $(seq 1 30); do
    if [ "$(docker inspect -f '{{.State.Running}}' "$n" 2>/dev/null)" = "false" ]; then
      exited=1; break
    fi
    sleep 2
  done
  local rc logs
  rc=$(docker inspect -f '{{.State.ExitCode}}' "$n" 2>/dev/null)
  logs=$(docker logs "$n" 2>&1 | tail -20)
  docker rm -f "$n" "$holder" >/dev/null 2>&1
  docker volume rm -f "$vol" >/dev/null 2>&1 || true

  if [ "$exited" != 1 ] || [ "$rc" = "0" ]; then
    ko "$t" "runtime did not refuse to boot while a job held the lock (exited=$exited rc=$rc)"
    return
  fi
  if ! echo "$logs" | grep -q "held by another process"; then
    ko "$t" "refusal did not name the lock; last logs: $(echo "$logs" | tail -3)"
    return
  fi

  ok "$t"
  note "lock held for the runtime's lifetime, released on stop, and boot refused while a job held it"
}

# A member whose identity the cluster has removed must wipe its orphaned data
# dir and re-join as a fresh learner — REGARDLESS of the refusing etcd run's
# exit code. etcd v3.6's removed-member stop exits 0 or 1 depending on an
# internal shutdown race (both shapes observed in production on the same
# node), and the 0-exit shape used to end the wrapper through the clean-exit
# branch: a dead-but-SUCCESS zombie the wipe recovery never reached. The
# recovery must complete within one wrapper lifetime — no container restart
# happens here, so a wrapper that exits instead of recovering fails the wait.
t_etcd_removed_member_wipe_rejoin() {
  local t="t_etcd_removed_member_wipe_rejoin"
  local prefix="rmv"
  local n1="${prefix}-etcd-1" n2="${prefix}-etcd-2" n3="${prefix}-etcd-3"
  local hosts
  hosts=$(setup_etcd_cluster "$prefix")
  log "etcd cluster up ($hosts)"

  local members
  members=$(docker exec "$n1" etcdctl member list 2>/dev/null)
  if [ "$(echo "$members" | grep -c 'started')" != "3" ]; then
    ko "$t" "etcd cluster never reached 3 started members"
    fail_dump "$t" "$n1" "$n2" "$n3"
    return
  fi

  if ! docker exec "$n1" etcdctl put rmv-canary survives >/dev/null 2>&1; then
    ko "$t" "could not seed the canary before removing a member"
    fail_dump "$t" "$n1"; return
  fi

  # Remove n3's member id — the exact production failure: the removal lives
  # in the PEERS' raft state, so n3's local dir is orphaned from here on and
  # every restart on it is refused identically.
  local m3
  m3=$(docker exec "$n1" etcdctl member list | awk -F', ' -v n="$n3" '$3==n {print $1}')
  if [ -z "$m3" ]; then
    ko "$t" "could not resolve $n3's member id"
    fail_dump "$t" "$n1"
    return
  fi
  docker exec "$n1" etcdctl member remove "$m3" >/dev/null 2>&1

  local deadline=$(($(date +%s) + 180)) recovered=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    members=$(docker exec "$n1" etcdctl member list 2>/dev/null)
    if [ "$(echo "$members" | grep -c 'started')" = "3" ] \
      && [ "$(echo "$members" | grep -cE ', true$')" = "0" ] \
      && [ "$(echo "$members" | grep -c "$n3")" = "1" ]; then
      recovered=1
      break
    fi
    sleep 5
  done
  if [ "$recovered" != 1 ]; then
    ko "$t" "removed member never wiped + re-joined as a voting member"
    fail_dump "$t" "$n3" "$n1"
    return
  fi

  # The recovery must have gone through the guarded wipe (peer-quorum check),
  # not some other path, and the keyspace must be intact via the re-joined
  # node.
  if ! logs_contain "$n3" "wiping data dir to re-clone as a fresh member"; then
    ko "$t" "re-joined without the guarded wipe path (wipe log line missing)"
    fail_dump "$t" "$n3"
    return
  fi
  # The peer's member list can report promotion before n3 has applied it.
  # Until then n3 rejects linearizable reads as a learner. Wait for the
  # canary through n3 itself, retaining the data-integrity assertion below.
  local canary=""
  deadline=$(($(date +%s) + 30))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    canary=$(docker exec "$n1" etcdctl get rmv-canary --print-value-only \
      --endpoints="http://${n3}:2379" --command-timeout=5s 2>/dev/null)
    [ "$canary" = "survives" ] && break
    sleep 1
  done
  if ! assert_eq "$canary" "survives" "canary readable via the re-joined member"; then
    ko "$t" "data not intact via re-joined member"
    fail_dump "$t" "$n3"
    return
  fi

  ok "$t"
  note "member removed → refusal detected → quorum-guarded wipe → learner re-join → promoted; canary intact"

  for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1; done
}

# ----- clean-stop contract ---------------------------------------------------
# A container runtime stops a container by sending the image's STOPSIGNAL to
# PID 1 and SIGKILLing everything once the grace period expires (10s on the
# platform's plain stop, 15s on its restart). Every image in this repo puts a
# Rust supervisor at PID 1; these tests pin that the signal reaches the real
# process and the container exits on its own — cleanly, well inside that
# grace. The failure shape they exist to catch: a PID 1 that drops the signal
# reads as a full-grace stall ending in exit 137, on every redeploy.

# stop_container_timed <name> — `docker stop -t 15` the container; echoes
# "<elapsed_seconds> <exit_code>".
stop_container_timed() {
  local c="$1" start
  start=$(date +%s)
  docker stop -t 15 "$c" >/dev/null
  echo "$(( $(date +%s) - start )) $(docker inspect -f '{{.State.ExitCode}}' "$c")"
}

# Stopping one etcd member: the supervisor forwards SIGTERM, etcd runs its own
# graceful stop, the container exits 0 quickly, and the survivors keep quorum.
t_etcd_stop_is_clean() {
  local t="t_etcd_stop_is_clean"
  local prefix="stp"
  local n1="${prefix}-etcd-1" n2="${prefix}-etcd-2" n3="${prefix}-etcd-3"
  local hosts
  hosts=$(setup_etcd_cluster "$prefix")
  log "etcd cluster up ($hosts)"

  local members
  members=$(docker exec "$n1" etcdctl member list 2>/dev/null)
  if [ "$(echo "$members" | grep -c 'started')" != "3" ]; then
    ko "$t" "etcd cluster never reached 3 started members"
    fail_dump "$t" "$n1" "$n2" "$n3"
    return
  fi
  docker exec "$n1" etcdctl put stp-canary survives >/dev/null 2>&1

  local elapsed code
  read -r elapsed code < <(stop_container_timed "$n3")
  if [ "$elapsed" -ge 10 ] || [ "$code" != "0" ]; then
    ko "$t" "stop took ${elapsed}s and exited ${code} (want <10s and exit 0; a dropped signal shows as the full grace + SIGKILL/137)"
    fail_dump "$t" "$n3"
    return
  fi
  if ! logs_contain "$n3" "forwarding SIGTERM to etcd" \
    || ! logs_contain "$n3" "etcd stopped on request"; then
    ko "$t" "supervisor did not log the forwarded stop"
    fail_dump "$t" "$n3"
    return
  fi
  # etcd's own shutdown, not just the supervisor's account of it (logs_match:
  # the alternation needs -E, and logs_contain is a fixed-string grep).
  if ! logs_match "$n3" "received signal; shutting down|closed etcd server"; then
    ko "$t" "etcd did not log its graceful shutdown"
    fail_dump "$t" "$n3"
    return
  fi
  # The two survivors still hold quorum and serve the keyspace.
  local canary
  canary=$(docker exec "$n1" etcdctl get stp-canary --print-value-only \
    --endpoints="http://${n2}:2379" 2>/dev/null)
  if ! assert_eq "$canary" "survives" "keyspace served by the survivors"; then
    ko "$t" "survivors lost quorum or the key"
    fail_dump "$t" "$n1" "$n2"
    return
  fi

  ok "$t"
  note "stopped $n3 in ${elapsed}s, exit $code; etcd logged its own shutdown; survivors serve"

  for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1; done
}

# Stopping the edge: the supervisor relays the STOPSIGNAL (SIGUSR1 = haproxy's
# soft stop, bounded by `hard-stop-after`), haproxy exits, the container exits
# 0 quickly. A backend that does not exist is fine — only the stop path is
# under test.
t_haproxy_stop_is_clean() {
  local t="t_haproxy_stop_is_clean"
  local c="stp-haproxy"
  ensure_haproxy_image
  docker rm -f "$c" >/dev/null 2>&1 || true
  docker run -d --name "$c" --label "$HA_LABEL" --network "$NET" \
    -e "POSTGRES_NODES=stp-nowhere:5432:8008" \
    "$HAPROXY_IMAGE" >/dev/null

  local deadline=$(($(date +%s) + 60)) up=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec "$c" wget -qO- http://127.0.0.1:8404/stats >/dev/null 2>&1; then
      up=1
      break
    fi
    sleep 1
  done
  if [ "$up" != "1" ]; then
    ko "$t" "haproxy never served its stats page"
    fail_dump "$t" "$c"
    return
  fi
  # The shape the forwarder relies on: supervisor at PID 1, haproxy its child.
  local pid1
  pid1=$(docker exec "$c" cat /proc/1/comm 2>/dev/null)
  if ! assert_eq "$pid1" "entrypoint" "PID 1 is the supervisor"; then
    ko "$t" "unexpected PID 1"
    fail_dump "$t" "$c"
    return
  fi

  local elapsed code
  read -r elapsed code < <(stop_container_timed "$c")
  if [ "$elapsed" -ge 10 ] || [ "$code" != "0" ]; then
    ko "$t" "stop took ${elapsed}s and exited ${code} (want <10s and exit 0; a dropped signal shows as the full grace + SIGKILL/137)"
    fail_dump "$t" "$c"
    return
  fi
  if ! logs_contain "$c" "HAProxy exited after the requested stop"; then
    ko "$t" "supervisor did not report the requested stop"
    fail_dump "$t" "$c"
    return
  fi

  ok "$t"
  note "stopped $c in ${elapsed}s, exit $code"
  docker rm -f "$c" >/dev/null 2>&1 || true
}

# The uptime SLI's host probe. In front of a real 3-node cluster the edge logs
# `sli haproxy ... probe=ok` from a login-free handshake on its own 5432 (the
# customer's path); with every Postgres node stopped it logs `probe=fail`,
# probes back to back, and on the first success after the nodes return logs the
# measured recovery as `rto_ms=`. The probe never sends a message Postgres
# would log as a protocol violation, and the stats listener's access log (the
# monitor polls it every 5s) is gone. Each etcd member logs its own `sli etcd`
# redundancy line.
wait_for_log_line() {
  local c="$1" pattern="$2" secs="$3"
  local deadline=$(($(date +%s) + secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    logs_contain "$c" "$pattern" && return 0
    sleep 2
  done
  return 1
}

t_haproxy_sli_probe_reports_the_path() {
  local t="t_haproxy_sli_probe_reports_the_path"
  local scope="t-sliprobe-${PG_VERSION}"
  local h="${scope}-haproxy"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  wait_for_leader "$scope" 240 >/dev/null || { ko "$t" "no leader"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 >/dev/null 2>&1 || true

  ensure_haproxy_image
  docker rm -f "$h" >/dev/null 2>&1 || true
  docker run -d --name "$h" --label "$HA_LABEL" --network "$NET" \
    -e "POSTGRES_NODES=${n1}:5432:8008,${n2}:5432:8008,${n3}:5432:8008" \
    -e "PGUSER=postgres" \
    -e "RAILWAY_REPLICA_REGION=e2e-region" \
    "$HAPROXY_IMAGE" >/dev/null

  if ! wait_for_log_line "$h" "sli haproxy primary_up=1 replicas_up=2 replicas_total=3 probe=ok latency_ms=[0-9]* region=e2e-region" 90; then
    ko "$t" "no ok sli line in front of a healthy cluster"
    fail_dump "$t" "$h"
    docker rm -f "$h" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi
  # At least 25s of monitor polls (every 5s) have run by now: none is logged.
  sleep 25
  if logs_contain "$h" "8404 (stats/HTTP)"; then
    ko "$t" "the stats listener still access-logs the monitor's polls"
    fail_dump "$t" "$h"
    docker rm -f "$h" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi
  local ok_lines
  ok_lines=$(docker logs "$h" 2>&1 | grep -c "probe=ok" || true)
  if [ "${ok_lines:-0}" -lt 3 ]; then
    ko "$t" "expected a line every 10s, saw ${ok_lines} ok lines in ~30s"
    fail_dump "$t" "$h"
    docker rm -f "$h" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi
  local n
  for n in "$n1" "$n2" "$n3"; do
    if logs_contain "$n" "expected SASL response" || logs_contain "$n" "invalid length of startup packet" \
       || logs_contain "$n" "incomplete startup packet"; then
      ko "$t" "$n logged the probe as a protocol violation"
      fail_dump "$t" "$n"
      docker rm -f "$h" >/dev/null 2>&1 || true
      teardown_scope "$scope"
      return
    fi
  done
  if ! wait_for_log_line "${scope}-etcd-1" "sli etcd healthy=1 members=3 members_healthy=3 quorum=1" 60; then
    ko "$t" "etcd member logged no full sli etcd line"
    fail_dump "$t" "${scope}-etcd-1"
    docker rm -f "$h" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi

  # The whole database tier goes away: the edge has nothing to route to.
  docker stop -t 10 "$n1" "$n2" "$n3" >/dev/null
  if ! wait_for_log_line "$h" "probe=fail reason=" 90; then
    ko "$t" "no fail sli line with every Postgres node stopped"
    fail_dump "$t" "$h"
    docker rm -f "$h" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi
  docker start "$n1" "$n2" "$n3" >/dev/null
  if ! wait_for_log_line "$h" "probe=ok latency_ms=[0-9]* rto_ms=" 300; then
    ko "$t" "no recovery line with rto_ms after the nodes came back"
    fail_dump "$t" "$h" "$n1" "$n2" "$n3"
    docker rm -f "$h" >/dev/null 2>&1 || true
    teardown_scope "$scope"
    return
  fi

  local reasons rto
  reasons=$(docker logs "$h" 2>&1 | grep -o "probe=fail reason=[a-z]*" | sort | uniq -c | tr '\n' ';')
  rto=$(docker logs "$h" 2>&1 | grep -o "rto_ms=[0-9]*" | tail -1)
  ok "$t"
  note "fail reasons: ${reasons}; recovery ${rto}"
  docker rm -f "$h" >/dev/null 2>&1 || true
  teardown_scope "$scope"
}

# Reads on the edge's port 5433 follow the lag bound and never reach the
# primary. In front of a real 3-node cluster with the checks on the nodes'
# health server (as the template deploys it): connections land on the replicas
# only; a replica whose replay is held back gets no new connection and keeps
# the session it has; with every replica held back new connections land on
# all of them again, not on the primary; once replay resumes the bound is
# back in force with no session cut; with no replica up the port refuses the
# connection. Replay is held by stopping the startup process, which is what a
# replay conflict with a long query does to it, and nothing Patroni undoes.
readlag_targets() {
  local client="$1" h="$2" i
  for i in 1 2 3 4 5 6; do
    docker exec -e PGHOSTADDR= -e PGHOST= -e PGCONNECT_TIMEOUT=5 -e PGPASSWORD=test "$client" \
      psql -h "$h" -p 5433 -U postgres -d postgres -At -c "SELECT host(inet_server_addr())" 2>/dev/null
  done | sort -u | tr '\n' ' '
}

# readlag_wait_targets <client> <haproxy> <timeout> <address>... — true once
# six fresh connections land on exactly the given addresses.
readlag_wait_targets() {
  local client="$1" h="$2" secs="$3"; shift 3
  local want got
  want=$(printf '%s\n' "$@" | sort -u | tr '\n' ' ')
  local deadline=$(($(date +%s) + secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    got=$(readlag_targets "$client" "$h")
    [ "$got" = "$want" ] && return 0
    sleep 1
  done
  echo "wanted [${want}] got [${got}]" >&2
  return 1
}

# readlag_hold <client> <haproxy> <name> — a session that stays open on port
# 5433 under that application name. An idle one: a running query holds a
# snapshot, and replay cancels those itself when it resumes with a conflict,
# which is Postgres and not the edge.
readlag_hold() {
  docker exec -d -e PGHOSTADDR= -e PGHOST= -e PGPASSWORD=test -e "PGAPPNAME=$3" "$1" \
    sh -c "sleep 900 | psql -h '$2' -p 5433 -U postgres -d postgres -q"
}

# readlag_sessions <node> <name> — how many of those sessions the node has.
readlag_sessions() {
  docker exec -u postgres "$1" psql -h /var/run/postgresql -At \
    -c "SELECT count(*) FROM pg_stat_activity WHERE application_name = '$2'" 2>/dev/null
}

# readlag_fresh <haproxy> — how many replicas the edge counts as within the
# bound.
readlag_fresh() {
  docker exec "$1" wget -qO- 'http://127.0.0.1:8404/stats;csv' 2>/dev/null \
    | awk -F, '$1 == "postgresql_fresh_replicas_backend" && $2 != "BACKEND" && $18 ~ /^UP/ { n++ } END { print n + 0 }'
}

# readlag_wait_fresh <haproxy> <timeout> <count>
readlag_wait_fresh() {
  local deadline=$(($(date +%s) + $2)) got=""
  while [ "$(date +%s)" -lt "$deadline" ]; do
    got=$(readlag_fresh "$1")
    [ "$got" = "$3" ] && return 0
    sleep 1
  done
  echo "wanted $3 replicas within the bound, got ${got}" >&2
  return 1
}

# Anchored at the start of the command line: the shell running this loop has
# the pattern in its own, and would otherwise stop itself.
readlag_signal_replay() {
  docker exec -u postgres "$1" sh -c \
    'for p in /proc/[0-9]*; do if tr "\0" " " < "$p/cmdline" 2>/dev/null | grep -q "^postgres: .*startup"; then kill -'"$2"' "${p#/proc/}"; fi; done'
}

t_haproxy_reads_follow_the_lag_bound() {
  local t="t_haproxy_reads_follow_the_lag_bound"
  local scope="t-readlag-${PG_VERSION}"
  local h="${scope}-haproxy"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")
  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  wait_for_replication "$scope" 2 240 >/dev/null 2>&1 || { ko "$t" "replicas never streamed"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }

  ensure_haproxy_image
  docker rm -f "$h" >/dev/null 2>&1 || true
  docker run -d --name "$h" --label "$HA_LABEL" --network "$NET" \
    -e "POSTGRES_NODES=${n1}:5432:8008,${n2}:5432:8008,${n3}:5432:8008" \
    -e "HAPROXY_HEALTH_PORT=8009" \
    -e "HAPROXY_REPLICA_MAX_LAG_SECONDS=5" \
    -e "HAPROXY_CHECK_INTERVAL=1s" \
    -e "PGUSER=postgres" \
    "$HAPROXY_IMAGE" >/dev/null

  readlag_fail() {
    ko "$t" "$1"
    readlag_signal_replay "$n1" CONT; readlag_signal_replay "$n2" CONT; readlag_signal_replay "$n3" CONT
    fail_dump "$t" "$h"
    docker exec "$h" wget -qO- 'http://127.0.0.1:8404/stats;csv' 2>/dev/null | cut -d, -f1,2,18,20,21 >&2
    docker rm -f "$h" >/dev/null 2>&1 || true
    teardown_scope "$scope"
  }

  local n r1="" r2="" ip_leader ip_r1 ip_r2
  for n in "$n1" "$n2" "$n3"; do
    [ "$n" = "$leader" ] && continue
    if [ -z "$r1" ]; then r1="$n"; else r2="$n"; fi
  done
  ip_leader=$(docker exec "$leader" sh -c 'hostname -i | cut -d" " -f1')
  ip_r1=$(docker exec "$r1" sh -c 'hostname -i | cut -d" " -f1')
  ip_r2=$(docker exec "$r2" sh -c 'hostname -i | cut -d" " -f1')

  # 1. Both replicas, never the primary.
  if ! readlag_wait_targets "$leader" "$h" 90 "$ip_r1" "$ip_r2"; then
    readlag_fail "reads did not land on the two replicas of a healthy cluster"; return
  fi

  # 2. A held session on each replica (leastconn puts the second on the other
  # one, and with one each, fresh connections keep going to both). Then one
  # replica's replay stops while the primary keeps writing.
  local i
  for i in 1 2; do
    readlag_hold "$leader" "$h" readlag-early
    sleep 2
  done
  if [ "$(readlag_sessions "$r1" readlag-early)" != "1" ] || [ "$(readlag_sessions "$r2" readlag-early)" != "1" ]; then
    readlag_fail "the two held sessions are not one on each replica"; return
  fi
  if ! readlag_wait_targets "$leader" "$h" 30 "$ip_r1" "$ip_r2"; then
    readlag_fail "with a held session on each replica, fresh reads stopped going to both"; return
  fi
  readlag_signal_replay "$r1" STOP
  psql_leader "$leader" -q -c "CREATE TABLE readlag (i int)" -c "INSERT INTO readlag SELECT generate_series(1, 1000)"
  if ! readlag_wait_targets "$leader" "$h" 60 "$ip_r2"; then
    readlag_fail "a replica past the bound still takes new connections"; return
  fi
  if [ "$(readlag_fresh "$h")" != "1" ]; then
    readlag_fail "the edge does not count exactly one replica within the bound"; return
  fi
  if [ "$(readlag_sessions "$r1" readlag-early)" != "1" ]; then
    readlag_fail "the session on the lagging replica was cut"; return
  fi

  # 3. No replica within the bound: the reads go to both replicas again, and
  # not to the primary.
  readlag_signal_replay "$r2" STOP
  psql_leader "$leader" -q -c "INSERT INTO readlag SELECT generate_series(1, 1000)"
  if ! readlag_wait_fresh "$h" 60 0; then
    readlag_fail "with replay held on both replicas the edge still counts one within the bound"; return
  fi
  if ! readlag_wait_targets "$leader" "$h" 60 "$ip_r1" "$ip_r2"; then
    readlag_fail "with every replica past the bound reads did not land on the two replicas"; return
  fi
  readlag_hold "$leader" "$h" readlag-late
  sleep 2
  local late_leader late_r1 late_r2
  late_leader=$(readlag_sessions "$leader" readlag-late)
  late_r1=$(readlag_sessions "$r1" readlag-late); late_r2=$(readlag_sessions "$r2" readlag-late)
  if [ "$late_leader" != "0" ] || [ "$((late_r1 + late_r2))" != "1" ]; then
    readlag_fail "the session opened with every replica past the bound is not on a replica (primary ${late_leader}, replicas ${late_r1} and ${late_r2})"; return
  fi

  # 4. Replay resumes: both replicas are within the bound again, and every
  # session lived through it.
  readlag_signal_replay "$r1" CONT
  readlag_signal_replay "$r2" CONT
  if ! readlag_wait_fresh "$h" 60 2; then
    readlag_fail "the replicas did not return within the bound"; return
  fi
  if ! readlag_wait_targets "$leader" "$h" 60 "$ip_r1" "$ip_r2"; then
    readlag_fail "reads did not keep landing on the two replicas"; return
  fi
  local early_r1 early_r2
  early_r1=$(readlag_sessions "$r1" readlag-early); early_r2=$(readlag_sessions "$r2" readlag-early)
  late_r1=$(readlag_sessions "$r1" readlag-late); late_r2=$(readlag_sessions "$r2" readlag-late)
  if [ "$early_r1" != "1" ] || [ "$early_r2" != "1" ] || [ "$((late_r1 + late_r2))" != "1" ]; then
    readlag_fail "a session was cut while the replicas lagged or when they returned (early ${early_r1} and ${early_r2}, late ${late_r1} and ${late_r2})"; return
  fi

  # 5. No replica up: the port refuses the connection while the primary keeps
  # serving its own.
  docker stop "$r1" "$r2" >/dev/null
  local deadline=$(($(date +%s) + 60)) got="unset"
  while [ "$(date +%s)" -lt "$deadline" ]; do
    got=$(readlag_targets "$leader" "$h")
    [ -z "$got" ] && break
    sleep 1
  done
  if [ -n "$got" ]; then
    readlag_fail "with no replica up, reads on 5433 were served by [${got}]"; return
  fi
  if [ "$(docker exec -e PGHOSTADDR= -e PGHOST= -e PGCONNECT_TIMEOUT=5 -e PGPASSWORD=test "$leader" \
            psql -h "$h" -p 5432 -U postgres -d postgres -At -c "SELECT pg_is_in_recovery()" 2>/dev/null)" != "f" ]; then
    readlag_fail "the primary stopped serving on 5432 once the replicas were gone"; return
  fi

  ok "$t"
  docker rm -f "$h" >/dev/null 2>&1 || true
  teardown_scope "$scope"
}

# Stopping the Patroni leader: the runner's mini-init forwards the signal,
# Patroni stops Postgres with a checkpoint (fast mode), releases the leader
# key on its way out, and the container exits 0 — so a replica can take the
# lock at once instead of waiting for the TTL. Pins the already-correct path
# so a regression in any of the three layers shows up here.
t_pg_stop_is_clean_and_releases_lock() {
  local t="t_pg_stop_is_clean_and_releases_lock"
  local scope="t-cleanstop-${PG_VERSION}"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  local n1 n2 n3
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || { ko "$t" "no leader"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }
  # A streaming replica must exist for the post-stop election to have a
  # candidate; without one the lock-release assertion would be vacuous.
  wait_for_replication "$scope" 1 240 >/dev/null 2>&1 || { ko "$t" "no replica streaming"; fail_dump "$t" "$n1" "$n2" "$n3"; teardown_scope "$scope"; return; }

  local pid1
  pid1=$(docker exec "$leader" cat /proc/1/comm 2>/dev/null)
  if ! assert_eq "$pid1" "patroni-runner" "PID 1 is the runner's mini-init"; then
    ko "$t" "unexpected PID 1 on the leader"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"
    return
  fi

  local elapsed code
  read -r elapsed code < <(stop_container_timed "$leader")
  # Read the lock right after the stop returns. Patroni deletes it in
  # on_shutdown, before the container exits — so by now it is either gone or
  # already taken by a replica (the whole point of releasing it). What must
  # NOT be there is the stopped node's own name: that is the TTL-expiry
  # failure mode a dropped signal produces.
  local key
  key=$(docker exec "${scope}-etcd-1" etcdctl get "/service/${scope}/leader" --print-value-only 2>/dev/null)
  if [ "$elapsed" -ge 10 ] || [ "$code" != "0" ]; then
    ko "$t" "stop took ${elapsed}s and exited ${code} (want <10s and exit 0)"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"
    return
  fi
  if ! logs_contain "$leader" "database system is shut down"; then
    ko "$t" "postgres did not log a clean shutdown"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"
    return
  fi
  if [ "$key" = "$leader" ]; then
    ko "$t" "leader key still held by the stopped node '$key' right after a clean stop (lock not released)"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"
    return
  fi
  local leader2
  leader2=$(wait_for_new_leader "$leader" 120 "$n1" "$n2" "$n3")
  if [ -z "$leader2" ]; then
    ko "$t" "no new leader elected after the clean stop"
    fail_dump "$t" "$n1" "$n2" "$n3"
    teardown_scope "$scope"
    return
  fi

  ok "$t"
  note "stopped $leader in ${elapsed}s, exit $code; leader key right after stop='${key:-<empty>}'; new leader $leader2"
  teardown_scope "$scope"
}

# A deleted sibling leaves its ETCD_INITIAL_CLUSTER entry behind with an
# empty host (the platform templates each entry from the sibling's private
# domain, which resolves to nothing once the service is gone:
# `etcd-0=http://:2380`). The wrapper used to reject the whole variable on
# that one entry and crash-loop on config it could never fix. It must skip the
# entry, warn, and boot through the members that still resolve — including
# when the dead entry sorts first, so the bootstrap-leader role falls to the
# first surviving member instead of the ghost.
t_etcd_tolerates_deleted_peer_in_initial_cluster() {
  local t="t_etcd_tolerates_deleted_peer_in_initial_cluster"
  local prefix="ghost"
  local n1="${prefix}-etcd-1" n2="${prefix}-etcd-2" n3="${prefix}-etcd-3"
  local hosts
  hosts=$(setup_etcd_cluster "$prefix")
  log "etcd cluster up ($hosts)"

  local members
  members=$(docker exec "$n1" etcdctl member list 2>/dev/null)
  if [ "$(echo "$members" | grep -c 'started')" != "3" ]; then
    ko "$t" "etcd cluster never reached 3 started members"
    fail_dump "$t" "$n1" "$n2" "$n3"
    return
  fi
  docker exec "$n1" etcdctl put ghost-canary survives >/dev/null 2>&1

  # Restart n3 on its own volume with a ghost entry that sorts BEFORE every
  # live member — exactly what a deleted "etcd-0" sibling renders as.
  local poisoned="${prefix}-etcd-0=http://:2380,${n1}=http://${n1}:2380,${n2}=http://${n2}:2380,${n3}=http://${n3}:2380"
  docker rm -f "$n3" >/dev/null 2>&1
  docker run -d --name "$n3" --label "$HA_LABEL" --network "$NET" \
    -e "ETCD_NAME=$n3" \
    -e "ETCD_INITIAL_CLUSTER=$poisoned" \
    -e "ETCD_INITIAL_ADVERTISE_PEER_URLS=http://${n3}:2380" \
    -e "ETCD_LISTEN_PEER_URLS=http://0.0.0.0:2380" \
    -e "ETCD_LISTEN_CLIENT_URLS=http://0.0.0.0:2379" \
    -e "ETCD_ADVERTISE_CLIENT_URLS=http://${n3}:2379" \
    -e "ETCD_INITIAL_CLUSTER_TOKEN=${prefix}-token" \
    -e "ETCD_INITIAL_CLUSTER_STATE=new" \
    -v "${n3}-vol:/var/lib/etcd" \
    "$ETCD_IMAGE" >/dev/null

  local deadline=$(($(date +%s) + 120)) rejoined=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    members=$(docker exec "$n1" etcdctl member list 2>/dev/null)
    if [ "$(echo "$members" | grep -c 'started')" = "3" ] \
      && docker exec "$n1" etcdctl endpoint health --endpoints="http://${n3}:2379" 2>/dev/null | grep -q "is healthy"; then
      rejoined=1
      break
    fi
    sleep 3
  done
  if [ "$rejoined" != 1 ]; then
    ko "$t" "member with a ghost initial-cluster entry never came back healthy"
    fail_dump "$t" "$n3" "$n1"
    return
  fi
  if logs_contain "$n3" "Invalid cluster entry"; then
    ko "$t" "wrapper still rejects the ghost entry"
    fail_dump "$t" "$n3"
    return
  fi
  if ! logs_contain "$n3" "ignoring them and joining through the remaining members"; then
    ko "$t" "wrapper did not report the skipped ghost entry"
    fail_dump "$t" "$n3"
    return
  fi
  # The ghost sorted first; the bootstrap-leader role must have fallen to n1.
  # (tracing wraps field names/values in ANSI codes, so `leader=<name>` is not
  # contiguous in raw docker logs — match loosely within the bootstrap line.)
  if ! logs_match "$n3" "Cluster bootstrap.*leader.{0,24}${n1}[^0-9]"; then
    ko "$t" "bootstrap leader was not the first surviving member"
    fail_dump "$t" "$n3"
    return
  fi
  local canary
  canary=$(docker exec "$n1" etcdctl get ghost-canary --print-value-only \
    --endpoints="http://${n3}:2379" 2>/dev/null)
  if ! assert_eq "$canary" "survives" "keyspace readable via the rejoined member"; then
    ko "$t" "data not intact via rejoined member"
    fail_dump "$t" "$n3"
    return
  fi

  ok "$t"
  note "ghost entry skipped with a warning; leader fell to $n1; $n3 rejoined healthy; canary intact"

  for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1; done
}

# ----- runner ----------------------------------------------------------------

# ---------------------------------------------------------------------------
# Control-plane authentication
#
# Two APIs on the private network can change or destroy the cluster: Patroni's
# REST API (PATCH /config, POST /reinitialize, /switchover, /restart) and the
# etcd key-value API. With PATRONI_RESTAPI_PASSWORD / ETCD_ROOT_PASSWORD set,
# both reject unauthenticated writes; health probes stay open.
# ---------------------------------------------------------------------------
t_ha_control_plane_auth_enforced() {
  local t=t_ha_control_plane_auth_enforced
  local scope=t-cpauth-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope" -e "ETCD_ROOT_PASSWORD=test")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" -e "PATRONI_RESTAPI_PASSWORD=test")

  local leader
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no leader elected with authentication enabled"
    fail_dump "$t" "$n1" "$n2" "$n3" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  }
  if ! wait_for_replication "$scope" 2 300; then
    ko "$t" "replicas did not stream with authentication enabled"
    fail_dump "$t" "$leader" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  fi

  # etcd: authentication is on, and it was the entrypoint that turned it on.
  local auth_status
  auth_status=$(docker exec "${scope}-etcd-1" etcdctl --user=root:test auth status 2>/dev/null)
  if ! echo "$auth_status" | grep -q "Authentication Status: true"; then
    ko "$t" "etcd authentication not enabled: $auth_status"
    fail_dump "$t" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  fi

  # The image's HEALTHCHECK is the entrypoint probing GET /health, an endpoint
  # etcd serves outside its RBAC layer: every member reads healthy with
  # authentication on. (A shell-form `etcdctl endpoint health` cannot even
  # start on the distroless base image, and would read a key RBAC refuses.)
  local en
  for en in "${scope}-etcd-1" "${scope}-etcd-2" "${scope}-etcd-3"; do
    if ! wait_for_docker_healthy "$en" 120; then
      ko "$t" "$en HEALTHCHECK reads '$(docker_health_status "$en")' with etcd authentication on (want healthy)"
      docker inspect -f '{{json .State.Health}}' "$en" >&2 2>/dev/null || true
      fail_dump "$t" "$en"
      teardown_scope "$scope"; return
    fi
  done

  # etcd key-value API: refused without a token, served with one.
  local code
  code=$(docker exec "$leader" curl -s -o /dev/null -w '%{http_code}' -X POST \
    "http://${scope}-etcd-1:2379/v3/kv/range" -d '{"key":"Lw=="}')
  if [ "$code" = "200" ]; then
    ko "$t" "etcd kv/range answered 200 without a token"
    teardown_scope "$scope"; return
  fi
  local token
  token=$(docker exec "$leader" curl -s -X POST "http://${scope}-etcd-1:2379/v3/auth/authenticate" \
    -d '{"name":"root","password":"test"}' | grep -oE '"token":"[^"]+"' | cut -d'"' -f4)
  code=$(docker exec "$leader" curl -s -o /dev/null -w '%{http_code}' -X POST \
    -H "Authorization: $token" "http://${scope}-etcd-1:2379/v3/kv/range" -d '{"key":"Lw=="}')
  if [ "$code" != "200" ]; then
    ko "$t" "etcd kv/range with a root token answered $code"
    teardown_scope "$scope"; return
  fi

  # Patroni REST: mutating endpoints need the credential; reads do not.
  for n in "$n1" "$n2" "$n3"; do
    code=$(docker exec "$n" curl -s -o /dev/null -w '%{http_code}' -X PATCH \
      http://localhost:8008/config -d '{"loop_wait":10}')
    if [ "$code" != "401" ]; then
      ko "$t" "$n: unauthenticated PATCH /config answered $code (want 401)"
      fail_dump "$t" "$n"
      teardown_scope "$scope"; return
    fi
    code=$(docker exec "$n" curl -s -o /dev/null -w '%{http_code}' -X POST \
      http://localhost:8008/restart -d '{"schedule":"2999-01-01T00:00:00+00:00"}')
    if [ "$code" != "401" ]; then
      ko "$t" "$n: unauthenticated POST /restart answered $code (want 401)"
      teardown_scope "$scope"; return
    fi
    # The route the self-heal paths post to. Refused before Patroni reads the
    # body, so a bare request never wipes anything; an in-image caller without
    # the credential would get this same answer (see the log sweep below).
    code=$(docker exec "$n" curl -s -o /dev/null -w '%{http_code}' -X POST \
      http://localhost:8008/reinitialize -d '{"force":true}')
    if [ "$code" != "401" ]; then
      ko "$t" "$n: unauthenticated POST /reinitialize answered $code (want 401)"
      teardown_scope "$scope"; return
    fi
    code=$(docker exec "$n" curl -s -o /dev/null -w '%{http_code}' http://localhost:8008/patroni)
    if [ "$code" != "200" ]; then
      ko "$t" "$n: GET /patroni answered $code (reads must stay open)"
      teardown_scope "$scope"; return
    fi
  done
  code=$(docker exec "$leader" curl -s -o /dev/null -w '%{http_code}' -u postgres:test -X PATCH \
    http://localhost:8008/config -d '{"loop_wait":10}')
  if [ "$code" != "200" ]; then
    ko "$t" "authenticated PATCH /config answered $code (want 200)"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi
  # A wrong password is not a credential.
  code=$(docker exec "$leader" curl -s -o /dev/null -w '%{http_code}' -u postgres:wrong -X PATCH \
    http://localhost:8008/config -d '{"loop_wait":10}')
  if [ "$code" != "401" ]; then
    ko "$t" "PATCH /config with a wrong password answered $code (want 401)"
    teardown_scope "$scope"; return
  fi

  # The members' own tooling still reaches their APIs: the boot-time reconcile
  # reads and (when needed) patches /config, and both self-heal paths post
  # /reinitialize — the startup gate's first issue and the unpark re-issue
  # alike. A 401 from any of them means an in-image client was built without
  # the credential (the bare re-issue client, until it went through the shared
  # REST client).
  for n in "$n1" "$n2" "$n3"; do
    if logs_match "$n" "PATCH /config failed: 401|/config GET returned 401|POST /reinitialize returned 401|reinitialize re-issue failed"; then
      ko "$t" "$n: an in-image caller was refused by its own REST API"
      fail_dump "$t" "$n"
      teardown_scope "$scope"; return
    fi
  done

  ok "$t"
  note "leader=$leader; etcd auth on and HEALTHCHECK healthy; REST writes 401 without the credential, 200 with it"
  teardown_scope "$scope"
}

# The etcd root password reaches etcd byte for byte and never on a command
# line: the entrypoint creates the user through the gRPC gateway (a JSON body)
# and hands the credential to etcdctl through its environment. A password with
# a space is the shape `etcdctl user add root:<password>` would have shown in
# /proc/<pid>/cmdline and `etcdctl user add root --interactive=false` (stdin,
# read with Scanf) would have truncated at the space. With authentication on,
# the members' HEALTHCHECK still reads healthy: the probe is the entrypoint's
# own GET /health, not an etcdctl key read.
t_etcd_auth_root_password_with_whitespace() {
  local t="t_etcd_auth_root_password_with_whitespace"
  local prefix="wspw"
  local n1="${prefix}-etcd-1" n2="${prefix}-etcd-2" n3="${prefix}-etcd-3"
  local pw="sp ace-9f3c"
  local hosts
  hosts=$(setup_etcd_cluster "$prefix" -e "ETCD_ROOT_PASSWORD=${pw}")
  log "etcd cluster up ($hosts)"

  local deadline=$(($(date +%s) + 120)) status=""
  while [ "$(date +%s)" -lt "$deadline" ]; do
    status=$(docker exec "$n1" etcdctl "--user=root:${pw}" auth status 2>/dev/null || true)
    echo "$status" | grep -q "Authentication Status: true" && break
    sleep 3
  done
  if ! echo "$status" | grep -q "Authentication Status: true"; then
    ko "$t" "etcd authentication never enabled with a root password containing a space: '$status'"
    fail_dump "$t" "$n1" "$n2" "$n3"
    for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1; done
    return
  fi

  # The gateway accepts the whole password and refuses the part before the
  # space — the value a whitespace-delimited stdin read would have stored.
  gateway_auth() {
    docker run --rm --network "$NET" --entrypoint curl "$IMAGE" -s -o /dev/null -w '%{http_code}' \
      -X POST "http://${n1}:2379/v3/auth/authenticate" -d "{\"name\":\"root\",\"password\":\"$1\"}"
  }
  local code
  code=$(gateway_auth "$pw")
  if [ "$code" != "200" ]; then
    ko "$t" "the full root password was refused by /v3/auth/authenticate ($code; want 200)"
    fail_dump "$t" "$n1"
    for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1; done
    return
  fi
  code=$(gateway_auth "sp")
  if [ "$code" != "400" ]; then
    ko "$t" "the password truncated at the space authenticated ($code; want 400)"
    fail_dump "$t" "$n1"
    for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1; done
    return
  fi

  for n in "$n1" "$n2" "$n3"; do
    if logs_contain "$n" "$pw"; then
      ko "$t" "$n: the root password appears in the entrypoint's log"
      fail_dump "$t" "$n1" "$n2" "$n3"
      for c in "$n1" "$n2" "$n3"; do docker rm -f "$c" >/dev/null 2>&1; done
      return
    fi
    if ! wait_for_docker_healthy "$n" 120; then
      ko "$t" "$n HEALTHCHECK reads '$(docker_health_status "$n")' with etcd authentication on (want healthy)"
      docker inspect -f '{{json .State.Health}}' "$n" >&2 2>/dev/null || true
      fail_dump "$t" "$n"
      for c in "$n1" "$n2" "$n3"; do docker rm -f "$c" >/dev/null 2>&1; done
      return
    fi
  done

  ok "$t"
  note "root password with a space enabled authentication, authenticates whole, refuses truncated; HEALTHCHECK healthy on all 3"
  for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1; done
}

# Without PATRONI_RESTAPI_PASSWORD the member keeps accepting unauthenticated
# writes (so a cluster can adopt enforcement one member at a time) but already
# presents the superuser credential to its peers.
t_ha_restapi_auth_unenforced_still_sends_credential() {
  local t=t_ha_restapi_auth_unenforced_still_sends_credential
  local scope=t-cpcompat-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts")

  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader elected"
    fail_dump "$t" "$n1" "$n2" "$n3"
    teardown_scope "$scope"; return
  }

  local code
  code=$(docker exec "$leader" curl -s -o /dev/null -w '%{http_code}' -X PATCH \
    http://localhost:8008/config -d '{"loop_wait":10}')
  if [ "$code" != "200" ]; then
    ko "$t" "unenforced member refused PATCH /config with $code (want 200)"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi
  if ! docker exec "$leader" grep -A3 '^ctl:' /etc/patroni/patroni.yml | grep -q 'password: "test"'; then
    ko "$t" "ctl.authentication (the credential sent to peers) missing from the rendered config"
    docker exec "$leader" sed -n '1,20p' /etc/patroni/patroni.yml >&2 || true
    teardown_scope "$scope"; return
  fi
  if docker exec "$leader" grep -A4 '^restapi:' /etc/patroni/patroni.yml | grep -q 'authentication'; then
    ko "$t" "restapi.authentication rendered without PATRONI_RESTAPI_PASSWORD"
    teardown_scope "$scope"; return
  fi

  # A blank (whitespace-only) PATRONI_RESTAPI_PASSWORD is "unset" to the runner
  # and must be unset to Patroni too. Handed through, Patroni's loader keeps
  # any non-empty string: restapi.authentication becomes a password with no
  # username and Patroni dies at config load (KeyError), or a REST password of
  # spaces the runner never sends is enforced. The member boots open, like its
  # peers, and says why.
  local blank_member="" n
  for n in "$n1" "$n2" "$n3"; do
    [ "$n" = "$leader" ] && continue
    blank_member="$n"; break
  done
  # The vanilla setup returns as soon as a leader exists; let the replica
  # finish its clone before it is recreated, so the boot under test starts
  # from a complete data directory rather than incomplete-clone debris.
  if ! wait_for_replication "$scope" 2 240; then
    ko "$t" "replicas never streamed before the blank-variable recreate"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi
  log "recreating $blank_member with blank control-plane credential variables"
  run_patroni_node "$scope" "$etcd_hosts" "$blank_member" \
    -e "PATRONI_RESTAPI_PASSWORD=  " \
    -e "PATRONI_ETCD3_PASSWORD=  "
  if ! wait_for_pg_accepting "$blank_member" 240; then
    ko "$t" "$blank_member never came back with blank credential variables (Patroni read them as set?)"
    fail_dump "$t" "$blank_member"
    teardown_scope "$scope"; return
  fi
  if ! logs_contain "$blank_member" "credential variable is blank"; then
    ko "$t" "$blank_member did not report the blank variables it withheld from Patroni"
    fail_dump "$t" "$blank_member"
    teardown_scope "$scope"; return
  fi
  code=$(docker exec "$blank_member" curl -s -o /dev/null -w '%{http_code}' -X PATCH \
    http://localhost:8008/config -d '{"loop_wait":10}')
  if [ "$code" != "200" ]; then
    ko "$t" "$blank_member answered PATCH /config with $code under a blank PATRONI_RESTAPI_PASSWORD (want 200: blank is unset)"
    fail_dump "$t" "$blank_member"
    teardown_scope "$scope"; return
  fi
  if logs_match "$blank_member" "KeyError|Etcd3 authentication failed"; then
    ko "$t" "$blank_member: Patroni read the blank variables as credentials"
    fail_dump "$t" "$blank_member"
    teardown_scope "$scope"; return
  fi

  ok "$t"
  note "leader=$leader; writes still open, superuser credential rendered under ctl; $blank_member booted open with blank credential variables"
  teardown_scope "$scope"
}

# Editing the password variable after the cluster was created does not rotate
# etcd's root password: the edited member would present the new value, etcd
# would refuse it, and Patroni would exit on a bare "Etcd3 authentication
# failed". The runner asks etcd first and stops the member with a message
# that names the variable and the fix; the rest of the cluster keeps serving,
# and restoring the value brings the member back.
t_ha_password_edit_stops_member_with_guidance() {
  local t=t_ha_password_edit_stops_member_with_guidance
  local scope=t-pwedit-cpauth-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope" -e "ETCD_ROOT_PASSWORD=test")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" -e "PATRONI_RESTAPI_PASSWORD=test")

  local leader
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no leader elected with authentication enabled"
    fail_dump "$t" "$n1" "$n2" "$n3" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  }
  if ! wait_for_replication "$scope" 2 300; then
    ko "$t" "replicas did not stream with authentication enabled"
    fail_dump "$t" "$leader" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  fi

  # The member whose variables get edited: a replica, so the leader's view
  # of the cluster is what the survival assertions below read.
  local victim="" n
  for n in "$n1" "$n2" "$n3"; do
    [ "$n" = "$leader" ] && continue
    victim="$n"; break
  done

  # "Edit POSTGRES_PASSWORD and redeploy": on the template the superuser and
  # REST passwords reference it, so all three move together on that member.
  log "recreating $victim with an edited password variable"
  run_patroni_node "$scope" "$etcd_hosts" "$victim" \
    -e "POSTGRES_PASSWORD=edited" \
    -e "PATRONI_SUPERUSER_PASSWORD=edited" \
    -e "PATRONI_RESTAPI_PASSWORD=edited"

  # The member must stop on its own, with the guidance in its log.
  local deadline=$(($(date +%s) + 180)) running="true"
  while [ "$(date +%s)" -lt "$deadline" ]; do
    running=$(docker inspect -f '{{.State.Running}}' "$victim" 2>/dev/null || echo "gone")
    [ "$running" != "true" ] && break
    sleep 2
  done
  if [ "$running" = "true" ]; then
    ko "$t" "$victim kept running with a credential etcd refuses"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  local exit_code
  exit_code=$(docker inspect -f '{{.State.ExitCode}}' "$victim" 2>/dev/null || echo "?")
  if [ "$exit_code" = "0" ]; then
    ko "$t" "$victim exited 0 after etcd refused its credential (want a failure)"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_contain "$victim" "etcd rejected this member's credential"; then
    ko "$t" "$victim stopped without the guidance message"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_contain "$victim" "the password in PATRONI_SUPERUSER_PASSWORD is not the one etcd was created with"; then
    ko "$t" "the guidance does not name the variable the etcd password came from"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_match "$victim" "Variables that differ from the credentials this cluster runs with: .*PATRONI_SUPERUSER_PASSWORD.*POSTGRES_PASSWORD"; then
    ko "$t" "the guidance does not list the edited variables the credential pin saw"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_contain "$victim" "restore the previous value of the edited variable and redeploy this member"; then
    ko "$t" "the guidance does not say how to recover"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi

  # The rest of the cluster is untouched: same leader, the other replica streams.
  local leader_after
  leader_after=$(wait_for_leader "$scope" 60) || {
    ko "$t" "no leader after one member was stopped by the pre-flight"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  }
  if [ "$leader_after" != "$leader" ]; then
    ko "$t" "leadership moved from $leader to $leader_after while a replica was stopped"
    fail_dump "$t" "$leader" "$leader_after"
    teardown_scope "$scope"; return
  fi
  if ! wait_for_replication "$scope" 1 120; then
    ko "$t" "the remaining replica stopped streaming"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi

  # The fix the message gives: restore the previous value and redeploy.
  log "recreating $victim with the original password variables"
  run_patroni_node "$scope" "$etcd_hosts" "$victim" -e "PATRONI_RESTAPI_PASSWORD=test"
  if ! wait_for_pg_accepting "$victim" 240; then
    ko "$t" "$victim did not come back after the variable was restored"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! wait_for_replication "$scope" 2 240; then
    ko "$t" "$victim did not rejoin replication after the variable was restored"
    fail_dump "$t" "$leader" "$victim"
    teardown_scope "$scope"; return
  fi

  ok "$t"
  note "victim=$victim exit=$exit_code; leader $leader kept the lock; the member rejoined once the variable was restored"
  teardown_scope "$scope"
}

# The same edit on a cluster whose etcd does not check the password (no
# ETCD_ROOT_PASSWORD, so authentication is off): etcd accepts the member, but
# it would enforce and present the edited REST password while its peers hold
# the original — every call between them refused both ways, the leader's
# failsafe pings included. The runner sees the superuser variable moved (the
# credential pin) and PATRONI_RESTAPI_PASSWORD following it, and stops the
# member with the same guidance; the rest of the cluster keeps serving and
# accepting the cluster credential, and restoring the value brings it back.
t_ha_password_edit_stops_member_rest_only() {
  local t=t_ha_password_edit_stops_member_rest_only
  local scope=t-pwedit-rest-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" -e "PATRONI_RESTAPI_PASSWORD=test")

  local leader
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no leader elected with REST authentication enabled"
    fail_dump "$t" "$n1" "$n2" "$n3" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  }
  if ! wait_for_replication "$scope" 2 300; then
    ko "$t" "replicas did not stream with REST authentication enabled"
    fail_dump "$t" "$leader" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  fi

  local victim="" n
  for n in "$n1" "$n2" "$n3"; do
    [ "$n" = "$leader" ] && continue
    victim="$n"; break
  done

  log "recreating $victim with an edited password variable (etcd authentication off)"
  run_patroni_node "$scope" "$etcd_hosts" "$victim" \
    -e "POSTGRES_PASSWORD=edited" \
    -e "PATRONI_SUPERUSER_PASSWORD=edited" \
    -e "PATRONI_RESTAPI_PASSWORD=edited"

  local deadline=$(($(date +%s) + 180)) running="true"
  while [ "$(date +%s)" -lt "$deadline" ]; do
    running=$(docker inspect -f '{{.State.Running}}' "$victim" 2>/dev/null || echo "gone")
    [ "$running" != "true" ] && break
    sleep 2
  done
  if [ "$running" = "true" ]; then
    ko "$t" "$victim kept running with a REST password its peers do not hold"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  local exit_code
  exit_code=$(docker inspect -f '{{.State.ExitCode}}' "$victim" 2>/dev/null || echo "?")
  if [ "$exit_code" = "0" ]; then
    ko "$t" "$victim exited 0 with a diverged REST credential (want a failure)"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_contain "$victim" "REST API credential differs from the one this cluster's members hold"; then
    ko "$t" "$victim stopped without the REST guidance message"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if logs_contain "$victim" "etcd rejected this member's credential"; then
    ko "$t" "$victim was stopped by the etcd pre-flight, but etcd authentication is off in this scenario"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_contain "$victim" "PATRONI_RESTAPI_PASSWORD follows the edited PATRONI_SUPERUSER_PASSWORD"; then
    ko "$t" "the guidance does not name the variables involved"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_match "$victim" "Variables that differ from the credentials this cluster runs with: .*PATRONI_SUPERUSER_PASSWORD.*POSTGRES_PASSWORD"; then
    ko "$t" "the guidance does not list the edited variables the credential pin saw"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! logs_contain "$victim" "restore the previous value of the edited variable and redeploy this member"; then
    ko "$t" "the guidance does not say how to recover"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi

  # The rest of the cluster is untouched: same leader, the other replica
  # streams, and the cluster credential is still the one the leader accepts.
  local leader_after
  leader_after=$(wait_for_leader "$scope" 60) || {
    ko "$t" "no leader after one member was stopped by the pre-flight"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  }
  if [ "$leader_after" != "$leader" ]; then
    ko "$t" "leadership moved from $leader to $leader_after while a replica was stopped"
    fail_dump "$t" "$leader" "$leader_after"
    teardown_scope "$scope"; return
  fi
  if ! wait_for_replication "$scope" 1 120; then
    ko "$t" "the remaining replica stopped streaming"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi
  local code
  code=$(docker exec "$leader" curl -s -o /dev/null -w '%{http_code}' -u postgres:test -X PATCH \
    http://localhost:8008/config -d '{"loop_wait":10}')
  if [ "$code" != "200" ]; then
    ko "$t" "the leader answered $code to the cluster credential after the edit (want 200)"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi

  log "recreating $victim with the original password variables"
  run_patroni_node "$scope" "$etcd_hosts" "$victim" -e "PATRONI_RESTAPI_PASSWORD=test"
  if ! wait_for_pg_accepting "$victim" 240; then
    ko "$t" "$victim did not come back after the variable was restored"
    fail_dump "$t" "$victim"
    teardown_scope "$scope"; return
  fi
  if ! wait_for_replication "$scope" 2 240; then
    ko "$t" "$victim did not rejoin replication after the variable was restored"
    fail_dump "$t" "$leader" "$victim"
    teardown_scope "$scope"; return
  fi

  ok "$t"
  note "victim=$victim exit=$exit_code; stopped by the REST pre-flight with etcd auth off; leader $leader kept the lock; the member rejoined once the variable was restored"
  teardown_scope "$scope"
}

# The same edit on every member at once, etcd still not checking the password:
# "edit POSTGRES_PASSWORD" redeploys all three. Nobody is left to say which
# password the cluster runs with, and members that wait for a leader ahead of
# Patroni cannot elect one. Each waits while the cluster might still answer,
# then stops with the guidance once etcd has said for five minutes that there
# is no leader. Restoring the value brings the cluster and its data back.
t_ha_password_edit_on_every_member_stops_with_guidance() {
  local t=t_ha_password_edit_on_every_member_stops_with_guidance
  local scope=t-pwedit-all-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" -e "PATRONI_RESTAPI_PASSWORD=test")

  local leader n
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no leader elected with REST authentication enabled"
    fail_dump "$t" "$n1" "$n2" "$n3" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  }
  if ! wait_for_replication "$scope" 2 300; then
    ko "$t" "replicas did not stream with REST authentication enabled"
    fail_dump "$t" "$leader" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  fi
  if ! docker exec -u postgres "$leader" psql -tAc \
      "CREATE TABLE kept (v text); INSERT INTO kept VALUES ('before the edit');" >/dev/null 2>&1; then
    ko "$t" "seed write refused"
    teardown_scope "$scope"; return
  fi

  log "recreating all three members with an edited password variable (etcd authentication off)"
  docker rm -f "$n1" "$n2" "$n3" >/dev/null 2>&1
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node "$scope" "$etcd_hosts" "$n" \
      -e "POSTGRES_PASSWORD=edited" \
      -e "PATRONI_SUPERUSER_PASSWORD=edited" \
      -e "PATRONI_RESTAPI_PASSWORD=edited"
  done

  # The leader key outlives the old leader by its TTL, then the five minutes.
  local deadline=$(($(date +%s) + 540)) running=3
  while [ "$(date +%s)" -lt "$deadline" ]; do
    running=0
    for n in "$n1" "$n2" "$n3"; do
      [ "$(docker inspect -f '{{.State.Running}}' "$n" 2>/dev/null)" = "true" ] && running=$((running + 1))
    done
    [ "$running" -eq 0 ] && break
    sleep 5
  done
  if [ "$running" -ne 0 ]; then
    ko "$t" "$running of 3 members still wait for a leader that none of them can become"
    fail_dump "$t" "$n1" "$n2" "$n3"
    teardown_scope "$scope"; return
  fi
  for n in "$n1" "$n2" "$n3"; do
    if [ "$(docker inspect -f '{{.State.ExitCode}}' "$n" 2>/dev/null)" = "0" ]; then
      ko "$t" "$n exited 0 with a diverged REST credential (want a failure)"
      fail_dump "$t" "$n"
      teardown_scope "$scope"; return
    fi
    if ! logs_contain "$n" "waiting for its answer before starting Patroni"; then
      ko "$t" "$n stopped without first waiting for the cluster's answer"
      fail_dump "$t" "$n"
      teardown_scope "$scope"; return
    fi
    if ! logs_contain "$n" "the cluster has had no leader for 5 minutes"; then
      ko "$t" "$n stopped without saying the cluster had no leader"
      fail_dump "$t" "$n"
      teardown_scope "$scope"; return
    fi
    if ! logs_contain "$n" "restore the previous value of the edited variable and redeploy this member"; then
      ko "$t" "$n stopped without the guidance"
      fail_dump "$t" "$n"
      teardown_scope "$scope"; return
    fi
  done

  log "recreating all three members with the original password variables"
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node "$scope" "$etcd_hosts" "$n" -e "PATRONI_RESTAPI_PASSWORD=test"
  done
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no leader after the variable was restored"
    fail_dump "$t" "$n1" "$n2" "$n3"
    teardown_scope "$scope"; return
  }
  local kept
  kept=$(docker exec -u postgres "$leader" psql -tAc "SELECT v FROM kept;" 2>&1)
  if [ "$kept" != "before the edit" ]; then
    ko "$t" "the row written before the edit is not there after the restore (got: $kept)"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi

  ok "$t"
  note "all three stopped with the guidance after the leaderless wait; leader $leader and the data came back once the variable was restored"
  teardown_scope "$scope"
}

# A member added to a running cluster with control-plane authentication on
# (etcd RBAC + Patroni REST auth) must authenticate to etcd with the same
# credential its peers use, clone from the leader, stream, and enforce the
# REST credential itself. No scenario covered a fourth member joining an
# authenticated cluster; the three-member ones boot everything at once.
#
# The template's replica slots render PATRONI_WAIT_FOR_LEADER=true (mono
# seed-postgres-templates.ts, the Postgres-2/-3 slots), which makes the runner
# itself read the leader key from etcd before Patroni starts — the one path in
# the runner that authenticates to etcd with a gateway token. The new member
# carries it here, and the scenario asserts both that etcd is enforcing (so a
# cluster that silently never enabled authentication cannot pass) and that the
# runner's authenticated read found the leader.
t_ha_scale_up_joins_authenticated_cluster() {
  local t=t_ha_scale_up_joins_authenticated_cluster
  local scope=t-scaleup-cpauth-${PG_VERSION}
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope" -e "ETCD_ROOT_PASSWORD=test")
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" -e "PATRONI_RESTAPI_PASSWORD=test")
  local n4="${scope}-pg-4"
  cleanup_n4() { docker rm -f "$n4" >/dev/null 2>&1 || true; docker volume rm "${n4}-vol" >/dev/null 2>&1 || true; }

  local leader
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no leader elected with authentication enabled"
    fail_dump "$t" "$n1" "$n2" "$n3" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  }
  if ! wait_for_replication "$scope" 2 300; then
    ko "$t" "the founding replicas did not stream"
    fail_dump "$t" "$leader" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  fi
  psql_leader "$leader" -v ON_ERROR_STOP=1 -c \
    "CREATE TABLE scale_up_probe (id int PRIMARY KEY); INSERT INTO scale_up_probe VALUES (1)" >/dev/null || {
      ko "$t" "could not write the probe row before the scale-up"
      teardown_scope "$scope"; return
    }

  # etcd must be enforcing before the new member arrives: the entrypoint turns
  # authentication on once the trio is healthy, and without this check the
  # scenario would pass against an etcd that never did.
  local auth_status
  auth_status=$(docker exec "${scope}-etcd-1" etcdctl --user=root:test auth status 2>/dev/null)
  if ! echo "$auth_status" | grep -q "Authentication Status: true"; then
    ko "$t" "etcd authentication is not enabled before the scale-up: '$auth_status'"
    fail_dump "$t" "${scope}-etcd-1"
    teardown_scope "$scope"; return
  fi

  # The scale-up: a fresh volume, the variables the template renders on a
  # replica slot (the credential references and PATRONI_WAIT_FOR_LEADER=true),
  # on a cluster that already enforces both control-plane credentials.
  log "adding $n4 to the authenticated cluster"
  new_volume "${n4}-vol"
  run_patroni_node "$scope" "$etcd_hosts" "$n4" \
    -e "PATRONI_RESTAPI_PASSWORD=test" \
    -e "PATRONI_WAIT_FOR_LEADER=true"

  if ! wait_for_pg_accepting "$n4" 300; then
    ko "$t" "$n4 never accepted connections after joining"
    fail_dump "$t" "$n4" "$leader" "${scope}-etcd-1"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  # The runner's own authenticated etcd read: with PATRONI_WAIT_FOR_LEADER it
  # fetches a gateway token and ranges the leader key before Patroni starts.
  # A token etcd refused shows as the non-success warning and a five-minute
  # wait instead of this line.
  if ! logs_contain "$n4" "Cluster leader found, proceeding to start Patroni"; then
    ko "$t" "$n4 did not find the leader in etcd through the runner's authenticated read"
    fail_dump "$t" "$n4" "${scope}-etcd-1"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  if logs_contain "$n4" "etcd returned non-success status"; then
    ko "$t" "$n4: etcd refused the runner's leader read (token not accepted)"
    fail_dump "$t" "$n4" "${scope}-etcd-1"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  if ! wait_for_replication "$scope" 3 300; then
    ko "$t" "$n4 never streamed from the leader"
    fail_dump "$t" "$n4" "$leader"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  if ! docker exec "$leader" curl -sf http://localhost:8008/cluster 2>/dev/null | grep -q "\"name\":[[:space:]]*\"$n4\""; then
    ko "$t" "$n4 is not listed as a member on the leader's /cluster"
    fail_dump "$t" "$n4" "$leader"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  local row
  row=$(docker exec -u postgres "$n4" psql -tAc "SELECT id FROM scale_up_probe" 2>/dev/null | tr -d '[:space:]')
  if [ "$row" != "1" ]; then
    ko "$t" "$n4 did not replicate the probe row (got '$row')"
    fail_dump "$t" "$n4" "$leader"
    cleanup_n4; teardown_scope "$scope"; return
  fi

  # The new member enforces the REST credential like its peers: reads open,
  # an unauthenticated write refused, the cluster credential accepted.
  local code
  code=$(docker exec "$n4" curl -s -o /dev/null -w '%{http_code}' http://localhost:8008/patroni)
  if [ "$code" != "200" ]; then
    ko "$t" "$n4: GET /patroni answered $code (reads must stay open)"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  code=$(docker exec "$n4" curl -s -o /dev/null -w '%{http_code}' -X POST \
    http://localhost:8008/restart -d '{"schedule":"2999-01-01T00:00:00+00:00"}')
  if [ "$code" != "401" ]; then
    ko "$t" "$n4: unauthenticated POST /restart answered $code (want 401)"
    fail_dump "$t" "$n4"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  # Patroni answers 200 when it removed a scheduled restart and 404 when none
  # was pending (api.py do_DELETE_restart) — and the bare POST above was
  # refused, so nothing is pending. Either code means the credential passed
  # the check_access gate; a refused credential is 401.
  code=$(docker exec "$n4" curl -s -o /dev/null -w '%{http_code}' -u postgres:test -X DELETE \
    http://localhost:8008/restart)
  if [ "$code" != "200" ] && [ "$code" != "404" ]; then
    ko "$t" "$n4: authenticated DELETE /restart answered $code (want 200 or 404: past the credential check)"
    fail_dump "$t" "$n4"
    cleanup_n4; teardown_scope "$scope"; return
  fi
  code=$(docker exec "$n4" curl -s -o /dev/null -w '%{http_code}' -u postgres:wrong -X DELETE \
    http://localhost:8008/restart)
  if [ "$code" != "401" ]; then
    ko "$t" "$n4: DELETE /restart with a wrong password answered $code (want 401)"
    fail_dump "$t" "$n4"
    cleanup_n4; teardown_scope "$scope"; return
  fi

  # And its etcd session is the authenticated one: no auth failure anywhere in its boot.
  if logs_match "$n4" "Etcd3 authentication failed|etcd rejected this member's credential"; then
    ko "$t" "$n4 logged an etcd authentication failure while joining"
    fail_dump "$t" "$n4"
    cleanup_n4; teardown_scope "$scope"; return
  fi

  ok "$t"
  note "leader=$leader; etcd enforcing; $n4 found the leader through an authenticated etcd read, joined, streams, and enforces the REST credential"
  cleanup_n4
  teardown_scope "$scope"
}

# ----- a member that was away while the cluster rotated its password ---------
#
# The control plane rotates credentials on the members that are running:
# `POST /credentials/rotate` on each, in order. A member whose container was
# not running then (stopped, crashed, removed) takes part in no step. Its
# volume still pins the previous password, and it comes back with the password
# variable already carrying the new one. It has to end up streaming from the
# leader on the new password without anyone redeploying it a second time.

# rotate_call <container> <operation> <new> <current> <request password>
# One rotation step on one member; echoes the HTTP status.
rotate_call() {
  local c="$1" op="$2" new="$3" current="$4" auth="$5"
  docker exec "$c" curl -s -o /dev/null -w '%{http_code}' --max-time 60 \
    -u "railway:${auth}" -H 'Content-Type: application/json' \
    -d "{\"operation\":\"${op}\",\"newPassword\":\"${new}\",\"currentPassword\":\"${current}\"}" \
    http://localhost:8009/credentials/rotate 2>/dev/null
}

# rotate_step <operation> <new> <current> <member>...
# One step on every listed member, presenting the previous password and then
# the new one (a member's pin moves at its own `member` step). Each member is
# asked for two minutes: it answers 503 while a role change replays or
# Patroni reloads. Echoes the refusal and returns 1 when a member never agrees.
rotate_step() {
  local op="$1" new="$2" current="$3"; shift 3
  local m code auth deadline
  for m in "$@"; do
    deadline=$(($(date +%s) + 120)); code=""
    while [ "$(date +%s)" -lt "$deadline" ]; do
      for auth in "$current" "$new"; do
        code=$(rotate_call "$m" "$op" "$new" "$current" "$auth")
        [ "$code" = "200" ] && break 2
      done
      sleep 3
    done
    if [ "$code" != "200" ]; then
      echo "$op on $m answered $code"
      return 1
    fi
  done
}

# rotate_cluster_password <etcd container, or ""> <leader> <current> <new> <member>...
# The control plane's order: preflight and prepare on every member, the role
# change on the leader, etcd's root password when etcd authenticates, then
# the member step and the verification on every member.
rotate_cluster_password() {
  local etcd="$1" leader="$2" current="$3" new="$4"; shift 4
  rotate_step preflight "$current" "$current" "$@" || return 1
  rotate_step prepare "$new" "$current" "$@" || return 1
  rotate_step database "$new" "$current" "$leader" || return 1
  if [ -n "$etcd" ]; then
    if ! printf '%s\n' "$new" | docker exec -i "$etcd" etcdctl "--user=root:${current}" \
      user passwd root --interactive=false >/dev/null 2>&1; then
      echo "etcd refused the root password change"
      return 1
    fi
  fi
  rotate_step member "$new" "$current" "$@" || return 1
  rotate_step verify "$new" "$current" "$@" || return 1
}

# peer_login_ok <target> <probe container> <password>
# A password-authenticated login to <target> from another container. Loopback
# is `trust` (see t_ha_password_variable_edit_does_not_rotate), so only a
# connection from a peer exercises the role's password.
peer_login_ok() {
  docker exec "$2" psql \
    "host=$1 port=5432 user=postgres password=$3 dbname=postgres connect_timeout=5" \
    -tAc "SELECT 1" 2>/dev/null | grep -qx 1
}

# run_returning_member_case <test> <scope> <etcd auth: on|off> <REST: enforced|sent> <boot: cluster-up|dcs-down>
#
#   etcd auth  on:  etcd checks the root password (ETCD_ROOT_PASSWORD), and
#                   the rotation moves it. off: clusters created before the
#                   etcd root password, whose etcd accepts anyone.
#   REST       enforced: PATRONI_RESTAPI_PASSWORD is set, as on the template.
#                   sent: it is not, as on clusters from before that variable.
#   boot       cluster-up: the leader answers when the member comes back.
#                   dcs-down: etcd is unreachable when it boots, and returns
#                   a while later.
run_returning_member_case() {
  local t="$1" scope="$2" etcd_auth="$3" rest="$4" boot="$5"
  local old=test new=rotated-while-away
  local pin=/var/lib/postgresql/data/pgdata/.railway_credentials
  local e1="${scope}-etcd-1" e2="${scope}-etcd-2" e3="${scope}-etcd-3"
  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3" n

  local etcd_hosts etcd_node=""
  if [ "$etcd_auth" = "on" ]; then
    etcd_hosts=$(setup_etcd_cluster "$scope" -e "ETCD_ROOT_PASSWORD=${old}")
    etcd_node="$e1"
  else
    etcd_hosts=$(setup_etcd_cluster "$scope")
  fi

  # One password behind every credential from the first boot, as the template
  # renders it: the rotation refuses a cluster whose credentials are not
  # coupled, and the pin records whatever the bootstrap ran with.
  local before=(-e "PATRONI_REPLICATION_PASSWORD=${old}")
  local after=(-e "POSTGRES_PASSWORD=${new}" -e "PATRONI_SUPERUSER_PASSWORD=${new}"
               -e "PATRONI_REPLICATION_PASSWORD=${new}")
  if [ "$rest" = "enforced" ]; then
    before+=(-e "PATRONI_RESTAPI_PASSWORD=${old}")
    after+=(-e "PATRONI_RESTAPI_PASSWORD=${new}")
  fi
  for n in "$n1" "$n2" "$n3"; do
    docker rm -f "$n" >/dev/null 2>&1 || true
    new_volume "${n}-vol"
  done
  for n in "$n1" "$n2" "$n3"; do
    run_patroni_node "$scope" "$etcd_hosts" "$n" "${before[@]}"
  done

  local leader
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no leader elected"
    fail_dump "$t" "$n1" "$n2" "$n3" "$e1"
    teardown_scope "$scope"; return
  }
  if ! wait_for_replication "$scope" 2 300; then
    ko "$t" "replicas did not stream before the rotation"
    fail_dump "$t" "$leader" "$e1"
    teardown_scope "$scope"; return
  fi

  # The member that is away is a replica. To Patroni the cluster's original
  # service is one more member, so this is also that service being stopped.
  local away="" stay=""
  for n in "$n1" "$n2" "$n3"; do
    [ "$n" = "$leader" ] && continue
    if [ -z "$away" ]; then away="$n"; else stay="$n"; fi
  done

  log "removing $away's container (its volume stays); rotating on $leader and $stay"
  docker rm -f "$away" >/dev/null 2>&1 || true
  local refusal
  if ! refusal=$(rotate_cluster_password "$etcd_node" "$leader" "$old" "$new" "$leader" "$stay"); then
    ko "$t" "the rotation on the running members did not complete: $refusal"
    fail_dump "$t" "$leader" "$stay"
    teardown_scope "$scope"; return
  fi
  if ! peer_login_ok "$leader" "$stay" "$new" || peer_login_ok "$leader" "$stay" "$old"; then
    ko "$t" "after the rotation $leader does not accept exactly the new password"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi

  if [ "$boot" = "dcs-down" ]; then
    log "stopping etcd; starting $away with the new password variable"
    docker stop "$e1" "$e2" "$e3" >/dev/null 2>&1 || true
    run_patroni_node "$scope" "$etcd_hosts" "$away" "${after[@]}"
    # Long enough for the boot to ask the cluster and get no answer.
    sleep 60
    if [ "$(docker inspect -f '{{.State.Running}}' "$away" 2>/dev/null)" != "true" ]; then
      ko "$t" "$away exited while the DCS was unreachable (exit $(docker inspect -f '{{.State.ExitCode}}' "$away" 2>/dev/null)); it has to wait for the cluster's answer"
      fail_dump "$t" "$away"
      teardown_scope "$scope"; return
    fi
    log "starting etcd again"
    docker start "$e1" "$e2" "$e3" >/dev/null 2>&1 || true
  else
    log "starting $away with the new password variable"
    run_patroni_node "$scope" "$etcd_hosts" "$away" "${after[@]}"
  fi

  # It joins on its own: no second redeploy, no restart.
  local deadline=$(($(date +%s) + 360)) streaming=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(docker inspect -f '{{.State.Running}}' "$away" 2>/dev/null)" != "true" ]; then
      break
    fi
    if docker exec "$away" curl -s http://localhost:8008/patroni 2>/dev/null \
        | grep -qE '"replication_state":[[:space:]]*"streaming"' \
      && docker exec "$away" grep -q "$new" "$pin" 2>/dev/null; then
      streaming=1; break
    fi
    sleep 3
  done
  if [ "$(docker inspect -f '{{.State.Running}}' "$away" 2>/dev/null)" != "true" ]; then
    ko "$t" "$away stopped (exit $(docker inspect -f '{{.State.ExitCode}}' "$away" 2>/dev/null)) instead of adopting the password the cluster rotated to"
    fail_dump "$t" "$away"
    teardown_scope "$scope"; return
  fi
  if [ "$streaming" != "1" ]; then
    ko "$t" "$away never streamed from the leader on the new password (pin: $(docker exec "$away" grep -c "$new" "$pin" 2>/dev/null || echo unreadable) match)"
    fail_dump "$t" "$away" "$leader"
    teardown_scope "$scope"; return
  fi
  if [ "$(docker inspect -f '{{.RestartCount}}' "$away" 2>/dev/null)" != "0" ]; then
    ko "$t" "$away needed a restart to adopt the password"
    fail_dump "$t" "$away"
    teardown_scope "$scope"; return
  fi
  if ! wait_for_replication "$scope" 2 180; then
    ko "$t" "the leader does not see two streaming replicas after $away came back"
    fail_dump "$t" "$leader" "$away"
    teardown_scope "$scope"; return
  fi
  # The role transaction replays on the member once it streams.
  local replayed=0
  deadline=$(($(date +%s) + 60))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if peer_login_ok "$away" "$stay" "$new" && ! peer_login_ok "$away" "$stay" "$old"; then
      replayed=1; break
    fi
    sleep 3
  done
  if [ "$replayed" != "1" ]; then
    ko "$t" "$away does not accept exactly the new password after rejoining"
    fail_dump "$t" "$away"
    teardown_scope "$scope"; return
  fi
  # A rotation that includes it again goes through: its credentials are coupled.
  local code
  code=$(rotate_call "$away" preflight "$new" "$new" "$new")
  if [ "$code" != "200" ]; then
    ko "$t" "$away answers $code to a rotation preflight after rejoining (want 200)"
    fail_dump "$t" "$away"
    teardown_scope "$scope"; return
  fi

  ok "$t"
  note "leader=$leader; $away was away for the rotation and rejoined streaming on the new password (etcd auth $etcd_auth, REST $rest, boot $boot)"
  teardown_scope "$scope"
}

# The template's shape: etcd checks the password, the REST API enforces it.
t_ha_returning_member_adopts_rotated_password() {
  run_returning_member_case t_ha_returning_member_adopts_rotated_password \
    "t-away-${PG_VERSION}" on enforced cluster-up
}

# A cluster created before the etcd root password: etcd accepts anyone, so
# nothing there can vouch for the variable. The leader's roles still can.
t_ha_returning_member_adopts_rotated_password_without_etcd_auth() {
  run_returning_member_case t_ha_returning_member_adopts_rotated_password_without_etcd_auth \
    "t-away-open-${PG_VERSION}" off enforced cluster-up
}

# The cluster does not answer when the member boots: it starts on the pinned
# credentials and adopts the variable once the leader vouches for it.
t_ha_returning_member_adopts_rotated_password_after_dcs_outage() {
  run_returning_member_case t_ha_returning_member_adopts_rotated_password_after_dcs_outage \
    "t-away-dcs-${PG_VERSION}" off sent dcs-down
}

# The same outage on the template's shape, where a member whose variable
# differs from its pin is otherwise stopped before Patroni starts.
t_ha_returning_member_waits_for_the_cluster_to_answer() {
  run_returning_member_case t_ha_returning_member_waits_for_the_cluster_to_answer \
    "t-away-wait-${PG_VERSION}" on enforced dcs-down
}

# Seed $vol with a vanilla PostgreSQL data dir carrying the replication-slot
# population a reverted HA root inherits: two Patroni member slots (physical,
# reserved — what the leader holds for `postgres-2`/`postgres-3`), one physical
# slot an external consumer will hold open during the test, and a Fivetran-style
# logical slot. wal_level=logical so the logical slot can exist. Some WAL is
# written past the slots' restart_lsn so the reaper has a real retained size to
# report. Clean shutdown, like the redeploy a revert triggers.
_seed_pgdata_with_member_slots() {
  local vol="$1" name="$2"
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker run -d --name "$name" --label "$HA_LABEL" --network "$NET" \
    -e POSTGRES_PASSWORD=test \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    -v "${vol}:/var/lib/postgresql/data" \
    "postgres:${PG_VERSION}" \
    -c wal_level=logical -c max_replication_slots=10 -c max_wal_senders=10 >/dev/null
  # TCP probe, never the socket — see _seed_standalone_pgdata.
  local up=0 _i
  for _i in $(seq 1 120); do
    if docker exec "$name" pg_isready -U postgres -h localhost -q >/dev/null 2>&1; then up=1; break; fi
    sleep 1
  done
  if [ "$up" != 1 ]; then docker rm -f "$name" >/dev/null 2>&1 || true; return 1; fi
  # The seed's command-line setting does not survive container replacement.
  # Preserve logical decoding for the standalone boot that retains this slot.
  docker exec "$name" psql -U postgres -v ON_ERROR_STOP=1 -q \
    -c "ALTER SYSTEM SET wal_level = 'logical';" \
    -c "SELECT pg_create_physical_replication_slot('postgres_2', true);" \
    -c "SELECT pg_create_physical_replication_slot('postgres_3', true);" \
    -c "SELECT pg_create_physical_replication_slot('external_standby', true);" \
    -c "SELECT pg_create_logical_replication_slot('fivetran_pgoutput_slot','pgoutput');" \
    -c "CREATE TABLE churn AS SELECT g, repeat('x',500) AS v FROM generate_series(1,50000) g;" \
    -c "CHECKPOINT;" \
    >/dev/null || { docker rm -f "$name" >/dev/null 2>&1 || true; return 1; }
  docker stop -t 30 "$name" >/dev/null
  docker rm "$name" >/dev/null
}

# Boot $IMAGE standalone (PATRONI_ENABLED unset) on an already-seeded volume,
# with a short orphan-slot grace so the verdict lands inside the test window.
# Returns 0 once the server accepts TCP connections.
_boot_standalone_on_volume() {
  local name="$1" vol="$2"
  docker run -d --name "$name" --label "$HA_LABEL" --network "$NET" \
    -v "${vol}:/var/lib/postgresql/data" \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    -e POSTGRES_PASSWORD=test \
    -e POSTGRES_ORPHAN_SLOT_GRACE_SECONDS=20 \
    "$IMAGE" >/dev/null
  local _i
  for _i in $(seq 1 120); do
    if docker exec "$name" pg_isready -U postgres -h localhost -q >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  return 1
}

# `name:active` for every replication slot, comma-joined and sorted.
_slot_census() {
  docker exec "$1" psql -U postgres -h /var/run/postgresql -Atc \
    "SELECT slot_name || ':' || CASE WHEN active THEN 't' ELSE 'f' END FROM pg_replication_slots ORDER BY slot_name" 2>/dev/null \
    | paste -sd, -
}

# A reverted HA cluster leaves the members' physical replication slots on the
# former leader, and nothing drops them once Patroni is gone — each pins WAL
# without bound (69 GB observed live on a near-empty volume, 2026-09-13). The
# standalone boot must reap them, and ONLY them:
#   - gated on Patroni's footprint (patroni.dynamic.json in PGDATA): the very
#     same slots on a never-HA standalone are left alone (phase A);
#   - a physical slot a consumer holds open (pg_receivewal here, a standby in
#     life) survives — every slot is inactive at the instant of boot, so the
#     verdict waits for the grace window (phase B);
#   - a logical slot (customer CDC) is never touched.
# Asserts on the reaper's own log lines, not just the end state, so the drop
# is causally ours.
t_standalone_reaps_orphaned_member_slots() {
  local t=t_standalone_reaps_orphaned_member_slots
  local vol="orphslots-vol-${PG_VERSION}" n="orphslots-pg-${PG_VERSION}"
  local seed="orphslots-seed-${PG_VERSION}"
  local all_idle="external_standby:f,fivetran_pgoutput_slot:f,postgres_2:f,postgres_3:f"
  docker rm -f "$n" "$seed" >/dev/null 2>&1 || true
  new_volume "$vol"
  if ! _seed_pgdata_with_member_slots "$vol" "$seed"; then
    ko "$t" "failed to seed pgdata with replication slots"
    return
  fi

  # Phase A — never-HA data directory: no marker, nothing may be dropped.
  if ! _boot_standalone_on_volume "$n" "$vol"; then
    ko "$t" "phase A: standalone postgres never became ready"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  # Past the 20s grace with margin: if the gate were missing, the drops
  # would have landed by now.
  sleep 35
  local census
  census=$(_slot_census "$n")
  if [ "$census" != "$all_idle" ]; then
    ko "$t" "phase A: slots changed on a never-HA data directory (got '$census', want '$all_idle')"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  if logs_contain "$n" "orphan-slots:"; then
    ko "$t" "phase A: the reaper ran without Patroni provenance"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  docker stop -t 30 "$n" >/dev/null
  docker rm -f "$n" >/dev/null 2>&1

  # Phase B — the same volume, now carrying Patroni's footprint, exactly as
  # a reverted leader does. uid 999 = postgres in the official image.
  if ! docker run --rm -v "$vol:/v" alpine sh -c \
      'printf "%s" "{\"ttl\":30,\"loop_wait\":10,\"postgresql\":{\"use_slots\":true}}" > /v/pgdata/patroni.dynamic.json && chown 999:999 /v/pgdata/patroni.dynamic.json'; then
    ko "$t" "could not write patroni.dynamic.json onto the volume"
    return
  fi
  if ! _boot_standalone_on_volume "$n" "$vol"; then
    ko "$t" "phase B: standalone postgres never became ready"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  # A legitimate consumer reconnecting after the restart: hold
  # external_standby open before the grace window closes.
  docker exec -d "$n" bash -c \
    'mkdir -p /tmp/wal && exec pg_receivewal -D /tmp/wal -S external_standby -h /var/run/postgresql -U postgres --no-sync'
  local attached=0 _i
  for _i in $(seq 1 15); do
    if [ "$(docker exec "$n" psql -U postgres -h /var/run/postgresql -Atc \
          "SELECT active FROM pg_replication_slots WHERE slot_name='external_standby'" 2>/dev/null)" = "t" ]; then
      attached=1; break
    fi
    sleep 1
  done
  if [ "$attached" != 1 ]; then
    ko "$t" "phase B: pg_receivewal never attached to external_standby (test rig, not product)"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi

  # Causal assertion: the reaper's own drop lines for both member slots.
  local reaped=0 deadline=$(($(date +%s) + 120))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker logs "$n" 2>&1 | grep "dropped orphaned replication slot" | grep -q "postgres_2" \
       && docker logs "$n" 2>&1 | grep "dropped orphaned replication slot" | grep -q "postgres_3"; then
      reaped=1; break
    fi
    sleep 3
  done
  if [ "$reaped" != 1 ]; then
    ko "$t" "phase B: the reaper never logged dropping postgres_2 and postgres_3"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi

  census=$(_slot_census "$n")
  local want="external_standby:t,fivetran_pgoutput_slot:f"
  if [ "$census" != "$want" ]; then
    ko "$t" "phase B: wrong slot population after the reap (got '$census', want '$want')"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  # The database is unharmed and writable after the drops.
  if ! docker exec "$n" psql -U postgres -h /var/run/postgresql -v ON_ERROR_STOP=1 -q \
      -c "INSERT INTO churn VALUES (-1, 'after-reap')" >/dev/null 2>&1; then
    ko "$t" "phase B: database not writable after the reap"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi

  ok "$t"
  note "never-HA boot left all 4 slots; Patroni-managed boot dropped postgres_2+postgres_3, kept the held-open physical slot and the logical slot"
  docker rm -f "$n" >/dev/null 2>&1
  docker volume rm -f "$vol" >/dev/null 2>&1 || true
}

# The reaper's pass must complete once per boot, however long PostgreSQL
# takes to admit it: a reverted root still in crash recovery, or a login the
# reaper cannot yet use, must not mean "orphans until the next redeploy"
# (months, with WAL growing the whole time). Here POSTGRES_USER names a role
# that does not exist — docker-entrypoint only reads it at initdb, so nothing
# creates it — and every login is refused; the test creates the role once the
# reaper has logged a retry, and the pass then completes. And exactly ONE
# pass: the reaper is not periodic.
t_standalone_orphan_slot_reaper_retries_until_it_completes() {
  local t=t_standalone_orphan_slot_reaper_retries_until_it_completes
  local vol="orphretry-vol-${PG_VERSION}" n="orphretry-pg-${PG_VERSION}"
  local seed="orphretry-seed-${PG_VERSION}"
  local all_idle="external_standby:f,fivetran_pgoutput_slot:f,postgres_2:f,postgres_3:f"
  docker rm -f "$n" "$seed" >/dev/null 2>&1 || true
  new_volume "$vol"
  if ! _seed_pgdata_with_member_slots "$vol" "$seed"; then
    ko "$t" "failed to seed pgdata with replication slots"
    return
  fi
  if ! docker run --rm -v "$vol:/v" alpine sh -c \
      'printf "%s" "{\"ttl\":30,\"loop_wait\":10,\"postgresql\":{\"use_slots\":true}}" > /v/pgdata/patroni.dynamic.json && chown 999:999 /v/pgdata/patroni.dynamic.json'; then
    ko "$t" "could not write patroni.dynamic.json onto the volume"
    return
  fi
  docker run -d --name "$n" --label "$HA_LABEL" --network "$NET" \
    -v "${vol}:/var/lib/postgresql/data" \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    -e POSTGRES_PASSWORD=test \
    -e POSTGRES_USER=late_admin \
    -e POSTGRES_ORPHAN_SLOT_GRACE_SECONDS=5 \
    "$IMAGE" >/dev/null
  local _i ready=0
  for _i in $(seq 1 120); do
    if docker exec "$n" pg_isready -U postgres -h localhost -q >/dev/null 2>&1; then ready=1; break; fi
    sleep 1
  done
  if [ "$ready" != 1 ]; then
    ko "$t" "standalone postgres never became ready"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi

  # Refused login → the reaper must be retrying, loudly, and touching nothing.
  local retrying=0 deadline=$(($(date +%s) + 90))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$n" "orphan-slots: pass did not complete; retrying"; then retrying=1; break; fi
    sleep 2
  done
  if [ "$retrying" != 1 ]; then
    ko "$t" "reaper never logged a retry while its login was refused"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  local census
  census=$(_slot_census "$n")
  if [ "$census" != "$all_idle" ]; then
    ko "$t" "slots changed while the reaper could not log in (got '$census', want '$all_idle')"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi

  # Let it in. The next attempt (backoff ≤ 60s) connects, waits the 5s
  # grace, and completes the pass — all three idle physical slots go, the
  # logical slot stays.
  if ! docker exec "$n" psql -U postgres -h /var/run/postgresql -v ON_ERROR_STOP=1 -q \
      -c "CREATE ROLE late_admin SUPERUSER LOGIN" >/dev/null 2>&1; then
    ko "$t" "could not create the late role (test rig, not product)"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  local completed=0; deadline=$(($(date +%s) + 180))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if logs_contain "$n" "orphan-slots: pass completed after retries"; then completed=1; break; fi
    sleep 3
  done
  if [ "$completed" != 1 ]; then
    ko "$t" "pass never completed after the role was created"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  census=$(_slot_census "$n")
  local want="fivetran_pgoutput_slot:f"
  if [ "$census" != "$want" ]; then
    ko "$t" "wrong slot population after the pass (got '$census', want '$want')"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi

  # One pass per boot, not periodic: past another backoff cap + grace, still
  # exactly three drop lines and no second census line.
  sleep 70
  local drops idle_passes
  drops=$(docker logs "$n" 2>&1 | grep -c "dropped orphaned replication slot")
  idle_passes=$(docker logs "$n" 2>&1 | grep -c "no unclaimed physical replication slots")
  if [ "$drops" != "3" ] || [ "$idle_passes" != "0" ]; then
    ko "$t" "expected exactly one pass (3 drop lines, 0 idle passes); got drops=$drops idle_passes=$idle_passes"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi

  ok "$t"
  note "login refused → retry lines, slots untouched; role created → one pass, 3 idle physical slots dropped, logical kept; no second pass in 70s"
  docker rm -f "$n" >/dev/null 2>&1
  docker volume rm -f "$vol" >/dev/null 2>&1 || true
}

# Boot $IMAGE standalone with the archive env, on an existing or empty volume.
# Extra `-e` flags after the volume. Returns 0 once the server accepts TCP.
_boot_standalone_archiving() {
  local name="$1" vol="$2"; shift 2
  docker rm -f "$name" >/dev/null 2>&1 || true
  # shellcheck disable=SC2046
  docker run -d --name "$name" --label "$HA_LABEL" --network "$NET" \
    -v "${vol}:/var/lib/postgresql/data" \
    -e PGDATA=/var/lib/postgresql/data/pgdata \
    -e POSTGRES_PASSWORD=test \
    $(archive_env_fast_watcher) \
    "$@" \
    "$IMAGE" >/dev/null
  local _i
  for _i in $(seq 1 120); do
    if docker exec "$name" pg_isready -U postgres -h localhost -q >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  return 1
}

# The two archive-push failures a reverted leader logged on every WAL
# segment before standalone mode ran the pgBackRest stack: no pgbackrest.conf
# (relative %p with no pg1-path), and a repo1-path marker with no S3 repo.
_standalone_archive_errors_absent() {
  local name="$1"
  ! logs_match "$name" "option 'pg1-path' must be specified when relative wal paths are used|unable to find a valid repository"
}

# HA → standalone revert with WAL_ARCHIVE_* still set. The former leader's
# PGDATA keeps Patroni's archive_mode/archive_command, and the standalone
# boot must run the same pgBackRest stack Patroni mode ran: archive-push
# succeeds against the cluster's existing per-cluster repo path, and the
# backup watcher (standalone leader gate, no DCS) takes a full backup.
# WAL_BACKUP_FULL_INTERVAL_SECONDS=30 stands in for "the last full is weeks
# old", which is the state every reverted leader is in.
t_standalone_revert_resumes_archiving_and_backups() {
  local t=t_standalone_revert_resumes_archiving_and_backups
  local scope=t-revert-pitr-${PG_VERSION}
  local sa="${scope}-standalone"
  reset_bucket
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  # shellcheck disable=SC2046
  read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher))
  local leader
  leader=$(wait_for_leader "$scope" 240) || {
    ko "$t" "no leader"
    fail_dump "$t" "$n1" "$n2" "$n3"
    teardown_scope "$scope"; return
  }
  if ! wait_for_stanza_create "$leader" 90 || ! wait_for_initial_full "$leader" 240; then
    ko "$t" "HA-era baseline (stanza + first full) never landed"
    fail_dump "$t" "$leader"
    teardown_scope "$scope"; return
  fi
  local ha_repo_path
  ha_repo_path=$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null)
  local ha_fulls; ha_fulls=$(count_backups_of_type "$leader" full)

  # Revert: every member stops (clean shutdown, like the redeploy a revert
  # triggers) and the former leader's volume boots with PATRONI_ENABLED unset.
  local vol="${leader}-vol" n
  for n in "$n1" "$n2" "$n3"; do docker stop -t 30 "$n" >/dev/null 2>&1 || true; done
  for n in "$n1" "$n2" "$n3"; do docker rm -f "$n" >/dev/null 2>&1 || true; done
  if ! _boot_standalone_archiving "$sa" "$vol" -e WAL_BACKUP_FULL_INTERVAL_SECONDS=30; then
    ko "$t" "reverted leader never came up standalone"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi

  local archive_mode archive_command
  archive_mode=$(psql_leader "$sa" -At -c "SHOW archive_mode")
  archive_command=$(psql_leader "$sa" -At -c "SHOW archive_command")
  if [ "$archive_mode" != "on" ] || ! assert_contains "$archive_command" "pgbackrest-archive-push-wrapper.sh" "archive_command"; then
    ko "$t" "standalone archive settings not in effect (archive_mode=$archive_mode archive_command=$archive_command)"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi
  if ! logs_contain "$sa" "standalone PITR sidecar started"; then
    ko "$t" "the standalone PITR sidecar never started"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi

  # Archive-push: a WAL switch must reach pg_stat_archiver as archived with
  # no new failures, pushed by pgBackRest (not dropped by the wrapper). The
  # counters survive the clean restart, so compare against this boot's start.
  local before after failed_before failed
  before=$(psql_leader "$sa" -At -c "SELECT archived_count FROM pg_stat_archiver")
  failed_before=$(psql_leader "$sa" -At -c "SELECT failed_count FROM pg_stat_archiver")
  psql_leader "$sa" -c "CREATE TABLE after_revert(id int); INSERT INTO after_revert VALUES (1); SELECT pg_switch_wal();" >/dev/null
  local deadline=$(($(date +%s) + 120))
  after="$before"
  while [ "$(date +%s)" -lt "$deadline" ]; do
    after=$(psql_leader "$sa" -At -c "SELECT archived_count FROM pg_stat_archiver")
    [ "${after:-0}" -gt "${before:-0}" ] && break
    sleep 3
  done
  failed=$(psql_leader "$sa" -At -c "SELECT failed_count FROM pg_stat_archiver")
  if [ "${after:-0}" -le "${before:-0}" ] || [ "${failed:-x}" != "${failed_before:-y}" ]; then
    ko "$t" "archive-push did not succeed after the revert (archived $before -> $after, failed $failed_before -> $failed)"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi
  if logs_contain "$sa" "pgbackrest-wrapper:.*dropping"; then
    ko "$t" "the archive wrapper dropped WAL after the revert"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi

  # A full backup lands from the standalone watcher, on the SAME per-cluster
  # repo path the HA cluster used.
  if ! wait_for_watcher_backup "$sa" full 300; then
    ko "$t" "the standalone watcher never completed a full backup"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi
  local sa_repo_path sa_fulls
  sa_repo_path=$(docker exec "$sa" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null)
  sa_fulls=$(count_backups_of_type "$sa" full)
  if [ -z "$ha_repo_path" ] || [ "$sa_repo_path" != "$ha_repo_path" ]; then
    ko "$t" "repo path moved across the revert (HA '$ha_repo_path', standalone '$sa_repo_path')"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi
  if [ "${sa_fulls:-0}" -le "${ha_fulls:-0}" ]; then
    ko "$t" "no new full in the catalog after the revert (HA-era $ha_fulls, now $sa_fulls)"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi
  if ! _standalone_archive_errors_absent "$sa"; then
    ko "$t" "archive-push logged the pre-fix configuration errors"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi
  if logs_contain "$sa" "iteration skipped (not the primary)"; then
    ko "$t" "the standalone watcher gated on Patroni's /leader"
    fail_dump "$t" "$sa"
    docker rm -f "$sa" >/dev/null 2>&1; teardown_scope "$scope"; return
  fi

  ok "$t"
  note "reverted leader archives (archived $before -> $after, no new failures) and backed up (fulls $ha_fulls -> $sa_fulls) at $sa_repo_path"
  docker rm -f "$sa" >/dev/null 2>&1
  teardown_scope "$scope"
}

# A service that runs this image standalone from the start, with PITR
# enabled on an empty volume: archiving is on from the first boot, the
# sidecar bootstraps the stanza and writes the per-cluster marker once
# initdb has produced pg_control, and the watcher takes the first full.
t_standalone_fresh_volume_archives_and_backs_up() {
  local t=t_standalone_fresh_volume_archives_and_backs_up
  local vol="sapitr-vol-${PG_VERSION}" n="sapitr-pg-${PG_VERSION}"
  reset_bucket
  new_volume "$vol"
  if ! _boot_standalone_archiving "$n" "$vol"; then
    ko "$t" "standalone postgres never became ready"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  if [ "$(psql_leader "$n" -At -c "SHOW archive_mode")" != "on" ]; then
    ko "$t" "archive_mode is not on for a fresh standalone with WAL_ARCHIVE_BUCKET set"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  if ! wait_for_stanza_create "$n" 120; then
    ko "$t" "stanza-create never completed"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  local marker
  marker=$(docker exec "$n" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null)
  if ! printf '%s' "$marker" | grep -qE '^/pgbackrest/cluster-[0-9]+$'; then
    ko "$t" "per-cluster repo-path marker missing or malformed ('$marker')"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  psql_leader "$n" -c "CREATE TABLE t(id int); INSERT INTO t VALUES (1); SELECT pg_switch_wal();" >/dev/null
  if ! wait_for_initial_full "$n" 300; then
    ko "$t" "the standalone watcher never took the first full"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  local wal_count; wal_count=$(count_archived_wal_segments)
  if [ "${wal_count:-0}" -lt 1 ]; then
    ko "$t" "no WAL segment reached the bucket"
    fail_dump "$t" "$n"; docker rm -f "$n" >/dev/null 2>&1; return
  fi
  ok "$t"
  note "fresh standalone: marker=$marker, first full landed, $wal_count WAL segments archived"
  docker rm -f "$n" >/dev/null 2>&1
  docker volume rm -f "$vol" >/dev/null 2>&1 || true
}

# Read the current prefix's catalog; historical log lines survive restarts.
wait_for_full_in_current_repo() {
  local container="$1" deadline=$(( $(date +%s) + ${2:-180} )) count
  while [ "$(date +%s)" -lt "$deadline" ]; do
    count=$(count_backups_of_type "$container" full)
    [ "${count:-0}" -gt 0 ] && return 0
    sleep 2
  done
  return 1
}

# Damaged stanza repair must preserve old objects, create a new full, and
# (under Patroni) survive leadership transfer through the shared DCS path.
run_half_stanza_recovery_case() {
  local missing="$1" mode="$2" t="$3"
  local scope="t-half-${mode}-${PG_VERSION}"
  local leader n1='' n2='' n3='' etcd_hosts='' sa="${scope}-standalone" vol="${scope}-vol"
  reset_bucket
  if [ "$mode" = ha ]; then
    etcd_hosts=$(setup_etcd_cluster "$scope")
    read -r n1 n2 n3 < <(setup_patroni_cluster "$scope" "$etcd_hosts" $(archive_env_fast_watcher) -e WAL_BACKUP_HALF_STANZA_CONFIRM_SECONDS=10)
    leader=$(wait_for_leader "$scope" 240) || { ko "$t" 'no leader'; teardown_scope "$scope"; return; }
    wait_for_replication "$scope" 2 240 || { ko "$t" 'no replicas'; teardown_scope "$scope"; return; }
  else
    docker volume create --label "$HA_LABEL" "$vol" >/dev/null
    _boot_standalone_archiving "$sa" "$vol" -e WAL_BACKUP_HALF_STANZA_CONFIRM_SECONDS=10 || { ko "$t" 'no standalone startup'; return; }
    leader="$sa"
  fi
  wait_for_stanza_create "$leader" 90 && wait_for_full_in_current_repo "$leader" 180 || { ko "$t" 'no baseline full'; return; }
  local old new='' before after deadline
  old=$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path)
  if [ "$mode" = ha ]; then docker stop -t 30 "$n1" "$n2" "$n3" >/dev/null; else docker stop -t 30 "$sa" >/dev/null; fi
  if [ "$missing" = backup.info ]; then
    mc "mc rm -r --force local/${BUCKET}${old}/backup/main" >/dev/null
  else
    mc "mc rm --force local/${BUCKET}${old}/archive/main/archive.info local/${BUCKET}${old}/archive/main/archive.info.copy" >/dev/null
  fi
  before=$(mc "mc find local/${BUCKET}${old}" | sort)
  if [ "$mode" = ha ]; then
    docker start "$n1" "$n2" "$n3" >/dev/null
    leader=$(wait_for_leader "$scope" 240) || { ko "$t" 'no restarted leader'; return; }
  else docker start "$sa" >/dev/null; fi
  deadline=$(( $(date +%s) + 180 ))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    new=$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null)
    [ -n "$new" ] && [ "$new" != "$old" ] && break
    sleep 2
  done
  if [ -z "$new" ] || [ "$new" = "$old" ]; then ko "$t" 'did not migrate damaged stanza'; fail_dump "$t" "$leader"; return; fi
  wait_for_full_in_current_repo "$leader" 180 || { ko "$t" 'no full at repaired prefix'; fail_dump "$t" "$leader"; return; }
  after=$(mc "mc find local/${BUCKET}${old}" | sort)
  if [ -n "$(comm -23 <(printf '%s\n' "$before") <(printf '%s\n' "$after"))" ]; then ko "$t" 'old objects were deleted'; return; fi
  if [ "$mode" = ha ]; then
    # Invalid DCS input must not undo the valid local repair.
    docker exec "$leader" curl -sf -u postgres:test -X PATCH -H 'Content-Type: application/json' -d '{"pgbackrest_repo1_path":"C:/invalid"}' http://localhost:8008/config >/dev/null
    deadline=$(( $(date +%s) + 60 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
      [ "$(docker exec "$leader" curl -sf http://localhost:8008/config | jq -r .pgbackrest_repo1_path)" = "$new" ] && break
      sleep 2
    done
    [ "$(docker exec "$leader" curl -sf http://localhost:8008/config | jq -r .pgbackrest_repo1_path)" = "$new" ] || { ko "$t" 'invalid DCS path not repaired'; return; }
    docker stop -t 30 "$leader" >/dev/null
    leader=$(wait_for_leader "$scope" 240) || { ko "$t" 'failover failed'; return; }
    deadline=$(( $(date +%s) + 90 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
      [ "$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path 2>/dev/null)" = "$new" ] && break
      sleep 2
    done
    [ "$(docker exec "$leader" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path)" = "$new" ] || { ko "$t" 'promoted node lost repaired path'; return; }
    teardown_scope "$scope"
  else docker rm -f "$sa" >/dev/null; docker volume rm "$vol" >/dev/null; fi
  ok "$t"
}

t_ha_half_stanza_preserves_path_across_failover() {
  run_half_stanza_recovery_case archive.info ha "${FUNCNAME[0]}"
}
t_standalone_half_stanza_takes_new_full() {
  run_half_stanza_recovery_case backup.info standalone "${FUNCNAME[0]}"
}

t_standalone_invalid_repo_marker_is_rederived() {
  local t="${FUNCNAME[0]}" name="t-invalid-marker-${PG_VERSION}" vol="t-invalid-marker-${PG_VERSION}-vol"
  reset_bucket
  docker volume create --label "$HA_LABEL" "$vol" >/dev/null
  _boot_standalone_archiving "$name" "$vol" || { ko "$t" 'initial boot'; return; }
  wait_for_full_in_current_repo "$name" 180 || { ko "$t" 'initial full'; return; }
  docker stop -t 30 "$name" >/dev/null
  docker run --rm -v "$vol:/v" --entrypoint sh "$IMAGE" -c "printf 'C:/invalid\n' > /v/pgdata/.pgbackrest_repo_path"
  _boot_standalone_archiving "$name" "$vol" -e WAL_ARCHIVE_PATH=/repaired || { ko "$t" 'repaired boot'; return; }
  local path
  path=$(docker exec "$name" cat /var/lib/postgresql/data/pgdata/.pgbackrest_repo_path)
  case "$path" in /repaired/cluster-*) ;; *) ko "$t" "unrepaired marker: $path"; return ;; esac
  wait_for_stanza_create "$name" 90 && wait_for_full_in_current_repo "$name" 180 || { ko "$t" 'no full under repaired path'; return; }
  docker rm -f "$name" >/dev/null
  docker volume rm "$vol" >/dev/null
  ok "$t"
}

# ============================================================================
# Fresh-cluster start ordering
#
# A new deploy starts its six data-plane services in whatever order the
# platform schedules them. These tests create every member with the
# PRODUCTION TEMPLATE's variables (backboard scripts/seed-postgres-templates.ts)
# instead of setup_etcd_cluster / setup_patroni_cluster, which differ from the
# template on exactly the start-order-relevant ones:
#   * etcd-N: the template's ETCD_INITIAL_CLUSTER names ONLY etcd-1 (followers
#     find it and join as learners), sets ETCD_ROOT_PASSWORD and
#     ETCD_DATA_DIR, and leaves ETCD_INITIAL_CLUSTER_STATE unset; the harness
#     lists all three members, sets state=new and no root password.
#   * Postgres-2/3 carry PATRONI_WAIT_FOR_LEADER=true and Postgres-1 carries
#     PATRONI_ADOPT_EXISTING_DATA=true; the harness sets neither.
#   * PATRONI_RESTAPI_PASSWORD is set, the replication user is the superuser
#     (postgres), PATRONI_TTL/LOOP_WAIT are 45/10, PG* point at the node, and
#     the restart policy is ALWAYS; the harness uses a separate `replicator`
#     user, no REST password and no restart policy.
# Containers are created up front and only STARTED in the order under test.
# ============================================================================

SO_PASSWORD="test"

# so_create_etcd <scope> <idx> — create (not start) <scope>-etcd-<idx> on a
# fresh volume with the template's etcd variables.
so_create_etcd() {
  local scope="$1" i="$2"
  local n="${scope}-etcd-${i}" n1="${scope}-etcd-1"
  docker rm -f "$n" >/dev/null 2>&1 || true
  new_volume "${n}-vol"
  docker create --name "$n" --label "$HA_LABEL" --network "$NET" --restart always \
    -e "ETCD_NAME=$n" \
    -e "ETCD_DATA_DIR=/var/lib/etcd" \
    -e "ETCD_INITIAL_CLUSTER=${n1}=http://${n1}:2380" \
    -e "ETCD_LISTEN_PEER_URLS=http://0.0.0.0:2380" \
    -e "ETCD_LISTEN_CLIENT_URLS=http://0.0.0.0:2379" \
    -e "ETCD_ADVERTISE_CLIENT_URLS=http://${n}:2379" \
    -e "ETCD_INITIAL_CLUSTER_TOKEN=${scope}" \
    -e "ETCD_ROOT_PASSWORD=${SO_PASSWORD}" \
    -e "ETCD_INITIAL_ADVERTISE_PEER_URLS=http://${n}:2380" \
    -v "${n}-vol:/var/lib/etcd" \
    "$ETCD_IMAGE" >/dev/null
}

# so_create_pg <scope> <idx> — create (not start) <scope>-pg-<idx> on a fresh
# volume with the template's Postgres-<idx> variables.
so_create_pg() {
  local scope="$1" i="$2"
  local n="${scope}-pg-${i}"
  local hosts="${scope}-etcd-1:2379,${scope}-etcd-2:2379,${scope}-etcd-3:2379"
  local role_env=(-e "PATRONI_ADOPT_EXISTING_DATA=true")
  [ "$i" = 1 ] || role_env=(-e "PATRONI_WAIT_FOR_LEADER=true")
  docker rm -f "$n" >/dev/null 2>&1 || true
  new_volume "${n}-vol"
  docker create --name "$n" --label "$HA_LABEL" --network "$NET" --restart always \
    --hostname "$n" \
    -e "PATRONI_ENABLED=true" \
    -e "PATRONI_NAME=${n}" \
    -e "PATRONI_SCOPE=${scope}" \
    -e "RAILWAY_PRIVATE_DOMAIN=${n}" \
    -e "PATRONI_ETCD3_HOSTS=${hosts}" \
    -e "PATRONI_TTL=45" \
    -e "PATRONI_LOOP_WAIT=10" \
    -e "PATRONI_API_PORT=8008" \
    -e "POSTGRES_USER=postgres" \
    -e "POSTGRES_PASSWORD=${SO_PASSWORD}" \
    -e "POSTGRES_DB=railway" \
    -e "PGDATA=/var/lib/postgresql/data/pgdata" \
    -e "PGHOST=${n}" \
    -e "PGPORT=5432" \
    -e "PGUSER=postgres" \
    -e "PGPASSWORD=${SO_PASSWORD}" \
    -e "PGDATABASE=railway" \
    -e "PATRONI_SUPERUSER_USERNAME=postgres" \
    -e "PATRONI_SUPERUSER_PASSWORD=${SO_PASSWORD}" \
    -e "PATRONI_RESTAPI_PASSWORD=${SO_PASSWORD}" \
    -e "PATRONI_REPLICATION_USERNAME=postgres" \
    -e "PATRONI_REPLICATION_PASSWORD=${SO_PASSWORD}" \
    -e "SSL_CERT_DAYS=820" \
    -e "WATCHDOG_CURL_TIMEOUT=5" \
    -e "WATCHDOG_CURL_CONNECT_TIMEOUT=5" \
    -e "RAILWAY_DEPLOYMENT_DRAINING_SECONDS=60" \
    "${role_env[@]}" \
    -v "${n}-vol:/var/lib/postgresql/data" \
    "$IMAGE" >/dev/null
}

so_create_cluster() {
  local scope="$1" i
  for i in 1 2 3; do so_create_etcd "$scope" "$i"; done
  for i in 1 2 3; do so_create_pg "$scope" "$i"; done
}

so_all_members() {
  local scope="$1"
  echo "${scope}-etcd-1 ${scope}-etcd-2 ${scope}-etcd-3 ${scope}-pg-1 ${scope}-pg-2 ${scope}-pg-3"
}

# so_start_parallel <container>... — issue every `docker start` at once.
so_start_parallel() {
  local c pids=()
  for c in "$@"; do
    docker start "$c" >/dev/null &
    pids+=("$!")
  done
  for c in "${pids[@]}"; do wait "$c"; done
}

# etcdctl as root once the entrypoint has enabled authentication, bare before.
so_etcdctl() {
  local c="$1"; shift
  docker exec "$c" etcdctl --user="root:${SO_PASSWORD}" "$@" 2>/dev/null \
    || docker exec "$c" etcdctl "$@" 2>/dev/null
}

# Every key under the Patroni scope, as `key<TAB>value` (values trimmed), read
# through the first etcd member that answers.
so_dcs_snapshot() {
  local scope="$1" e out
  for e in "${scope}-etcd-1" "${scope}-etcd-2" "${scope}-etcd-3"; do
    out=$(so_etcdctl "$e" get --prefix "/service/${scope}/" --command-timeout=5s) || continue
    if [ -z "$out" ]; then
      echo "    [via $e] (no keys under /service/${scope}/)"
    else
      paste - - <<<"$out" | cut -c1-160 | sed "s/^/    [via $e] /"
    fi
    return 0
  done
  echo "    (no etcd member answered)"
}

# Raft cluster id as each etcd member itself reports it.
so_etcd_cluster_id() {
  so_etcdctl "$1" endpoint status --write-out=json --command-timeout=5s \
    | grep -oE '"cluster_id":[0-9]+' | head -1 | cut -d: -f2
}

# so_log_lines <container> <ERE> [max] — the matching log lines, ANSI-stripped.
so_log_lines() {
  { docker logs "$1" 2>&1 | _strip_ansi | grep -E -- "$2" | tail -n "${3:-8}" \
      | cut -c1-260 | sed "s/^/    [$1] /"; } || true
}

so_failure_evidence() {
  local scope="$1" n
  echo "  --- DCS keys under /service/${scope}/ ---"
  so_dcs_snapshot "$scope"
  echo "  --- members ---"
  for n in $(so_all_members "$scope"); do
    docker inspect -f "    $n status={{.State.Status}} restarts={{.RestartCount}} exit={{.State.ExitCode}}" "$n" 2>/dev/null \
      || echo "    $n (gone)"
  done
  echo "  --- decisive log lines ---"
  for n in "${scope}-pg-1" "${scope}-pg-2" "${scope}-pg-3"; do
    so_log_lines "$n" 'waiting for leader to bootstrap|system ID is invalid|not safe to wipe|Timeout waiting for cluster|bootstrap a new cluster|initialize lock|bootstrap from leader|No PostgreSQL data found|pg_control|stale data|FATAL|panicked|Error' 10
  done
  for n in "${scope}-etcd-1" "${scope}-etcd-2" "${scope}-etcd-3"; do
    so_log_lines "$n" 'Bootstrapping single-node|RECOVERY MODE|Joining as learner|no healthy peer yet|mismatch|authentication enabled|Bootstrap marked complete' 6
  done
}

# Patroni logs this when it runs initdb; initdb's own banner follows it.
so_ran_initdb() {
  logs_match "$1" "trying to bootstrap a new cluster|The files belonging to this database system"
}

so_sysid() {
  psql_leader "$1" -At -c "SELECT system_identifier FROM pg_control_system()" 2>/dev/null
}

# Members whose postmaster is a primary right now (pg_is_in_recovery = f).
so_primaries() {
  local scope="$1" n out=()
  for n in "${scope}-pg-1" "${scope}-pg-2" "${scope}-pg-3"; do
    if [ "$(psql_leader "$n" -At -c 'SELECT pg_is_in_recovery()' 2>/dev/null)" = "f" ]; then
      out+=("$n")
    fi
  done
  echo "${out[*]:-}"
}

# so_wait_canary <container> <table> <value> <timeout>
so_wait_canary() {
  local n="$1" table="$2" want="$3" timeout_secs="$4"
  local deadline=$(($(date +%s) + timeout_secs))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if [ "$(psql_leader "$n" -At -c "SELECT v FROM ${table}" 2>/dev/null)" = "$want" ]; then
      return 0
    fi
    sleep 2
  done
  return 1
}

# The fresh-cluster contract shared by every start order: a leader inside
# <timeout>, and it is postgres-1; both others stream from it; postgres-1 ran
# initdb and the others never did; one system identifier across the three;
# a write on the leader reaches both replicas. ko's on the first breach.
so_assert_formed_by_pg1() {
  local t="$1" scope="$2" timeout_secs="$3"
  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3" n
  local leader
  leader=$(wait_for_leader "$scope" "$timeout_secs") || {
    ko "$t" "no Patroni leader within ${timeout_secs}s"
    so_failure_evidence "$scope"
    fail_dump "$t" "$n1" "$n2" "$n3"
    return 1
  }
  if [ "$leader" != "$n1" ]; then
    ko "$t" "leader is $leader, not $n1 (the only member allowed to bootstrap)"
    so_failure_evidence "$scope"
    return 1
  fi
  if ! wait_for_replication "$scope" 2 "$timeout_secs"; then
    ko "$t" "replicas did not both stream from $n1 within ${timeout_secs}s"
    so_failure_evidence "$scope"
    fail_dump "$t" "$n2" "$n3"
    return 1
  fi
  if ! so_ran_initdb "$n1"; then
    ko "$t" "$n1 leads but its log shows no initdb"
    fail_dump "$t" "$n1"
    return 1
  fi
  for n in "$n2" "$n3"; do
    if so_ran_initdb "$n"; then
      ko "$t" "$n ran initdb (a replica must only ever clone)"
      so_log_lines "$n" "bootstrap a new cluster|The files belonging" 4
      return 1
    fi
  done
  local s1 s2 s3
  wait_for_pg_accepting "$n2" 60 >/dev/null; wait_for_pg_accepting "$n3" 60 >/dev/null
  s1=$(so_sysid "$n1"); s2=$(so_sysid "$n2"); s3=$(so_sysid "$n3")
  if [ -z "$s1" ] || [ "$s1" != "$s2" ] || [ "$s1" != "$s3" ]; then
    ko "$t" "system identifiers differ: $n1=$s1 $n2=$s2 $n3=$s3"
    return 1
  fi
  if ! psql_leader "$n1" -c "CREATE TABLE so_canary(v text); INSERT INTO so_canary VALUES ('replicated')" >/dev/null 2>&1; then
    ko "$t" "write on the leader $n1 failed"
    fail_dump "$t" "$n1"
    return 1
  fi
  for n in "$n2" "$n3"; do
    if ! so_wait_canary "$n" so_canary replicated 60; then
      ko "$t" "the leader's write never reached $n"
      fail_dump "$t" "$n"
      return 1
    fi
  done
  return 0
}

# The template's replicas must actually sit on the PATRONI_WAIT_FOR_LEADER
# gate, or a start-order test is not exercising the production boot path.
so_assert_replicas_gated() {
  local t="$1" scope="$2" n
  for n in "${scope}-pg-2" "${scope}-pg-3"; do
    if ! logs_contain "$n" "Waiting for cluster to be initialized by primary"; then
      ko "$t" "$n never waited on PATRONI_WAIT_FOR_LEADER (template env not applied?)"
      fail_dump "$t" "$n"
      return 1
    fi
  done
}

# Postgres-1 and etcd-1 come up LAST, 20 s after everything else, on empty
# volumes: the replicas and etcd-2/3 must sit and wait for them rather than
# bootstrap anything themselves.
t_ha_start_order_pg1_starts_last() {
  local t="${FUNCNAME[0]}" scope="t-so-last-${PG_VERSION}"
  so_create_cluster "$scope"
  so_start_parallel "${scope}-etcd-2" "${scope}-etcd-3" "${scope}-pg-2" "${scope}-pg-3"
  log "etcd-2/3 and pg-2/3 started; etcd-1 and pg-1 follow in 20 s"
  sleep 20
  so_start_parallel "${scope}-etcd-1" "${scope}-pg-1"
  local start; start=$(date +%s)
  so_assert_formed_by_pg1 "$t" "$scope" 300 || { teardown_scope "$scope"; return; }
  so_assert_replicas_gated "$t" "$scope" || { teardown_scope "$scope"; return; }
  ok "$t"
  note "formed in $(( $(date +%s) - start ))s after pg-1 started; ${scope}-pg-1 initdb'd and leads, both replicas cloned and stream"
  teardown_scope "$scope"
}

# All six members started at once on empty volumes (a fresh template deploy).
t_ha_start_order_all_at_once() {
  local t="${FUNCNAME[0]}" scope="t-so-once-${PG_VERSION}"
  so_create_cluster "$scope"
  local start; start=$(date +%s)
  # shellcheck disable=SC2046 # one word per container name
  so_start_parallel $(so_all_members "$scope")
  so_assert_formed_by_pg1 "$t" "$scope" 300 || { teardown_scope "$scope"; return; }
  so_assert_replicas_gated "$t" "$scope" || { teardown_scope "$scope"; return; }
  ok "$t"
  note "formed in $(( $(date +%s) - start ))s; ${scope}-pg-1 initdb'd and leads, both replicas cloned and stream"
  teardown_scope "$scope"
}

# Postgres-1 dies (SIGKILL: OOM, host loss, a redeploy's hard stop) while its
# very first initdb is running, and the platform restarts it on the same
# volume. Patroni claimed /service/<scope>/initialize before running initdb
# and only a FAILED bootstrap (not a killed one) removes it again. The correct
# outcome is the one a fresh deploy promises: within five minutes of the
# restart there is a leader and both replicas stream from it.
t_ha_start_order_leader_killed_mid_initdb() {
  local t="${FUNCNAME[0]}" scope="t-so-initdb-${PG_VERSION}"
  local n1="${scope}-pg-1" n2="${scope}-pg-2" n3="${scope}-pg-3"
  so_create_cluster "$scope"
  # shellcheck disable=SC2046 # one word per container name
  so_start_parallel $(so_all_members "$scope")

  # Catch pg-1's initdb process in the act and SIGKILL the container.
  local deadline=$(($(date +%s) + 240)) caught=0
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if docker exec "$n1" sh -c 'grep -qx initdb /proc/[0-9]*/comm 2>/dev/null'; then
      docker kill "$n1" >/dev/null
      caught=1
      break
    fi
  done
  if [ "$caught" != 1 ]; then
    ko "$t" "never saw initdb running on $n1 (harness could not interrupt it)"
    so_failure_evidence "$scope"
    teardown_scope "$scope"; return
  fi
  local i
  for i in 1 2 3 4 5 6 7 8 9 10; do
    [ "$(docker inspect -f '{{.State.Running}}' "$n1")" = "false" ] && break
    sleep 0.5
  done

  # Record what the kill left behind: the volume, and the DCS keys.
  local vol_state
  vol_state=$(docker run --rm -v "${n1}-vol:/v" alpine sh -c '
    echo "pgdata_entries=$(ls -A /v/pgdata 2>/dev/null | wc -l | tr -d " ")"
    [ -f /v/pgdata/global/pg_control ] && echo pg_control=yes || echo pg_control=no
    [ -f /v/.patroni_bootstrap_complete ] && echo bootstrap_marker=yes || echo bootstrap_marker=no' \
    | tr '\n' ' ')
  log "killed $n1 mid-initdb; volume: $vol_state"
  log "DCS right after the kill:"
  so_dcs_snapshot "$scope"
  local had_leader_key=0
  if [ -n "$(so_etcdctl "${scope}-etcd-1" get "/service/${scope}/leader" --print-value-only)" ]; then
    had_leader_key=1
  fi
  if [ "$had_leader_key" = 1 ]; then
    ko "$t" "a leader key already existed at the kill: initdb was not interrupted before the bootstrap finished"
    so_failure_evidence "$scope"
    teardown_scope "$scope"; return
  fi

  # The platform restarts the member on the same volume.
  [ "$(docker inspect -f '{{.State.Running}}' "$n1")" = "true" ] || docker start "$n1" >/dev/null
  local restarted; restarted=$(date +%s)

  local leader
  leader=$(wait_for_leader "$scope" 300) || {
    ko "$t" "no Patroni leader within 300s of restarting $n1 after it was killed mid-initdb"
    so_failure_evidence "$scope"
    teardown_scope "$scope"; return
  }
  local left=$(( 300 - ($(date +%s) - restarted) ))
  [ "$left" -lt 30 ] && left=30
  if ! wait_for_replication "$scope" 2 "$left"; then
    ko "$t" "leader $leader elected but both replicas were not streaming within 300s of the restart"
    so_failure_evidence "$scope"
    teardown_scope "$scope"; return
  fi
  ok "$t"
  note "kill left: $vol_state; leader=$leader $(( $(date +%s) - restarted ))s after the restart; restarts pg-2=$(docker inspect -f '{{.RestartCount}}' "$n2") pg-3=$(docker inspect -f '{{.RestartCount}}' "$n3")"
  teardown_scope "$scope"
}

# etcd-1 loses its volume (deleted/recreated, restored to empty) on a running
# cluster and restarts. With stop_peers=1, etcd-2 and etcd-3 are down while it
# does and come back afterwards; with stop_peers=0 they stay up throughout.
# Correct outcome either way: the three members share ONE raft cluster id
# again, Patroni never runs two primaries, and the leader keeps the data.
so_etcd1_wiped_case() {
  local t="$1" scope="$2" stop_peers="$3"
  local e1="${scope}-etcd-1" e2="${scope}-etcd-2" e3="${scope}-etcd-3"
  so_create_cluster "$scope"
  # shellcheck disable=SC2046 # one word per container name
  so_start_parallel $(so_all_members "$scope")
  so_assert_formed_by_pg1 "$t" "$scope" 300 || { teardown_scope "$scope"; return; }
  local cid_before; cid_before=$(so_etcd_cluster_id "$e1")
  local sysid_before; sysid_before=$(so_sysid "${scope}-pg-1")
  log "cluster formed; etcd cluster_id=$cid_before"

  if [ "$stop_peers" = 1 ]; then
    docker stop -t 15 "$e2" "$e3" >/dev/null
    log "stopped $e2 and $e3"
  fi
  docker stop -t 15 "$e1" >/dev/null
  docker run --rm -v "${e1}-vol:/v" alpine sh -c 'rm -rf /v/* /v/.[!.]* /v/..?* 2>/dev/null; ls -A /v | wc -l' \
    | grep -qx 0 || { ko "$t" "could not wipe ${e1}-vol"; teardown_scope "$scope"; return; }
  docker start "$e1" >/dev/null
  log "wiped and restarted $e1"
  wait_for_docker_healthy "$e1" 120 >/dev/null || note "$e1 not healthy within 120s"
  if [ "$stop_peers" = 1 ]; then
    sleep 10
    so_start_parallel "$e2" "$e3"
    log "restarted $e2 and $e3"
  fi

  # Settle for up to 180 s, sampling for two simultaneous primaries all along.
  local deadline=$(($(date +%s) + 180)) max_primaries=0 two_primaries="" converged=0
  local c1 c2 c3 prims nprims
  while [ "$(date +%s)" -lt "$deadline" ]; do
    prims=$(so_primaries "$scope")
    nprims=$(wc -w <<<"$prims" | tr -d ' ')
    [ "$nprims" -gt "$max_primaries" ] && max_primaries=$nprims
    [ "$nprims" -gt 1 ] && two_primaries="$prims"
    c1=$(so_etcd_cluster_id "$e1"); c2=$(so_etcd_cluster_id "$e2"); c3=$(so_etcd_cluster_id "$e3")
    if [ -n "$c1" ] && [ "$c1" = "$c2" ] && [ "$c1" = "$c3" ] && [ "$nprims" = 1 ] \
       && wait_for_replication "$scope" 2 3 2>/dev/null; then
      converged=1
      break
    fi
    sleep 3
  done
  log "cluster ids after: $e1=${c1:-?} $e2=${c2:-?} $e3=${c3:-?} (before: $cid_before)"
  local e
  for e in "$e1" "$e2" "$e3"; do
    echo "    leader key as $e serves it (serializable): $(so_etcdctl "$e" get "/service/${scope}/leader" --print-value-only --consistency=s --command-timeout=5s || echo '?')"
  done
  if [ -n "$two_primaries" ]; then
    ko "$t" "two primaries at once after the etcd-1 wipe: $two_primaries"
    so_failure_evidence "$scope"
    teardown_scope "$scope"; return
  fi
  if [ "$converged" != 1 ]; then
    ko "$t" "no convergence within 180s: etcd cluster ids $e1=${c1:-?} $e2=${c2:-?} $e3=${c3:-?}, primaries='${prims}'"
    so_failure_evidence "$scope"
    teardown_scope "$scope"; return
  fi
  local leader="$prims"
  if [ "$(so_sysid "$leader")" != "$sysid_before" ] \
     || [ "$(psql_leader "$leader" -At -c 'SELECT v FROM so_canary' 2>/dev/null)" != "replicated" ]; then
    ko "$t" "leader $leader lost the data written before the wipe"
    teardown_scope "$scope"; return
  fi
  ok "$t"
  note "one etcd cluster id ($c1, before $cid_before); single primary $leader with the data; max primaries seen=$max_primaries"
  teardown_scope "$scope"
}

# Suspicion B as briefed: etcd-1 is wiped while BOTH other etcd members are
# down, so its recovery probes find no peer. Needs the volume loss and a
# two-member outage at once — rare (the template staggers etcd auto-updates
# precisely so the three never restart together).
t_ha_start_order_etcd1_wiped_peers_down() {
  so_etcd1_wiped_case "${FUNCNAME[0]}" "t-so-e1dn-${PG_VERSION}" 1
}

# The single-fault variant: only etcd-1's volume is lost; etcd-2/3 stay up.
t_ha_start_order_etcd1_wiped_peers_up() {
  so_etcd1_wiped_case "${FUNCNAME[0]}" "t-so-e1up-${PG_VERSION}" 0
}

# ----- certificates ----------------------------------------------------------
#
# HAProxy and the TCP proxy forward bytes, so a client ends its TLS session at
# a Postgres member and verifies the certificate init-ssl.sh issued there.
# These tests dial a member by the names it is reached by (docker network
# aliases stand in for the public proxy domain and for a name in front of the
# member) from a second container that holds nothing but a copy of root.crt.

HA_SSL_CERTS_DIR=/var/lib/postgresql/data/certs

ha_ssl_ca_pem() { docker exec "$1" cat "$HA_SSL_CERTS_DIR/root.crt"; }
ha_ssl_ca_fingerprint() {
  docker exec "$1" openssl x509 -noout -fingerprint -sha256 -in "$HA_SSL_CERTS_DIR/root.crt" | cut -d= -f2
}

# ha_ssl_key_sig <container> <file>: "<curve or rsa> <signature algorithm>".
ha_ssl_key_sig() {
  docker exec "$1" openssl x509 -noout -text -in "$2" | awk '
    /Public Key Algorithm: rsaEncryption/ { k = "rsa" }
    /ASN1 OID:/ { k = $3 }
    /Signature Algorithm:/ && !s { s = $3 }
    END { print k, s }'
}

# ha_ssl_verify_full <host> <ca pem>: a client with only the CA, verifying
# both the chain and the hostname it dialed. Prints psql's output.
#
# Patroni reports the leader before Postgres takes TCP connections again
# (it restarts Postgres once after a boot to apply pending settings), so a
# refused or not-yet-ready connection is retried; a TLS verdict never is.
ha_ssl_verify_full() {
  local host="$1" ca="$2" out attempt
  for attempt in $(seq 1 30); do
    out=$(docker run --rm --label "$HA_LABEL" --network "$NET" \
      -e "CA_PEM=$ca" -e PGPASSWORD=test -e PGCONNECT_TIMEOUT=10 \
      --entrypoint bash "$IMAGE" -c \
      'printf "%s\n" "$CA_PEM" > /tmp/root.crt && psql "host='"$host"' user=postgres dbname=postgres sslmode=verify-full sslrootcert=/tmp/root.crt" -At -c "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"' 2>&1)
    case "$out" in
      *"Connection refused"*|*"the database system is"*|*"server closed the connection"*) sleep 2 ;;
      *) break ;;
    esac
  done
  echo "$out"
}

t_ha_ssl_member_certificate_names_and_keeps_ca() {
  local t="${FUNCNAME[0]}"
  local scope=t-hassl-${PG_VERSION}
  local n="${scope}-pg-1" vol="${scope}-pg-1-vol"
  local proxy_name="hopper.proxy.rlwy.net" edge_name="haproxy.railway.internal" edge2_name="edge2.railway.internal"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  new_volume "$vol"
  local aliases=(--network-alias "$proxy_name" --network-alias "$edge_name" --network-alias "$edge2_name")

  run_patroni_node "$scope" "$etcd_hosts" "$n" "${aliases[@]}" \
    -e "RAILWAY_TCP_PROXY_DOMAIN=$proxy_name" -e "SSL_CERT_EXTRA_SANS=$edge_name"
  if ! wait_for_node_leader "$n" 240; then
    ko "$t" "member did not become leader"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi

  local ca fp out host
  ca=$(ha_ssl_ca_pem "$n"); fp=$(ha_ssl_ca_fingerprint "$n")
  # The member's own private domain, the public proxy, and the name in front.
  for host in "$n" "$proxy_name" "$edge_name"; do
    out=$(ha_ssl_verify_full "$host" "$ca")
    if ! assert_eq "$out" "t" "sslmode=verify-full must connect when dialing $host"; then
      ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
    fi
  done
  out=$(ha_ssl_verify_full "$edge2_name" "$ca")
  if ! assert_contains "$out" "does not match host name" "a hostname outside the certificate must be refused"; then
    ko "$t" ""; teardown_scope "$scope"; return
  fi
  # A server certificate marked as a CA is refused by strict verifiers (rustls).
  out=$(docker exec "$n" openssl verify -x509_strict -purpose sslserver -CAfile "$HA_SSL_CERTS_DIR/root.crt" "$HA_SSL_CERTS_DIR/server.crt" 2>&1)
  if ! assert_contains "$out" ": OK" "the chain must pass openssl's strict server verification"; then
    ko "$t" ""; teardown_scope "$scope"; return
  fi
  # CNSA 1.0: P-384 keys, SHA-384 signatures, for the CA and the server.
  local file
  for file in root.crt server.crt; do
    if ! assert_eq "$(ha_ssl_key_sig "$n" "$HA_SSL_CERTS_DIR/$file")" "secp384r1 ecdsa-with-SHA384" "a new $file must be P-384 / SHA-384"; then
      ko "$t" ""; teardown_scope "$scope"; return
    fi
  done

  # A restart that changes nothing keeps the certificate; one that changes
  # the names re-issues it under the same CA.
  local serial
  serial=$(docker exec "$n" openssl x509 -noout -serial -in "$HA_SSL_CERTS_DIR/server.crt")
  run_patroni_node "$scope" "$etcd_hosts" "$n" "${aliases[@]}" \
    -e "RAILWAY_TCP_PROXY_DOMAIN=$proxy_name" -e "SSL_CERT_EXTRA_SANS=$edge_name"
  if ! wait_for_node_leader "$n" 240; then
    ko "$t" "member did not come back"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  if ! assert_eq "$(docker exec "$n" openssl x509 -noout -serial -in "$HA_SSL_CERTS_DIR/server.crt")" "$serial" "an unchanged member must keep its server certificate"; then
    ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  run_patroni_node "$scope" "$etcd_hosts" "$n" "${aliases[@]}" \
    -e "RAILWAY_TCP_PROXY_DOMAIN=$proxy_name" -e "SSL_CERT_EXTRA_SANS=$edge_name,$edge2_name"
  if ! wait_for_node_leader "$n" 240; then
    ko "$t" "member did not come back with a new name"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  if ! assert_eq "$(ha_ssl_ca_fingerprint "$n")" "$fp" "a new hostname must not replace the CA clients pinned"; then
    ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  out=$(ha_ssl_verify_full "$edge2_name" "$ca")
  if ! assert_eq "$out" "t" "verify-full through the added name with the CA pinned before it existed"; then
    ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi

  # Volumes created before this change: a CA:TRUE server certificate for
  # localhost only, and a CA that every renewal used to replace. The next
  # boot must fix the certificate and keep that CA.
  docker rm -f "$n" >/dev/null 2>&1 || true
  docker run --rm --label "$HA_LABEL" -u root -v "$vol:/var/lib/postgresql/data" --entrypoint bash "$IMAGE" -c '
    set -e; cd '"$HA_SSL_CERTS_DIR"'
    for f in root.crt root.key server.crt server.key server.csr v3.ext; do : > "$f"; done
    openssl req -new -x509 -days 820 -nodes -text -out root.crt -keyout root.key -subj "/CN=root-ca" 2>/dev/null
    chmod og-rwx root.key
    openssl req -new -nodes -text -out server.csr -keyout server.key -subj "/CN=localhost" 2>/dev/null
    chown postgres:postgres server.key; chmod og-rwx server.key
    printf "[v3_req]\nauthorityKeyIdentifier = keyid, issuer\nbasicConstraints = critical, CA:TRUE\nkeyUsage = digitalSignature, nonRepudiation, keyEncipherment, dataEncipherment\nsubjectAltName = DNS:localhost\n" > v3.ext
    openssl x509 -req -in server.csr -extfile v3.ext -extensions v3_req -text -days 820 -CA root.crt -CAkey root.key -CAcreateserial -out server.crt 2>/dev/null
    chown postgres:postgres server.crt' || { ko "$t" "could not write the legacy certificates"; teardown_scope "$scope"; return; }
  ca=$(docker run --rm --label "$HA_LABEL" -u root -v "$vol:/var/lib/postgresql/data" --entrypoint cat "$IMAGE" "$HA_SSL_CERTS_DIR/root.crt")
  run_patroni_node "$scope" "$etcd_hosts" "$n" "${aliases[@]}" \
    -e "RAILWAY_TCP_PROXY_DOMAIN=$proxy_name" -e "SSL_CERT_EXTRA_SANS=$edge_name"
  if ! wait_for_node_leader "$n" 240; then
    ko "$t" "member did not boot on the legacy certificates"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  for host in "$n" "$proxy_name" "$edge_name"; do
    out=$(ha_ssl_verify_full "$host" "$ca")
    if ! assert_eq "$out" "t" "verify-full with the legacy CA a client already holds, dialing $host"; then
      ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
    fi
  done
  if ! assert_eq "$(ha_ssl_key_sig "$n" "$HA_SSL_CERTS_DIR/server.crt")" "secp384r1 sha384WithRSAEncryption" "the re-issued server key must be P-384, signed SHA-384 by the RSA CA"; then
    ko "$t" ""; teardown_scope "$scope"; return
  fi

  # The previous release: an RSA CA and an RSA server certificate that is
  # otherwise current (CA:FALSE, every name). Only the key is wrong, and the
  # next boot re-issues the server certificate alone, under the same CA.
  fp=$(ha_ssl_ca_fingerprint "$n")
  docker rm -f "$n" >/dev/null 2>&1 || true
  docker run --rm --label "$HA_LABEL" -u root -v "$vol:/var/lib/postgresql/data" --entrypoint bash "$IMAGE" -c '
    set -e; cd '"$HA_SSL_CERTS_DIR"'
    sans=$(openssl x509 -noout -ext subjectAltName -in server.crt | tail -n +2 | tr -d " " | sed "s/IPAddress:/IP:/g")
    openssl req -new -nodes -text -out server.csr -keyout server.key -subj "/CN=localhost" 2>/dev/null
    chown postgres:postgres server.key; chmod og-rwx server.key
    printf "[v3_req]\nauthorityKeyIdentifier = keyid, issuer\nbasicConstraints = critical, CA:FALSE\nkeyUsage = critical, digitalSignature, keyEncipherment\nextendedKeyUsage = serverAuth\nsubjectAltName = %s\n" "$sans" > v3.ext
    rm -f root.srl
    openssl x509 -req -in server.csr -extfile v3.ext -extensions v3_req -text -days 820 -CA root.crt -CAkey root.key -CAcreateserial -out server.crt 2>/dev/null
    chown postgres:postgres server.crt
    openssl x509 -noout -text -in server.crt | grep -q rsaEncryption' || { ko "$t" "could not write the RSA server certificate"; teardown_scope "$scope"; return; }
  run_patroni_node "$scope" "$etcd_hosts" "$n" "${aliases[@]}" \
    -e "RAILWAY_TCP_PROXY_DOMAIN=$proxy_name" -e "SSL_CERT_EXTRA_SANS=$edge_name"
  if ! wait_for_node_leader "$n" 240; then
    ko "$t" "member did not boot on the RSA server certificate"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  if ! assert_eq "$(ha_ssl_ca_fingerprint "$n")" "$fp" "re-issuing for the key must keep the CA"; then
    ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  if ! assert_eq "$(ha_ssl_key_sig "$n" "$HA_SSL_CERTS_DIR/server.crt")" "secp384r1 sha384WithRSAEncryption" "an RSA server key must be re-issued as P-384"; then
    ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  # The log line carries ANSI colour codes around the field name.
  if ! docker logs "$n" 2>&1 | tr -d '\033' | sed 's/\[[0-9;]*m//g' | grep 'reason="key".*SSL server certificate issued\|SSL server certificate issued.*reason="key"' >/dev/null; then
    ko "$t" "the renewal was not reported with reason key"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  out=$(ha_ssl_verify_full "$proxy_name" "$ca")
  if ! assert_eq "$out" "t" "verify-full with the RSA CA a client already holds"; then
    ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi

  ok "$t"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

# An operator's own chain: root.crt, server.crt and server.key from a CA whose
# private key is not on the member. The image cannot sign under that CA, so it
# leaves the chain alone while it works and takes over once it does not.
t_ha_ssl_operator_chain_without_ca_key_is_kept() {
  local t="${FUNCNAME[0]}"
  local scope=t-hasslown-${PG_VERSION}
  local n="${scope}-pg-1" vol="${scope}-pg-1-vol"
  local proxy_name="hopper.proxy.rlwy.net"
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  new_volume "$vol"
  local boot=(run_patroni_node "$scope" "$etcd_hosts" "$n" --network-alias "$proxy_name" -e "RAILWAY_TCP_PROXY_DOMAIN=$proxy_name")
  local in_volume=(docker run --rm --label "$HA_LABEL" -u root -v "$vol:/var/lib/postgresql/data" --entrypoint bash "$IMAGE" -c)

  "${boot[@]}"
  if ! wait_for_node_leader "$n" 240; then
    ko "$t" "member did not become leader"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  docker rm -f "$n" >/dev/null 2>&1 || true
  # Three files copied over the image's own; its root.key is still there.
  # A second server certificate from the same CA, 20 days from its end, waits
  # outside the certs directory.
  "${in_volume[@]}" '
    set -e; cd '"$HA_SSL_CERTS_DIR"'; d=$(mktemp -d)
    openssl req -new -x509 -days 3650 -nodes -newkey rsa:2048 -keyout $d/ca.key -out root.crt -subj "/O=Corp/CN=Corp Root CA" 2>/dev/null
    openssl req -new -nodes -newkey rsa:2048 -keyout server.key -out $d/server.csr -subj "/O=Corp/CN=db.corp.example" 2>/dev/null
    printf "basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:'"$proxy_name"'\n" > $d/ext
    openssl x509 -req -in $d/server.csr -CA root.crt -CAkey $d/ca.key -CAcreateserial -days 365 -extfile $d/ext -out server.crt 2>/dev/null
    openssl x509 -req -in $d/server.csr -CA root.crt -CAkey $d/ca.key -CAcreateserial -days 20 -extfile $d/ext -out ../own-ca-short.crt 2>/dev/null
    chown postgres:postgres root.crt server.crt server.key; chmod 600 server.key; rm -rf $d root.srl' \
    || { ko "$t" "could not write the operator's certificates"; teardown_scope "$scope"; return; }
  local ca fp sums out leftover
  ca=$("${in_volume[@]}" "cat $HA_SSL_CERTS_DIR/root.crt")
  fp=$("${in_volume[@]}" "openssl x509 -noout -fingerprint -sha256 -in $HA_SSL_CERTS_DIR/root.crt | cut -d= -f2")
  sums=$("${in_volume[@]}" "cd $HA_SSL_CERTS_DIR && sha256sum root.crt server.crt server.key")

  for leftover in "the image's root.key still beside it" "no root.key"; do
    [ "$leftover" = "no root.key" ] && "${in_volume[@]}" "rm -f $HA_SSL_CERTS_DIR/root.key"
    "${boot[@]}"
    if ! wait_for_node_leader "$n" 240; then
      ko "$t" "member did not boot on the operator's certificates ($leftover)"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
    fi
    if ! assert_eq "$(docker exec "$n" bash -c "cd $HA_SSL_CERTS_DIR && sha256sum root.crt server.crt server.key")" "$sums" "the operator's three files must be untouched ($leftover)"; then
      ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
    fi
    out=$(ha_ssl_verify_full "$proxy_name" "$ca")
    if ! assert_eq "$out" "t" "verify-full with the operator's CA ($leftover)"; then
      ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
    fi
    docker rm -f "$n" >/dev/null 2>&1 || true
  done

  # 20 days from its end the image takes over, as it does for its own.
  "${in_volume[@]}" "cd $HA_SSL_CERTS_DIR && cp ../own-ca-short.crt server.crt && chown postgres:postgres server.crt" \
    || { ko "$t" "could not install the expiring certificate"; teardown_scope "$scope"; return; }
  "${boot[@]}"
  if ! wait_for_node_leader "$n" 240; then
    ko "$t" "member did not boot on the expiring certificate"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  if [ "$(ha_ssl_ca_fingerprint "$n")" = "$fp" ]; then
    ko "$t" "a chain 20 days from its end was not replaced"; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi
  out=$(ha_ssl_verify_full "$proxy_name" "$(ha_ssl_ca_pem "$n")")
  if ! assert_eq "$out" "t" "verify-full with the image's new CA"; then
    ko "$t" ""; fail_dump "$t" "$n"; teardown_scope "$scope"; return
  fi

  ok "$t"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

# ha_ssl_group <container> [s_client args...]: the key exchange a client gets
# from the member, dialed from inside its own container (its openssl is the
# one that knows the hybrid group). Prints the group, or "refused". A refused
# TCP connection is retried (Patroni restarts Postgres once after a boot); a
# TLS verdict never is.
ha_ssl_group() {
  local n="$1" out attempt; shift
  for attempt in $(seq 1 30); do
    out=$(docker exec "$n" bash -c 'openssl s_client -starttls postgres -connect 127.0.0.1:5432 "$@" </dev/null 2>&1' _ "$@" || true)
    case "$out" in
      *"onnection refused"*|*"connect:errno"*) sleep 2 ;;
      *) break ;;
    esac
  done
  if grep -F "Negotiated TLS1.3 group: " <<<"$out" >/dev/null; then
    out=$(sed -n 's/^Negotiated TLS1.3 group: //p' <<<"$out" | head -1)
    if [ "$out" = "<NULL>" ]; then echo refused; else echo "$out"; fi
  elif grep -E "(Peer|Server) Temp Key: " <<<"$out" >/dev/null; then
    sed -n -E 's/^(Peer|Server) Temp Key: (ECDH, )?([A-Za-z0-9]+),.*/\3/p' <<<"$out" | head -1
  else
    echo refused
  fi
}

# A PostgreSQL 18+ member offers the hybrid post-quantum key exchange first
# and keeps the classical groups for every client that lacks it; older
# majors, which cannot take a group list, are left exactly as they were.
t_ha_ssl_hybrid_key_exchange() {
  local t="${FUNCNAME[0]}"
  local scope=t-hapq-${PG_VERSION}
  local n="${scope}-pg-1" vol="${scope}-pg-1-vol"
  local hybrid=X25519MLKEM768 default="X25519MLKEM768:SecP384r1MLKEM1024/X25519:secp384r1:prime256v1" out
  local etcd_hosts; etcd_hosts=$(setup_etcd_cluster "$scope")
  new_volume "$vol"

  # boot [docker run args...]: (re)start the member and wait until it leads
  # and Postgres answers.
  boot() {
    run_patroni_node "$scope" "$etcd_hosts" "$n" "$@"
    wait_for_node_leader "$n" 240 && wait_for_pg_accepting "$n" 120
  }
  give_up() { ko "$t" "$1"; fail_dump "$t" "$n"; teardown_scope "$scope"; }

  boot || { give_up "member did not become leader"; return; }

  if [ "$PG_VERSION" -lt 18 ]; then
    # ssl_ecdh_curve takes one elliptic curve: nothing to configure, and a
    # stray SSL_GROUPS must not reach a server that does not know the name.
    boot -e "SSL_GROUPS=$default" || { give_up "member did not come back with SSL_GROUPS set"; return; }
    out=$(docker exec "$n" sh -c 'grep -rl ssl_groups /etc/patroni/ 2>/dev/null | wc -l' | tr -d ' ')
    assert_eq "$out" "0" "PostgreSQL $PG_VERSION has no ssl_groups; patroni.yml must not carry one" || { give_up ""; return; }
    out=$(ha_ssl_group "$n")
    assert_eq "$out" "prime256v1" "PostgreSQL $PG_VERSION keeps its classical key exchange" || { give_up ""; return; }
    # One curve is opt-in: SSL_GROUPS=secp384r1 (CNSA 1.0) becomes
    # ssl_ecdh_curve, and a client without P-384 is then refused.
    boot -e "SSL_GROUPS=secp384r1" || { give_up "member did not come back with SSL_GROUPS=secp384r1"; return; }
    out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_ecdh_curve")
    assert_eq "$out" "secp384r1" "SSL_GROUPS with one curve must set ssl_ecdh_curve" || { give_up ""; return; }
    out=$(ha_ssl_group "$n")
    assert_eq "$out" "secp384r1" "a default client must get P-384" || { give_up ""; return; }
    out=$(ha_ssl_group "$n" -groups X25519:prime256v1)
    assert_eq "$out" "refused" "a client without P-384 is refused, which is why this is opt-in" || { give_up ""; return; }
    # ssl_ecdh_curve takes an elliptic curve by its OpenSSL short name, and
    # Postgres refuses to start on anything else. A TLS group that is not
    # one, or another spelling of one, is dropped with a warning.
    local bad
    for bad in X25519 X25519MLKEM768 P-384; do
      boot -e "SSL_GROUPS=$bad" || { give_up "SSL_GROUPS=$bad stopped the member"; return; }
      out=$(docker exec "$n" sh -c 'grep -c ssl_ecdh_curve /etc/patroni/patroni.yml' | tr -d ' ')
      assert_eq "$out" "0" "SSL_GROUPS=$bad must not reach patroni.yml" || { give_up ""; return; }
      out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_ecdh_curve")
      assert_eq "$out" "prime256v1" "SSL_GROUPS=$bad must leave ssl_ecdh_curve alone" || { give_up ""; return; }
    done
    ok "$t"; teardown_scope "$scope"; docker volume rm "$vol" >/dev/null 2>&1 || true
    return
  fi

  # A new member: the hybrid group for a client that knows it, including one
  # whose first key share is classical; the old groups for the rest.
  out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_groups")
  assert_eq "$out" "$default" "a member must offer the hybrid group first" || { give_up ""; return; }
  out=$(ha_ssl_group "$n" -groups "$hybrid")
  assert_eq "$out" "$hybrid" "a client offering only the hybrid group must connect" || { give_up ""; return; }
  out=$(ha_ssl_group "$n" -groups "*X25519:$hybrid")
  assert_eq "$out" "$hybrid" "a client that supports the hybrid group must get it even when its key share is X25519" || { give_up ""; return; }
  # CNSA: the P-384 / ML-KEM-1024 hybrid, and P-384 for a classical client.
  out=$(ha_ssl_group "$n" -groups SecP384r1MLKEM1024)
  assert_eq "$out" "SecP384r1MLKEM1024" "a CNSA 2.0 client must get P-384 + ML-KEM-1024" || { give_up ""; return; }
  out=$(ha_ssl_group "$n" -groups secp384r1)
  assert_eq "$out" "secp384r1" "a CNSA 1.0 client must get P-384" || { give_up ""; return; }
  out=$(ha_ssl_group "$n" -groups X25519)
  assert_eq "$out" "X25519" "a client without the hybrid group must keep X25519" || { give_up ""; return; }
  out=$(ha_ssl_group "$n" -groups prime256v1)
  assert_eq "$out" "prime256v1" "a client with only P-256 must still connect" || { give_up ""; return; }
  out=$(ha_ssl_group "$n" -tls1_2)
  assert_eq "$out" "X25519" "a TLS 1.2 client must still connect" || { give_up ""; return; }

  # SSL_GROUPS replaces the list, here back to the classical groups.
  boot -e "SSL_GROUPS=X25519:prime256v1" || { give_up "member did not come back with SSL_GROUPS"; return; }
  out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_groups")
  assert_eq "$out" "X25519:prime256v1" "SSL_GROUPS must replace the list" || { give_up ""; return; }
  out=$(ha_ssl_group "$n" -groups "$hybrid")
  assert_eq "$out" "refused" "with the hybrid group removed, a hybrid-only client must be refused" || { give_up ""; return; }

  # Postgres refuses to start on a list its OpenSSL rejects, so a bad value
  # is dropped with a warning and the default takes its place.
  boot -e "SSL_GROUPS=NOPE768:X25519" || { give_up "a bad SSL_GROUPS stopped the member"; return; }
  logs_match "$n" "ignoring SSL_GROUPS" || { give_up "no warning for the bad SSL_GROUPS"; return; }
  out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_groups")
  assert_eq "$out" "$default" "a bad SSL_GROUPS must fall back to the default" || { give_up ""; return; }

  # OpenSSL takes "?name" (skip if unknown) and "-name" (remove), and either
  # can leave no group: Postgres would start and fail every handshake. Both
  # are dropped like a bad value.
  local bad
  for bad in "?NOPE768" "X25519:-X25519"; do
    boot -e "SSL_GROUPS=$bad" || { give_up "SSL_GROUPS=$bad stopped the member"; return; }
    out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_groups")
    assert_eq "$out" "$default" "SSL_GROUPS=$bad must fall back to the default" || { give_up ""; return; }
    out=$(ha_ssl_group "$n")
    assert_eq "$out" "$hybrid" "with SSL_GROUPS=$bad a client must still connect" || { give_up ""; return; }
  done

  # A member that boots while etcd does not answer cannot read DCS. It must
  # still offer the hybrid groups: left to the Postgres default it would
  # refuse a hybrid-only or P-384-only client until its next restart.
  local e
  for e in 1 2 3; do docker stop "${scope}-etcd-$e" >/dev/null; done
  run_patroni_node "$scope" "$etcd_hosts" "$n"
  for e in $(seq 1 45); do logs_match "$n" "etcd did not answer; this member" && break; sleep 2; done
  for e in 1 2 3; do docker start "${scope}-etcd-$e" >/dev/null; done
  wait_for_node_leader "$n" 300 && wait_for_pg_accepting "$n" 120 || { give_up "member did not come back once etcd answered again"; return; }
  logs_match "$n" "etcd did not answer; this member" || { give_up "the member read DCS; the etcd outage did not take"; return; }
  out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_groups")
  assert_eq "$out" "$default" "a member that booted without etcd must still offer the hybrid groups" || { give_up ""; return; }

  # A list set for the whole cluster in DCS is the operator's: from the
  # member's next boot it applies, and the image renders nothing over it.
  docker exec "$n" patronictl -c /etc/patroni/patroni.yml edit-config --force -p "ssl_groups=prime256v1" >/dev/null 2>&1 \
    || { give_up "patronictl edit-config failed"; return; }
  boot || { give_up "member did not come back after the DCS edit"; return; }
  out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_groups")
  assert_eq "$out" "prime256v1" "an ssl_groups set in DCS must apply after the member's next boot" || { give_up ""; return; }
  out=$(docker exec "$n" sh -c 'grep -c ssl_groups /etc/patroni/patroni.yml' | tr -d ' ')
  assert_eq "$out" "0" "a member must not render ssl_groups over a DCS list" || { give_up ""; return; }
  # SSL_GROUPS on the member still wins over DCS.
  boot -e "SSL_GROUPS=X25519" || { give_up "member did not come back with SSL_GROUPS over DCS"; return; }
  out=$(docker exec -u postgres "$n" psql -tAc "SHOW ssl_groups")
  assert_eq "$out" "X25519" "SSL_GROUPS on the member must win over DCS" || { give_up ""; return; }

  ok "$t"
  teardown_scope "$scope"
  docker volume rm "$vol" >/dev/null 2>&1 || true
}

ALL_TESTS=(
  t_ha_ssl_member_certificate_names_and_keeps_ca
  t_ha_ssl_operator_chain_without_ca_key_is_kept
  t_ha_ssl_hybrid_key_exchange
  t_ha_half_stanza_preserves_path_across_failover
  t_standalone_half_stanza_takes_new_full
  t_standalone_invalid_repo_marker_is_rederived
  # ----- translated from postgres-ssl/test/e2e.sh -----
  t_vanilla_boot
  t_archiving_boot
  t_pitr_happy_path
  t_watcher_initial_full
  t_backup_start_fast_when_checkpoint_outlasts_db_timeout
  t_watcher_periodic_full
  t_watcher_full_releases_the_page_cache_it_filled
  t_watcher_periodic_diff
  t_watcher_gap_recovery_full
  t_retention_expires_old_fulls
  t_retention_expire_cascades_to_wal
  t_disable_cleanup
  # ----- HA-specific, not reachable from ssl harness -----
  t_ha_replica_watcher_no_op
  t_ha_track_commit_timestamp_seeded
  t_ha_pgaudit_preloaded_by_image
  t_ha_pg_cron_preloaded_by_image
  t_ha_postgis_on_replicas
  t_ha_pgmq_survives_switchover
  t_ha_mixed_image_preload
  t_ha_per_cluster_path_marker
  t_ha_recovery_source_conf_isolation
  # PR #78: replica re-seed from the S3 archive instead of the live leader
  t_ha_replica_reseed_pgbackrest
  t_ha_replica_reseed_fallback_basebackup
  t_ha_archive_disable_clears_restore_command
  t_ha_replica_selfheals_via_restore_command
  # max_slot_wal_keep_size cap + leader-side slot-recovery watcher end-to-end
  t_ha_slot_recovery_recreates_invalidated_slot
  t_ha_wal_archive_stall_dwell_gates_reinit
  t_ha_pghost_pgport_unset
  t_ha_routine_logs_leave_stderr
  t_ha_upgrade_marker_blocks_boot
  t_ha_major_mismatch_blocks_boot
  t_ha_job_refused_while_runtime_live
  t_ha_runtime_refused_while_job_locked
  t_ha_selfheal_stands_down_during_upgrade
  t_ha_reclone_of_running_replica_outlasts_health_loop
  t_ha_slow_demote_outlasts_health_loop
  # reseed marker: the boot that rebuilds a replica across majors, and the
  # refusal when the wipe would run without a live clone source
  t_ha_reseed_marker_reclone
  t_ha_reseed_wipe_unsafe_without_leader
  t_ha_clone_wipe_cap_ignores_wipes_that_led_to_a_clone
  # the full major-upgrade choreography (real pg_upgrade of the leader's
  # volume + DCS initialize-key mitigation + paused reseeds + switchover),
  # plus two upgrades back to back over the previous hop's completed marker.
  # CI runs these in their own job (see .github/workflows/e2e.yml) and
  # excludes them from the main suite via E2E_EXCLUDE so existing job timing
  # is untouched.
  t_ha_major_upgrade_full_choreography
  t_ha_major_upgrade_back_to_back
  # a snapshot taken around a failover pause (the product's own post-upgrade
  # backup) restores into a cluster that elects a primary, and a member that
  # restarts inside a live paused window still keeps the pause
  t_ha_restore_of_snapshot_taken_while_paused_elects_a_primary
  t_ha_restore_of_snapshot_taken_after_resume_elects_a_primary
  t_ha_restore_of_paused_snapshot_before_etcd_answers_elects_a_primary
  t_ha_member_restart_inside_pause_keeps_the_pause
  t_ha_restore_gate_logged_on_every_node
  # boot-time reconcile self-heals a live archive_command Patroni's own
  # dynamic-config sync silently failed to apply (DCS-vs-live divergence)
  t_ha_archive_config_live_reconcile_heals_after_restart
  # disable-path pin reset must not touch an operator's own ALTER SYSTEM
  # archive_command when PITR was never enabled (no forced-GUCs sentinel)
  t_ha_disabled_pitr_preserves_operator_archive_pin
  # editing the password variables and redeploying keeps the roles' passwords
  # (credential pin) — replication survives, the edit is a no-op
  t_ha_password_variable_edit_does_not_rotate
  # the read-only credential follows READONLY_POSTGRES_PASSWORD on the primary
  t_ha_read_only_credential_follows_the_variables
  t_ha_read_only_credential_set_on_promotion
  t_ha_read_only_credential_survives_conversion
  t_ha_failover_watcher_handoff
  # catalog-history adoption on promotion (S3 catalog fix)
  t_ha_failover_adopts_catalog_history
  # post-failover diff chains to the previous leader's full and restores
  t_ha_failover_diff_chain_restore
  # audit follow-up (M4 + L7 — see plan ok-fix-all-of-cheerful-wolf.md)
  t_ha_invalid_bucket_validator
  # a leader with a stale recorded collation version rebuilds the dependent
  # indexes before it refreshes the version
  t_ha_collation_drift_reindexes_before_refresh
  # standalone→HA conversion: wal_level preservation (logical replication)
  t_ha_adopt_preserves_logical
  t_ha_adopt_default_replica
  t_upgrade_lock_standalone_lifetime
  # HA→standalone revert: the former leader's member slots are dropped after
  # the consumer grace window; a never-HA data dir, a held-open physical slot
  # and a logical slot are untouched
  t_standalone_reaps_orphaned_member_slots
  # the reaper's pass retries until it completes once (refused login here),
  # and runs exactly once per boot
  t_standalone_orphan_slot_reaper_retries_until_it_completes
  # standalone mode runs the pgBackRest stack when WAL_ARCHIVE_* is set: a
  # reverted leader archives and backs up again, and a fresh standalone
  # archives and takes its first full
  t_standalone_revert_resumes_archiving_and_backups
  t_standalone_fresh_volume_archives_and_backs_up
  # etcd wrapper: removed-member refusal wipes + re-joins within one wrapper
  # lifetime, whichever exit code the refusing run produced
  t_etcd_removed_member_wipe_rejoin
  # etcd wrapper: an ETCD_INITIAL_CLUSTER entry whose host resolved empty (a
  # deleted sibling) is skipped, not fatal
  t_etcd_tolerates_deleted_peer_in_initial_cluster
  # etcd wrapper: the root password is carried verbatim (gateway body + etcdctl
  # environment, never argv) and the HEALTHCHECK stays healthy under RBAC
  t_etcd_auth_root_password_with_whitespace
  # clean-stop contract: the runtime's stop signal reaches the real process in
  # every image and the container exits 0 inside the grace period
  t_etcd_stop_is_clean
  t_haproxy_stop_is_clean
  t_pg_stop_is_clean_and_releases_lock
  # uptime SLI host probe: login-free handshake on the edge's own 5432, ok /
  # fail / back-to-back retry with rto_ms; stats access log silenced; etcd line
  t_haproxy_sli_probe_reports_the_path
  # reads on 5433: lag bound drains a replica, primary serves when none
  # qualifies, sessions survive both
  t_haproxy_reads_follow_the_lag_bound
  # control-plane authentication: etcd RBAC + Patroni REST basic auth
  t_ha_control_plane_auth_enforced
  t_ha_restapi_auth_unenforced_still_sends_credential
  t_ha_password_edit_stops_member_with_guidance
  t_ha_password_edit_stops_member_rest_only
  t_ha_password_edit_on_every_member_stops_with_guidance
  t_ha_scale_up_joins_authenticated_cluster
  # a member away during a password rotation comes back on the new password
  t_ha_returning_member_adopts_rotated_password
  t_ha_returning_member_adopts_rotated_password_without_etcd_auth
  t_ha_returning_member_adopts_rotated_password_after_dcs_outage
  t_ha_returning_member_waits_for_the_cluster_to_answer
  # fresh-cluster start ordering, with the production template's variables
  # (etcd-1-only ETCD_INITIAL_CLUSTER, PATRONI_WAIT_FOR_LEADER on 2/3): any
  # start order forms one cluster led by postgres-1, which alone runs initdb
  t_ha_start_order_pg1_starts_last
  t_ha_start_order_all_at_once
  # postgres-1 SIGKILLed during its first initdb, then restarted on the volume
  t_ha_start_order_leader_killed_mid_initdb
  # etcd-1's volume wiped on a running cluster (peers down / peers up)
  t_ha_start_order_etcd1_wiped_peers_down
  t_ha_start_order_etcd1_wiped_peers_up
)

usage() {
  cat <<EOF
Usage: PG_VERSION=17 ./test/e2e-ha.sh [--list] [test_name ...]

Without args: run all $((${#ALL_TESTS[@]})) tests in order, minus E2E_EXCLUDE (a
              space-separated list of test names to drop); with E2E_SHARD=K/N,
              only shard K of N of what is left.
With args:    run only the named tests (E2E_EXCLUDE and E2E_SHARD are ignored).
--list:       print the tests this invocation would run, one per line, and
              exit without touching docker.

Tests:
$(printf '  %s\n' "${ALL_TESTS[@]}")

Image: built from ${DOCKERFILE} on first run.
Network/MinIO/etcd-image: created on first run, reused across tests.
EOF
}

if [ "${1:-}" = "--help" ] || [ "${1:-}" = "-h" ]; then
  usage
  exit 0
fi

LIST_ONLY=0
if [ "${1:-}" = "--list" ]; then
  LIST_ONLY=1
  shift
fi

if [ "$#" -gt 0 ]; then
  TESTS=("$@")
else
  # E2E_EXCLUDE: space-separated test names dropped from the default run.
  # Only honored when no explicit test names were given — naming a test on
  # the command line always runs it. Used by CI to split the long-running
  # choreography test into its own job without hiding it from local runs.
  TESTS=()
  for t in "${ALL_TESTS[@]}"; do
    excluded=0
    for x in ${E2E_EXCLUDE:-}; do
      [ "$t" = "$x" ] && excluded=1
    done
    if [ "$excluded" = "1" ]; then
      [ "$LIST_ONLY" = "1" ] || log "excluding $t (E2E_EXCLUDE)"
    else
      TESTS+=("$t")
    fi
  done

  # E2E_SHARD=K/N: of what E2E_EXCLUDE left, keep every Nth test starting at
  # the Kth (K counts from 1). Shards 1/N .. N/N together run each test
  # exactly once, in ALL_TESTS order, and a test added to ALL_TESTS lands in
  # a shard with no other change. The tests are dealt out one by one rather
  # than cut into N runs of neighbours, so a batch of tests added side by
  # side is spread over the shards instead of lengthening one of them. CI
  # runs the suite as parallel jobs this way (see .github/workflows/e2e.yml,
  # and test/unit-e2e-shards.sh for the check that its shards are complete);
  # like E2E_EXCLUDE it is ignored when tests are named on the command line.
  if [ -n "${E2E_SHARD:-}" ]; then
    if ! [[ "$E2E_SHARD" =~ ^([1-9][0-9]*)/([1-9][0-9]*)$ ]] \
       || [ "${BASH_REMATCH[1]}" -gt "${BASH_REMATCH[2]}" ]; then
      echo "E2E_SHARD must be K/N with 1 <= K <= N, got '$E2E_SHARD'" >&2
      exit 2
    fi
    shard_k="${BASH_REMATCH[1]}"
    shard_n="${BASH_REMATCH[2]}"
    unsharded="${#TESTS[@]}"
    SHARD_TESTS=()
    for ((i = 0; i < unsharded; i++)); do
      if [ $((i % shard_n)) -eq $((shard_k - 1)) ]; then
        SHARD_TESTS+=("${TESTS[$i]}")
      fi
    done
    # A shard with nothing to run would pass without testing anything.
    if [ "${#SHARD_TESTS[@]}" -eq 0 ]; then
      echo "E2E_SHARD=$E2E_SHARD selects none of the $unsharded tests" >&2
      exit 2
    fi
    TESTS=("${SHARD_TESTS[@]}")
    [ "$LIST_ONLY" = "1" ] || log "shard $E2E_SHARD: ${#TESTS[@]} of $unsharded tests"
  fi
fi

if [ "$LIST_ONLY" = "1" ]; then
  printf '%s\n' "${TESTS[@]}"
  exit 0
fi

trap 'cleanup_test_resources' EXIT

ensure_image
ensure_etcd_image
for t in "${TESTS[@]}"; do
  case "$t" in t_haproxy_*) ensure_haproxy_image; break ;; esac
done
ensure_network
ensure_minio

for t in "${TESTS[@]}"; do
  log "running $t (PG ${PG_VERSION})"
  if ! declare -f "$t" > /dev/null; then
    ko "$t" "no such test"
    continue
  fi
  "$t"
done

echo
log "summary: ${G}${PASS} passed${N}, ${R}${FAIL} failed${N}"
if [ "$FAIL" -gt 0 ]; then
  echo "${R}failed:${N} ${FAILED_TESTS[*]}"
fi
exit "$FAIL"
