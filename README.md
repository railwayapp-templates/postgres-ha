# PostgreSQL High Availability Template for Railway

This template deploys a production-ready, highly-available PostgreSQL cluster on Railway with automatic failover, read replicas, and transparent connection routing.

## Features

- **3-node PostgreSQL cluster** with streaming replication
- **Automatic failover** in <10 seconds using Patroni
- **2 standby replicas** for automatic failover and read scaling
- **HAProxy load balancer** with separate read-write and read-only endpoints
- **Transparent routing** - single endpoint for all database connections
- **Automatic recovery** - failed nodes rejoin as replicas
- **Health monitoring** - Patroni REST API for cluster status
- **Multi-version support** - PostgreSQL 14, 15, 16, 17, and 18
- **pgvector, PostGIS and pgaudit** bundled (pgaudit opt-in, see [Extensions](#extensions))

## Architecture

```
Application
    ↓
HAProxy ← Load balanced endpoint
    ├─ :5432 (read-write) → Primary only
    └─ :5433 (read-only)  → Replicas, those within the lag bound first
    ↓
PostgreSQL Cluster
    ├─ postgres-1 (Leader)  ← Writes + Reads
    ├─ postgres-2 (Standby) ← Reads + Failover ready
    └─ postgres-3 (Standby) ← Reads + Failover ready
         ↓
    etcd (3 nodes) ← Distributed consensus
```

## Services Deployed

1. **postgres-1, postgres-2, postgres-3** - PostgreSQL with Patroni orchestration
2. **etcd-1, etcd-2, etcd-3** - Distributed key-value store for leader election
3. **haproxy** - Load balancer with automatic primary detection

**Total**: 7 services

## Point-in-time recovery (opt-in)

The `postgres-patroni` image ships with [pgBackRest](https://pgbackrest.org/)
installed but dormant. When `WAL_ARCHIVE_BUCKET` is unset, the image
behaves identically to a vanilla HA Postgres image — no archiving, no
config mutation. When set, the current Patroni leader archives WAL
continuously to S3-compatible storage in **async mode**
(`archive_mode=on`); standbys carry the same config + binary so promotion
instantly enables archiving with no config change.

The image reads a tool-agnostic `WAL_ARCHIVE_*` / `WAL_RECOVER_FROM_*`
env contract. `patroni-runner` translates `WAL_ARCHIVE_*` to pgBackRest's
native `PGBACKREST_REPO1_S3_*` so the main `pgbackrest.conf`'s repo1
always = the cluster's own archive bucket. `WAL_RECOVER_FROM_*` is
materialised in a separate `/etc/pgbackrest/pgbackrest-recovery-source.conf`
(only that file references the source bucket) and is NEVER exported as
env vars — pgBackRest's option resolution is command-line > env > config
> default, so a global env export would silently override the
`--config` we pass during recovery and could leak archive-push to the
source bucket. With this isolation:

- `WAL_ARCHIVE_*` only → standalone archiving cluster. Main conf's
  repo1 = archive bucket.
- `WAL_RECOVER_FROM_*` only → cluster restoring from a source bucket;
  recovery-source conf has the source. After promote the cluster runs
  as plain non-archiving Postgres.
- `WAL_ARCHIVE_*` + `WAL_RECOVER_FROM_*` → restored cluster with PITR
  re-enabled. Main conf's repo1 = own archive bucket (post-promote
  archive-push); recovery-source conf has source bucket (archive-get
  during replay only). Source and own bucket never appear in the same
  config file, so archive-push from the fork can never spray into the
  source bucket.

Operator-facing env contract:

| Env var | Purpose |
|---|---|
| `WAL_ARCHIVE_BUCKET` | bucket name — gates archiving on this cluster |
| `WAL_ARCHIVE_ENDPOINT` | S3-compatible endpoint (e.g. `fly.storage.tigris.dev`) |
| `WAL_ARCHIVE_REGION` | bucket region |
| `WAL_ARCHIVE_KEY` / `WAL_ARCHIVE_SECRET` | bucket credentials |
| `WAL_ARCHIVE_PATH` | path prefix where archive-push writes (default `/pgbackrest`) |
| `WAL_RECOVER_FROM_BUCKET` / `_ENDPOINT` / `_REGION` / `_KEY` / `_SECRET` / `_PATH` | source-bucket coordinates on a PITR-restored cluster; `archive-get` reads source WAL from here during replay. Set by Railway on restore; not normally a manual knob. |
| `POSTGRES_RECOVERY_TARGET_TIME` | ISO 8601 timestamp; stages archive-recovery replay on next start |
| `POSTGRES_ARCHIVE_TIMEOUT` | seconds Postgres waits before forcing a WAL switch (default `60`) |
| `POSTGRES_BASEBACKUP_MAX_RATE` | `--max-rate` for pg_basebackup replica creation (default `20M`; explicit `k`/`M` suffix required, `32k`..`1024M`; invalid values fall back to the default). Raise for an emergency fast re-seed at the cost of leader disk contention. |
| `WAL_BACKUP_FULL_INTERVAL_HOURS` | image-owned full base-backup cadence (default `168` = weekly; `0` disables periodic fulls). Initial / gap-recovery fulls fire regardless. |
| `WAL_BACKUP_DIFF_INTERVAL_HOURS` | image-owned differential base-backup cadence (default `24`; `0` disables) |
| `WAL_BACKUP_RETENTION_FULL` | full backups kept by `pgbackrest expire` (default `4`) |
| `WAL_BACKUP_RETENTION_DIFF` | differentials kept by `pgbackrest expire` (default `14`) |
| `WAL_BACKUP_STALL_SECONDS` | a running base backup whose reported progress has not advanced for this long is killed and retried (default `1800`; the window grows with backup size so large backups are never cut between progress updates; `0` disables) |
| `WAL_HEARTBEAT_DISABLED` | set to `1` to disable the idle-DB WAL heartbeat (advanced; reduces archive cost on quiet DBs at the price of stale PITR ceiling) |

Image-level tuning knobs:

| Env var | Purpose |
|---|---|
| `WAL_DROP_THRESHOLD_MB` | `pg_wal/` size at which the archive-push wrapper drops failing segments to keep Postgres running (default `5120`, matching `archive-push-queue-max`). Outside the `PGBACKREST_*` namespace because pgBackRest treats unknown `PGBACKREST_*` vars as config options and warns about them on every push. |
| `PGBACKREST_ARCHIVE_PUSH_PROCESS_MAX` | parallel workers for `archive-push`. Default auto-sized as `clamp(cpus/8, 2, 8)`. |
| `PGBACKREST_ARCHIVE_GET_PROCESS_MAX` | parallel workers for `archive-get`. Default auto-sized as `clamp(cpus/8, 2, 8)`. |
| `PGBACKREST_BACKUP_PROCESS_MAX` | parallel workers for `backup`. Default `1`, independent of vCPU, to reduce contention with live queries on IOPS-limited volumes. Explicit overrides still win. |
| `PGBACKREST_RESTORE_PROCESS_MAX` | parallel workers for `restore`. Default auto-sized as `clamp(cpus, 1, 32)`. |
| `PGBACKREST_START_FAST` | native pgBackRest option. Default `n` in the image config: spread the backup-start checkpoint instead of forcing a fast one. Set `y` to opt into the previous behavior. Setting it either way also turns off the watcher's own decision below. |

The four worker overrides are template settings, not native pgBackRest
environment options. `patroni-runner` renders them into command-specific
config sections. The image's `pgbackrest` launcher removes these variables
(and the legacy `PGBACKREST_DROP_THRESHOLD_MB` alias) only from pgBackRest's
environment so unknown-option warnings cannot corrupt `info --output=json`.
Native options such as `PGBACKREST_REPO1_PATH` remain available.

Full and differential backups use one worker and `start-fast=n` by default.
This reduces reader concurrency and checkpoint write bursts; it is not a hard
IOPS cap, and backups can take longer to start and finish. WAL shipping,
archive-get, restore worker counts, backup cadence and retention are
unchanged. Redeploy to pick up the new defaults.

Before each backup the watcher reads `checkpoint_timeout` and
`checkpoint_completion_target` from the server. A backup opened without
`start-fast` waits for a spread checkpoint, up to about twice
`checkpoint_completion_target × checkpoint_timeout` when one is already
running, with no byte progress for the stall watchdog to see and under
pgBackRest's 30-minute `db-timeout`. When that worst case reaches the lower
of the two, the watcher adds `--start-fast` (one immediate checkpoint) and
logs why, instead of letting every backup time out. `PGBACKREST_START_FAST`
(`y` or `n`) turns the heuristic off; pgBackRest reads that variable directly
and it wins over the config file.

When `WAL_ARCHIVE_BUCKET` is set, `patroni-runner` writes
`archive_mode=on`, `archive_command='/usr/local/bin/pgbackrest-archive-push-wrapper.sh %p'`,
and `archive_timeout` (default `60`, override via `POSTGRES_ARCHIVE_TIMEOUT`)
into the Patroni-generated cluster config, and renders
`/etc/pgbackrest/pgbackrest.conf` with operator-policy defaults
(`archive-async=y`, `archive-push-queue-max=5GiB`, per-command
`process-max` sized off cgroup-detected vCPU, `compress-type=zst`,
`spool-path=$PGDATA/pgbackrest-spool` so segments staged but not yet
pushed survive container restarts).

Patroni propagates the same config to every node, but under
`archive_mode=on` only the current leader fires `archive_command`. Standbys
hold the pgBackRest binary and config so promotion instantly enables
archiving with no config re-push. Residual failover RPO is `archive_timeout`
(60s) plus failover-detection time; Patroni's promotion logic flushes any
pending `archive_status/.ready` markers on the new leader to close most of
that gap on planned switchover.

**The never-halt guarantee** comes from two thresholds, sized identically
and checked as one combined budget:

- `archive-push-queue-max=5GiB` (image-baked) governs the **spool**.
  Trips when the async worker can't keep up. Generous buffer to absorb
  multi-hour outages — most segments eventually land once it clears.
- `WAL_DROP_THRESHOLD_MB=5120` (default) governs **`pg_wal/` + the spool,
  combined**, when pgbackrest's foreground returns non-zero. The
  `archive_command` is the wrapper script (not pgbackrest directly), which
  sums `pg_wal/` and spool directory sizes on failure and drops segments
  past the threshold to keep Postgres up. Checking the sum — not `pg_wal/`
  alone — matters because the two can each fill for different reasons at
  once (foreground copy-to-spool failing vs. background upload stalled);
  identical-but-independent caps would let a single outage hold up to ~2x
  the intended budget on disk. Only two known no-recovery-possible errors
  (bad creds, deleted bucket) bypass this and drop immediately regardless
  of size — every other failure, including transient S3-side errors, gets
  the same generous combined budget before anything is dropped.

Either threshold tripping truncates the PITR window; the database keeps
running. This is the explicit reason this image uses pgBackRest instead
of wal-g — synchronous `archive_command` shapes halt Postgres on full
`pg_wal`, requiring manual intervention to recover.

`patroni-runner` runs `pgbackrest stanza-create` automatically once
Postgres becomes reachable — idempotent, runs from every node, gated on
`WAL_ARCHIVE_BUCKET` being set (skipped in dual-repo mode so we never
mutate the source's stanza).

**Env-var changes on existing clusters**: `patroni-runner` includes a
one-shot DCS reconcile that runs after Patroni's REST API comes up. When
`WAL_ARCHIVE_BUCKET` is set but DCS lacks archive params (or vice versa),
the reconcile patches DCS via `PATCH /config` so the env-var intent is
authoritative. Because `archive_mode` is `PGC_POSTMASTER`, applying the
patch flags `pending_restart` on the node — operators must run
`patronictl restart <cluster> <node>` (or trigger one redeploy per node
through Railway) for archiving to actually start or stop. The dashboard
PITR enable/disable flow handles the rolling restart automatically; raw
env-var users need one extra restart per node.

### PITR restore creates a new service

Per RFC, PITR restore creates a brand-new Postgres service in the project
(typically a single-node SSL Postgres, not a fresh HA cluster); the
source HA cluster stays online and untouched. The restored service's
volume is populated from the source's snapshot, then booted with
`WAL_RECOVER_FROM_*` pointing at the source's bucket and
`POSTGRES_RECOVERY_TARGET_TIME` set — `archive-get` reads source WAL
during replay. After promote, the restored service has no archive bucket
of its own and runs as plain non-archiving Postgres until the operator
opts in via the standard PITR-enable flow.

Source and restored services therefore never share a write path: there
is no risk of the recovered timeline overwriting the source's ongoing
WAL chain. The previous "mandatory repo-path divergence" guard and the
`.pgbackrest_source_path` sentinel are gone.

For backwards compatibility, when `POSTGRES_RECOVERY_TARGET_TIME` is set
on an HA primary volume directly, `patroni-runner` still creates
`recovery.signal` and writes the matching recovery settings into
`postgresql.auto.conf` before starting Patroni. The `restore_command`
references `--config=/etc/pgbackrest/pgbackrest-recovery-source.conf`
so archive-get during replay reads only the source bucket. Two
filesystem stamps coordinate "exactly once per successful promote":
`.pitr_staging` is written when replay is handed to Postgres,
`.pitr_configured` is written on the boot AFTER Postgres consumes
`recovery.signal` (which it only removes on successful promote). A
failed replay leaves `.pitr_staging` behind WITHOUT `.pitr_configured` —
fix env vars and restart, the next boot re-stages cleanly.

### Image-owned base backups

When `WAL_ARCHIVE_BUCKET` is set, `patroni-runner` spawns a leader-only
backup-watcher task that polls every 60s. Every iteration the watcher
asks the local Patroni REST API (`GET /leader`, 200 = leader, 503 =
replica) — replicas no-op the iteration, so only the current leader
runs backups. After failover the new leader's watcher takes over within
one poll cycle. pgBackRest's stanza locks are the second-line guarantee
against concurrent backups across cluster nodes.

The watcher runs `pgbackrest backup` against the archive bucket when
one of these conditions holds:

1. **Initial backup** — no full has been recorded on this volume.
   Triggers a `--type=full` immediately; pgBackRest brackets the base
   in `pg_backup_start`/`pg_backup_stop` and waits for the closing WAL
   to archive before declaring success, so a broken `archive_command`
   fails the backup loudly instead of producing an unrestorable base.
2. **Gap recovery** — WAL is missing from the bucket: either a segment
   was dropped (by the archive-push wrapper or by pgBackRest's
   `archive-push-queue-max`; both touch
   `$PGDATA/.pgbackrest_gap_pending`) or the bucket has fallen
   `WAL_LAG_GAP_THRESHOLD_SEGMENTS` behind what Postgres handed off. Once
   the bucket receives WAL again, runs a differential so the PITR window
   resumes from a new restore point. The dropped segment itself remains
   unrestorable; everything from the new backup forward is. An
   `archive_command` failure that Postgres retries successfully
   (`pg_stat_archiver.failed_count` grows, nothing is dropped) loses no
   WAL and triggers no backup.
3. **Periodic** — `WAL_BACKUP_FULL_INTERVAL_HOURS` (default 168 h /
   weekly) for fulls, `WAL_BACKUP_DIFF_INTERVAL_HOURS` (default 24 h)
   for differentials. Set either to `0` to disable that schedule.

Every iteration also emits a tiny non-transactional WAL record
(`pg_logical_emit_message`) so `archive_timeout=60` flushes a segment
on idle DBs — without it the picker's "latest restorable" lags
wall-clock by the checkpoint interval (default 5 min) on quiet
services. Disable via `WAL_HEARTBEAT_DISABLED=1`.

State persists at `$PGDATA/.pgbackrest_backup_state` (key=value lines:
`last_full_at`, `last_diff_at`, `last_full_failed_count`). The
bucket-side `pgbackrest --stanza=main info --output=json` is the
canonical source of truth; the local file is a cache that survives
restarts.

**Queue-max-trip detection**: pgBackRest's `archive-push-queue-max` trip
drops segments and reports them to Postgres as archived. The archive-push
wrapper sees the drop in pgBackRest's output and touches the gap marker.
The backup watcher also checks independently, which covers an async
worker that is wedged without dropping anything: every poll
(`WAL_BACKUP_POLL_INTERVAL_SECONDS`, default 60s) it compares
`pg_stat_archiver.last_archived_wal` against the repo's archived
high-water mark (`pgbackrest info --output=json`); once the lag reaches
`WAL_LAG_GAP_THRESHOLD_SEGMENTS` (default 32 ≈ 512 MiB) it enters gap
recovery the same way a wrapper drop does.

### Per-cluster archive paths

Each cluster archives under a sub-prefix derived from its
`system_identifier`:
`${WAL_ARCHIVE_PATH}/cluster-<system_identifier>`. The path is
persisted in `$PGDATA/.pgbackrest_repo_path` so the archive-push
wrapper, the backup watcher, `pgbackrest stanza-create`, and out-of-
band invocations (such as Railway's PITR coverage probe over SSH) all
converge on the same value. `patroni-runner` rewrites the rendered
`/etc/pgbackrest/pgbackrest.conf`'s `repo1-path=` line once
`pg_control` is on disk, so an SSH-driven `pgbackrest info` (which
inherits no shell env from the container) reads the per-cluster path
correctly.

Why per-cluster: a wipe-and-reuse-bucket cycle (operator drops the
data volume, redeploys against the same `WAL_ARCHIVE_BUCKET`) produces
a brand-new `system_identifier` from `initdb`. Without discrimination,
pgBackRest's stanza-create would refuse the new cluster on system-id
mismatch and the new cluster's WAL would never land — silent data loss
for any operator who didn't notice. With per-cluster paths, the new
cluster lands at `cluster-<new_sysid>`, the previous cluster's archive
stays at `cluster-<old_sysid>`, and both histories coexist.

`WAL_RECOVER_FROM_PATH` on a restored cluster must point at the
specific source-side `cluster-<sysid>` sub-prefix the user wants to
restore from — `pgbackrest restore` reads from one path. Railway reads
the bucket's per-cluster sub-prefixes and shows them as separate
"histories" in the restore UI.

### Retention

For PITR-enabled clusters, **`pgbackrest expire` is the sole WAL
retention authority** — no Postgres GUCs, no bucket-side lifecycle
policy. Backup manifests pin the WAL needed to make each backup
restorable; expire releases both together when a backup ages out.
Earlier iterations proposed a bucket-side TTL as a safety net but it's
superfluous: any TTL shorter than expire's horizon would yank WAL out
from under live manifests, and any TTL ≥ that horizon is redundant.

The watcher invokes each `pgbackrest backup` with `--no-expire-auto`,
then calls `pgbackrest expire` as its own step right after a
*successful* backup, removing fulls/diffs beyond
`WAL_BACKUP_RETENTION_FULL` / `WAL_BACKUP_RETENTION_DIFF`, plus the WAL
their manifests no longer pin. Splitting the two matters because
pgBackRest's default (`expire-auto=y`) folds expire into the same
command, so a transient expire failure (e.g. a slow S3-compatible
endpoint on the post-backup listing) would otherwise fail the whole
`backup` invocation even though the backup itself landed and is
durable — leaving the watcher's `last_full_at` unset and re-triggering
a brand new full upload every retry cycle instead of just deferring
retention to the next backup. The default retention (full=4, diff=14,
weekly fulls + daily diffs) covers approximately a four-week PITR
window before the oldest full ages out.

## Major version upgrades

A major upgrade is driven from outside this image: Railway pauses
Patroni failover, stops the leader, runs a one-shot job image carrying both
majors' binaries against the leader's volume, repins the service image, then
rebuilds each replica from the upgraded primary and resumes failover.

While that window is open the job marks the volume with
`.railway-major-upgrade.json` at the **volume root** (PGDATA is replaced
wholesale by `pg_upgrade`, so a marker inside it would not survive). The image
consults that marker in three places, because each of them destroys data if it
ignores it and none of them can see Railway:

| Guard | Without it |
|-------|-----------|
| Boot refuses while the marker is not `completed` | PGDATA can be absent mid-swap; Patroni treats the member as fresh and bootstraps over it |
| Boot refuses when `PG_VERSION` ≠ the image's major | Postgres only refuses deep into startup, and the incomplete-clone wipe may run first |
| The self-heal watcher stands down | **A Patroni DCS pause does not stop this watcher.** A replica it reinitializes mid-upgrade wipes itself and then cannot clone at all — `pg_basebackup` refuses across majors — so it ends up empty rather than rebuilt |

All three are fail-stop and loud: this image never tries to repair a mid-upgrade
volume, because that state belongs to the upgrade workflow.

The image's own major comes from the installed server tree
(`/usr/lib/postgresql/<major>/`), not from the `PG_MAJOR` env var — the tree
is baked into the image, while a stray user-set `PG_MAJOR` service variable
would otherwise refuse every boot of a perfectly matched data directory. The
env is only a fallback when the tree is ambiguous, and a disagreement is
logged with the filesystem winning.

The self-heal standdown is not a one-shot signal: the
`POSTGRES_HA_SELF_HEAL_UPGRADE_STANDDOWN` event re-emits every 6 hours while
the marker persists, carrying the marker's phase and age. A young marker is a
live upgrade window; one aging past hours with no workflow running is stale
debris (e.g. a boot-time removal that failed, reported separately as a
`COMPONENT_ERROR`) that silently keeps self-heal disabled until it is removed.

One marker phase is the exception to fail-stop, because it exists to make the
replica rebuild possible at all: **`{"phase": "reseed"}`**, written by the HA
workflow onto each replica's volume before it pauses failover. Boot is
*allowed* through both guards; if the on-disk `PG_VERSION` differs from the
image's major the runner wipes pgdata — only under the same safety predicate
as the incomplete-clone wipe (dedicated pgdata subdir + a DISTINCT member
holding the DCS leader lock) — and deletes the marker at wipe time, so Patroni
re-clones the member from the upgraded leader. On a matching major the boot
just sheds the marker (the rollback shape). Streaming replication cannot cross
majors, so without this phase the version-mismatch guard would refuse the
exact boot the reseed depends on. The marker also keeps the self-heal watcher
standing down for the window, which is the production path by which that
standdown actually engages.

### Verified end to end against a real cluster

The whole choreography — pause → leader `pg_upgrade` (16→17) → leader on the
new image → per-replica reseed → resume → switchover — has been exercised
against a live 3-node Patroni 4.1.0 + etcd cluster, and is pinned permanently
by `t_ha_major_upgrade_full_choreography` in `test/e2e-ha.sh` (it runs a real
`pg_upgrade` of the leader's volume using postgres-ssl's job image; CI runs it
as its own job). `t_ha_major_upgrade_back_to_back` additionally chains two
hops (15→16→17) on the same cluster and volumes: hop 2's job runs over hop
1's `completed` marker (history, not state — overwritten at the job's own
commit point), the replicas reseed a second time, and a row written between
the hops survives. The load-bearing facts settled here, each of which the
docs are ambiguous about:

- **Stopping a paused member is an unclean stop by design.** Patroni logs
  `Leader key is not deleted and Postgresql is not stopped due paused state`
  and exits without stopping the postmaster, which the container teardown then
  SIGKILLs. The upgrade job's WAL-replay quiesce is therefore the *normal*
  path for an HA leader, not an edge case. The stale leader key simply expires
  via its DCS lease TTL; paused replicas do not take it.
- **The DCS `initialize` key really does hold the old system identifier, and
  the upgraded leader really is refused — but the observed shape is a wedge,
  not a crash.** Under pause Patroni warns `system ID has changed while in
  paused mode. Patroni will exit when resuming unless system ID is reset:
  <old> != <new>` and then sits at `PAUSE: postgres is not running` forever —
  a paused Patroni never starts a stopped postgres, so the redeployed leader
  stays up with the database down. (Unpaused, that warning becomes the fatal
  "belongs to a different cluster" exit.)
- **The minimal mitigation is two calls, both available from inside a member
  container:** delete *only* `/service/<scope>/initialize` via etcd's HTTP v3
  API (`curl -X POST http://$ETCD_HOST/v3/kv/deleterange` with the base64 key
  — `etcdctl` is not in this image; `curl`, `base64` and `PATRONI_ETCD3_HOSTS`
  are), then `POST /restart` to the leader's Patroni REST. A paused Patroni
  honors the explicit restart, starts postgres, logs `PAUSE: acquired session
  lock as a leader`, and writes a fresh `initialize` key carrying the new
  sysid — while `/config`, **including `pause: true` and every dynamic
  postgresql parameter, survives untouched**.
- **`patronictl remove <scope>` is NOT an acceptable substitute** (despite
  being the mitigation Zalando's procedure describes): verified to delete the
  entire `/service/<scope>/` prefix including `/config`, which destroys the
  pause flag — waking failover mid-window — and every dynamic parameter
  (`archive_mode` etc. on PITR clusters).
- **A paused Patroni will not clone a member on its own.** After the reseed
  boot wipes a cross-major pgdata the member sits at `PAUSE: running with
  empty data directory` indefinitely. `POST /reinitialize` *is* honored under
  pause and performs the basebackup clone from the upgraded leader, so the
  reseed walk can stay inside the paused window — but only with that explicit
  kick per replica.
- **Resume ordering matters and must stay last.** The old-major replicas'
  live (paused) Patronis tolerate the new `initialize` key only *because* the
  cluster is paused; resuming before they are rebuilt would make them exit
  fatally on the sysid mismatch, and the restart that follows on the old image
  would consume the reseed marker (matching-major shape), leaving the later
  repin+redeploy refused by the version-mismatch guard.
- Incidentals: `pg_upgrade --link` succeeds on a Patroni-managed data
  directory (`patroni.dynamic.json`, Patroni-rendered conf and pg_hba are not
  blockers); the job container must receive the service's `PGDATA`
  (`…/data/pgdata`) explicitly, because the job image inherits the official
  base image's `PGDATA=/var/lib/postgresql/data` — the volume root, which the
  job refuses (in production the job runs as a deployment of the service and
  inherits its variables); after the mitigated window a real switchover to a
  reseeded replica completes and bumps the timeline.

### A backup taken around the pause

Patroni keeps a copy of the cluster's dynamic config in
`$PGDATA/patroni.dynamic.json` and runs on that copy whenever DCS has no
`/config` key. `pause` is one of its keys, so a volume snapshot taken inside
the paused window carries the pause, and so does one taken in the first
seconds after the resume: Patroni rewrites the copy without an fsync, and a
block-level snapshot keeps the old file until the filesystem commits the
rename (about 5 s on ext4). The post-upgrade backup is taken right after the
resume.

Restoring a cluster backup copies one snapshot onto every member and gives
etcd new empty volumes. Every member would then read `pause: true` from its
own data directory against a DCS that holds nothing: no member initializes
the cluster, takes the leader lock or starts Postgres (`Lock owner: None`,
`PAUSE: postgres is not running`), only a lock holder writes `/config`, and
`PATCH /config` answers 503 while `/config` does not exist. So the runner
decides before Patroni starts: when the copy is paused and etcd has no
`/config` for the scope, it removes `pause` from the copy, keeps every other
setting, and logs `dropping the pause so a primary can be elected`. When etcd
holds `/config`, the copy is left alone, so a member that restarts inside a
real paused window stays paused. With etcd not answering yet, a member whose
copy is paused waits for the answer before starting Patroni, which would wait
for etcd itself. Pinned by
`t_ha_restore_of_snapshot_taken_while_paused_elects_a_primary`,
`t_ha_restore_of_snapshot_taken_after_resume_elects_a_primary`,
`t_ha_restore_of_paused_snapshot_before_etcd_answers_elects_a_primary` and
`t_ha_member_restart_inside_pause_keeps_the_pause`.

## Quick Start

### Deploy to Railway

1. Click "Deploy Template" in Railway marketplace
2. Configure variables (or use defaults):
   - `POSTGRES_USER` - Database username (default: `railway`)
   - `POSTGRES_PASSWORD` - Auto-generated secure password
   - `POSTGRES_DB` - Database name (default: `railway`)
3. Wait for deployment (~2-3 minutes)
4. Connect using the provided `DATABASE_URL`

### Connection Strings

Once deployed, connect to your database via HAProxy:

```bash
# Primary (read-write) - From Railway private network
postgresql://railway:${POSTGRES_PASSWORD}@haproxy.railway.internal:5432/railway

# Replicas (read-only) - For read scaling
postgresql://railway:${POSTGRES_PASSWORD}@haproxy.railway.internal:5433/railway

# From external (via TCP proxy)
postgresql://railway:${POSTGRES_PASSWORD}@${HAPROXY_TCP_PROXY_DOMAIN}/railway
```

HAProxy automatically routes connections:
- **Port 5432**: Routes to current Patroni leader (read-write)
- **Port 5433**: Load-balances across healthy replicas (read-only), preferring the ones within the lag bound. While at least one replica is within it, a replica that has still not replayed WAL it received `HAPROXY_REPLICA_MAX_LAG_SECONDS` ago gets no new connection and keeps the ones it has. When every replica is past the bound, new connections go to all of them again. The port never reaches the primary: with no replica up it refuses the connection.

## Configuration

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `POSTGRES_USER` | `railway` | Database superuser |
| `POSTGRES_PASSWORD` | Auto-generated | Superuser password |
| `POSTGRES_DB` | `railway` | Default database name |
| `PATRONI_SCOPE` | `pg-ha-cluster` | Cluster identifier |
| `PATRONI_TTL` | `30` | Leader lease TTL (seconds) |
| `PATRONI_LOOP_WAIT` | `10` | Health check interval |
| `POSTGRES_NODES` | (required for HAProxy) | Node list in format `host:pgport:patroniport,...` |
| `HAPROXY_MAX_CONN` | `1000` | Maximum concurrent connections |
| `HAPROXY_CHECK_INTERVAL` | `3s` | Backend health check interval |
| `HAPROXY_REPLICA_MAX_LAG_SECONDS` | `10` | How far a replica's replay may be behind what it received and still be preferred for new connections on port 5433, up to `30`. `0` turns the bound off. Needs `HAPROXY_HEALTH_PORT`, and is measured to the precision of the check interval. |

Control-plane credentials (see [Control-plane authentication](#control-plane-authentication)):

| Variable | Where | Effect |
|---|---|---|
| `PATRONI_RESTAPI_PASSWORD` | Postgres nodes | Patroni's REST API requires HTTP Basic auth on every mutating endpoint. The template sets it to the cluster's superuser password. |
| `PATRONI_RESTAPI_USERNAME` | Postgres nodes | Username for the above (default: the superuser name). |
| `ETCD_ROOT_PASSWORD` | etcd nodes | etcd enables authentication with a `root` user holding this password. The template sets it to the cluster's superuser password. |
| `PATRONI_ETCD3_USERNAME` / `PATRONI_ETCD3_PASSWORD` | Postgres nodes | Credential Patroni presents to etcd (default: `root` / the superuser password). |

### Extensions

Besides Postgres's contrib modules, the image ships pgvector, PostGIS and
pgaudit (PGDG's `postgresql-<major>-pgvector`, `postgresql-<major>-postgis-3`
and `postgresql-<major>-pgaudit`), the same set as the standalone postgres-ssl
image. Each is a `CREATE EXTENSION` away on the primary (`vector`, `postgis`,
`pgaudit`), from psql or the dashboard's Extensions card. Replicas need no
step: the catalog replicates and every member's image carries the library.

On Postgres 15 and newer the image also ships
[pgmq](https://github.com/pgmq/pgmq), a message queue built on plain tables
(`CREATE EXTENSION pgmq` on the primary, which a database owner can run
without superuser). It has no PGDG package, so the image build takes its
files from the upstream release tarball, pinned by version and checksum
(`PGMQ_VERSION` and `PGMQ_SHA256` in the Dockerfile, moved together). It is
SQL and PL/pgSQL only: nothing is preloaded, queues replicate like any other
table and a failover keeps their unread messages. Partitioned queues
(`pgmq.create_partitioned`) need pg_partman, which the image does not ship.

pgaudit refuses to load any way but `shared_preload_libraries`, so the image
preloads it next to `pg_stat_statements`. It does so per member: at boot each
member reads the DCS list and writes that list plus the image libraries into
its own `patroni.yml` (`postgresql.parameters`, which Patroni gives precedence
over DCS). DCS itself is seeded with `pg_stat_statements` alone and is never
given pgaudit, because a member still running an older image (mid rolling
redeploy, during the PITR enable flow, or pinned to an older tag) reads the
DCS list and would refuse to start on a library its image lacks. Preloaded
with `pgaudit.log` unset it logs nothing and costs nothing; turning auditing
on is

```bash
psql -c "CREATE EXTENSION pgaudit"            # on the primary; the catalog replicates
patronictl -c /etc/patroni/patroni.yml edit-config --force -p "pgaudit.log=ddl, role"
```

`pgaudit.log` is reload-scoped, so Patroni applies it without a restart.
Audit lines land in each member's server log. To add a library of your own,
put it in the DCS list (`patronictl edit-config -p
"shared_preload_libraries=pg_stat_statements,<yours>"`); each member loads it,
with the image libraries appended, on its next boot (a redeploy).

The image also ships [pg_cron](https://github.com/citusdata/pg_cron) (PGDG's
`postgresql-<major>-cron`, pinned at its 1.6 minor), preloaded per member the
same way as pgaudit, because its scheduler is a background worker that only
starts from `shared_preload_libraries`. It lives in pg_cron's default
database, `postgres`: create the extension there, on the primary, and
schedule jobs into any database.

```sql
-- connected to the postgres database
CREATE EXTENSION pg_cron;
SELECT cron.schedule_in_database('nightly-vacuum', '0 3 * * *', 'VACUUM ANALYZE', 'railway');
```

The scheduler runs on the primary only. After a failover or switchover the
new primary starts its own and carries on with the same jobs, which live in
replicated tables. Each job runs over a connection with no password, which
the cluster's `pg_hba.conf` only accepts on the unix socket, so every member
sets `cron.host` to the socket directory.

The image does not point `cron.database_name` at the application database
because the launcher holds a session in its database from boot, whether or
not the extension is created, and that session blocks `DROP DATABASE`,
`CREATE DATABASE ... TEMPLATE` and `ALTER DATABASE ... RENAME` there (and so
`pg_restore --clean --create`). To move it anyway, `patronictl edit-config -p
"cron.database_name=railway"` and restart the members (`ALTER SYSTEM` and a
restart in standalone mode); the database must exist, or the launcher exits
and is restarted every second with a `FATAL` line each time.

Schedules are in GMT unless `cron.timezone` says otherwise. The launcher
takes one of the `max_worker_processes` slots. A restored copy or a PITR
fork carries the source's `cron.job` rows and runs the same jobs against its
own data: unschedule there what should not run twice. A major version
upgrade needs the upgrade job image to carry pg_cron for both majors, which
postgres-ssl's `Dockerfile.upgrade` does.

### Scaling HAProxy

HAProxy is stateless and can be scaled horizontally via Railway replicas:

```toml
# In haproxy/railway.toml
[deploy]
numReplicas = 3
```

## Monitoring

### Health Checks

Each service exposes health endpoints:

```bash
# PostgreSQL + Patroni
curl http://postgres-1.railway.internal:8008/health
curl http://postgres-1.railway.internal:8008/cluster  # Full cluster status
curl http://postgres-1.railway.internal:8008/primary  # 200 if primary
curl http://postgres-1.railway.internal:8008/replica  # 200 if replica

# etcd
curl http://etcd-1.railway.internal:2379/health   # /health is open; the key-value API needs a token once ETCD_ROOT_PASSWORD is set

# HAProxy stats dashboard (remote clients authenticate with the database account)
curl -u "$PGUSER:$PGPASSWORD" http://haproxy.railway.internal:8404/stats
```

### Cluster Status

Check Patroni cluster status from any PostgreSQL node:

```bash
curl http://postgres-1.railway.internal:8008/cluster
```

Response:
```json
{
  "members": [
    {
      "name": "postgres-1",
      "role": "leader",
      "state": "running",
      "timeline": 1,
      "lag": 0
    },
    {
      "name": "postgres-2",
      "role": "replica",
      "state": "streaming",
      "timeline": 1,
      "lag": 0
    },
    {
      "name": "postgres-3",
      "role": "replica",
      "state": "streaming",
      "timeline": 1,
      "lag": 0
    }
  ]
}
```

### HAProxy Stats

Access the HAProxy stats dashboard at `http://haproxy.railway.internal:8404/stats` for real-time backend health and connection metrics. From inside the HAProxy container the page is open on loopback; any other client authenticates with HTTP Basic auth using `HAPROXY_STATS_USER` / `HAPROXY_STATS_PASSWORD` (default: the `PGUSER` / `PGPASSWORD` the proxy already carries). With no password available, remote access is denied.

Requests to the stats page are not access-logged (the entrypoint reads it every 5s).

### Metrics (OpenTelemetry)

A Postgres node, HA or standalone, sends its own metrics over OTLP when its
variables name an endpoint (`OTEL_EXPORTER_OTLP_ENDPOINT` or
`OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`); without one nothing runs. Railway sets
these variables on a service whose project has custom metrics, and a service
can point them at its own collector instead. Only protobuf over HTTP is
spoken; `OTEL_SDK_DISABLED=true` or `OTEL_METRICS_EXPORTER=none` turns the
exporter off.

Once per `OTEL_METRIC_EXPORT_INTERVAL` (default 60s, at least 10s) the wrapper
reads the statistics views over the local socket and sends, per database (the
first 100 by oid) with the name in `postgresql.database.name`:

- counters: `postgresql.commits`, `postgresql.rollbacks`,
  `postgresql.deadlocks`, `postgresql.temp_files`, `postgresql.temp.io`,
  `postgresql.blks_hit`, `postgresql.blks_read`, `postgresql.tup_returned`,
  `postgresql.tup_fetched`, `postgresql.tup_inserted`,
  `postgresql.tup_updated`, `postgresql.tup_deleted`
- current values: `postgresql.backends`, `postgresql.db_size`,
  `postgresql.database.xid_age` (transactions since the last freeze, the
  distance covered toward wraparound)

A database that is dropped or renamed is gone from the next export. The
exporter starts its instruments over to make that so; with cumulative
temporality the counters then count from zero again, as after a restart.

and for the server:

- `postgresql.database.count`, `postgresql.connection.max`
- `postgresql.connection.count` by `state` (`active`, `idle`,
  `idle in transaction`, `idle in transaction (aborted)`) and
  `postgresql.transaction.oldest_age`, the seconds the longest-open
  transaction has been open. The exporter's own connection is not counted.
- `postgresql.lock.count` by `mode` (`RowExclusiveLock`,
  `AccessExclusiveLock`, ...) and `state` (`granted`, `waiting`). The lock
  every transaction holds on its own id is not counted; a wait on another
  transaction's id, which is what a row-lock wait looks like, is.
- `postgresql.in_recovery`: 1 on a replica, 0 on the primary or a standalone
  server
- on a server with standbys, per `replication_client` (the standby's
  `application_name`, which is its Patroni member name):
  `postgresql.replication.data_delay` (bytes not replayed yet) and
  `postgresql.wal.delay` (seconds, by `operation`: `write`, `flush`,
  `replay`; absent while the standby is idle)
- with `archive_mode` on: `postgresql.archiver.archived` and
  `postgresql.archiver.failed` (WAL segments, counters) and
  `postgresql.archiver.last_archived_age` (seconds)

Where the OpenTelemetry Collector's `postgresql` receiver has the metric, the
name and unit are its own.

### Log streams

A log pipeline that reads severity from the stream (Railway shows stdout as
info and stderr as error) needs routine lines on stdout. Patroni writes its
whole log to stderr and the Postgres server it starts inherits that stream, so
`patroni-runner` reads it and moves each line that names a routine level
(`INFO`, `LOG`, `NOTICE`, `DEBUG`) to stdout. `WARNING`, `ERROR`, `FATAL` and
`PANIC` stay on stderr with their `DETAIL`, `HINT` and `STATEMENT` lines, and
so does a traceback or any line whose level the runner cannot read.

Set `LOG_SEVERITY_SPLIT_DISABLED=1` on a Postgres node to leave everything on
stderr.

### Uptime SLI lines

Each HAProxy replica opens a Postgres handshake on its own port 5432 every 10 seconds, without logging in, and logs the result:

```
sli haproxy primary_up=1 replicas_up=2 replicas_total=3 probe=ok latency_ms=3 region=us-west2
sli haproxy primary_up=0 replicas_up=0 replicas_total=3 probe=fail reason=closed latency_ms=1
sli haproxy primary_up=1 replicas_up=2 replicas_total=3 probe=fail reason=error sqlstate=53300 latency_ms=12
sli haproxy primary_up=1 replicas_up=2 replicas_total=3 probe=ok latency_ms=4 rto_ms=11873
```

The server asking to authenticate is `ok`. An ErrorResponse is `fail` with its SQLSTATE (`53300` = too many clients). An accepted connection closed with no answer is `closed`. No answer within 5 s is `timeout`. After a failure the replica retries once a second until a handshake succeeds; it logs one line per 10-second slot meanwhile, and the first success carries `rto_ms`, the time from the first failed attempt. Every `sli` line ends with ` region=<RAILWAY_REPLICA_REGION>` when the platform sets it. A single-node deployment logs no `sli` line.

Each etcd member logs `sli etcd healthy=1 members=3 members_healthy=3 quorum=1` every 20 seconds. While any member is unhealthy it checks every second, logs on every change (with `seconds_degraded`), and adds `recovery_ms` to the first line after recovery.

## Failover Behavior

### Automatic Failover (Primary Crashes)

**Timeline**:
```
T+0s   postgres-1 (leader) crashes
T+3s   HAProxy health check fails (3s interval)
T+6s   HAProxy marks backend DOWN (fall 3)
T+8s   Patroni elects new leader via etcd
T+10s  HAProxy routes to new primary
```

**Impact**:
- Existing write connections: Dropped (apps retry)
- Existing read connections: Unaffected (if using :5433)
- New connections: Routed to new primary
- **Total downtime**: ~10 seconds

### Automatic Recovery (Failed Node Returns)

When `postgres-1` recovers:

```
T+0s   postgres-1 restarts
T+3s   Patroni registers with etcd
T+4s   Discovers postgres-2 is leader
T+5s   Rejoins as replica
T+10s  Begins streaming replication
T+12s  HAProxy adds to replica pool
```

**Result**: Original primary rejoins as **replica**, not leader.

### Manual Switchover

To manually switch leaders (zero-downtime):

```bash
# From inside any PostgreSQL container
patronictl -c /etc/patroni/patroni.yml switchover

# Follow prompts to select new leader
```

## Reverting to standalone

Unsetting `PATRONI_ENABLED` (what a Railway revert does) boots the same data
directory as plain PostgreSQL. Two things Patroni owned need attention, and
the wrapper handles both:

- **`standby.signal`** — a reverted replica would otherwise start read-only,
  waiting for a primary that no longer exists. The wrapper removes it and the
  node promotes.
- **Member replication slots** — Patroni runs with `use_slots: true`, so the
  leader carries one physical replication slot per member. Slots live in
  PGDATA and survive the revert; PostgreSQL never drops one on its own, and
  an unclaimed slot pins WAL without bound (69 GB observed on a near-empty
  volume). On a data directory Patroni has managed (`patroni.dynamic.json`
  present in PGDATA), the wrapper waits `POSTGRES_ORPHAN_SLOT_GRACE_SECONDS`
  (default 60) after the server accepts connections, then drops every
  physical slot that still has no consumer attached. Logical slots (CDC
  pipelines) are never touched. A physical slot a standby or `pg_receivewal`
  reconnected to within the window is kept. Each drop is logged with the WAL
  it released and emitted as `StandaloneOrphanSlotsDropped` telemetry; the
  WAL itself is reclaimed at the next checkpoint. The pass retries with
  backoff (3 s doubling to 60 s) until it completes once — a server still in
  crash recovery or a refused login must not mean "orphans until the next
  redeploy" — and it is deliberately not periodic: orphans only appear at the
  revert, which is a boot, and a periodic dropper would cost a customer's own
  standby its slot on any outage longer than the window.

## Local Development

Test the cluster locally with Docker Compose:

```bash
docker-compose up -d
```

This starts all 7 services on your local machine.

Connect to the cluster:
```bash
# Read-write (primary)
psql postgresql://railway:railway@localhost:5432/railway

# Read-only (replicas)
psql postgresql://railway:railway@localhost:5433/railway
```

View HAProxy stats:
```bash
open http://localhost:8404/stats
```

## Troubleshooting

### Cluster won't start

1. Check etcd is healthy:
   ```bash
   curl http://etcd-1.railway.internal:2379/health
   ```

2. Check Patroni logs for PostgreSQL services:
   ```
   Railway Dashboard → postgres-1 → Logs
   ```

3. Verify private networking is enabled in Railway project settings

### Split-brain (multiple leaders)

This should never happen due to etcd quorum, but if it does:

1. Stop all PostgreSQL services
2. Clear etcd data: `etcdctl del --prefix /service/`
3. Restart services in order: etcd → postgres-1 → postgres-2 → postgres-3

### High replication lag

Check lag from Patroni API:
```bash
curl http://postgres-2.railway.internal:8008/ | jq '.replication[0].lag'
```

If lag is high (>1GB):
- Check network connectivity between nodes
- Increase `wal_keep_size` in patroni configuration
- Consider increasing PostgreSQL resources

### HAProxy connection errors

1. Check HAProxy stats:
   ```bash
   curl -u "$PGUSER:$PGPASSWORD" http://haproxy.railway.internal:8404/stats
   ```

2. Verify backends are healthy:
   ```bash
   curl http://postgres-1.railway.internal:8008/health
   ```

3. Check HAProxy logs for backend failures

## Cost Estimation

**Resource allocation**:
- 3 PostgreSQL: 2 vCPU, 2GB RAM each + 10GB volume
- 3 etcd: 0.5 vCPU, 512MB RAM each
- 1 HAProxy: 0.5 vCPU, 512MB RAM

**Estimated cost (Railway Pro)**:
- Compute: ~$60-120/month
- Storage: ~$7.50/month (30GB)
- **Total**: ~$70-130/month

**Comparison**:
- AWS RDS Multi-AZ (db.t4g.small): ~$120/month
- GCP Cloud SQL HA: ~$80/month

## Backups

Railway Pro includes automatic volume snapshots:
- Frequency: Daily
- Retention: 6 days (daily), 27 days (weekly), 89 days (monthly)
- Max 10 backups per volume

**Manual backup**:
```bash
pg_dump -h haproxy.railway.internal -U railway railway > backup.sql
```

**Restore from snapshot**:
1. Railway Dashboard → postgres-1 → Volumes → Snapshots
2. Click "Restore" on desired snapshot
3. Create new service from snapshot

## Upgrading PostgreSQL

This template supports PostgreSQL 14, 15, 16, 17, and 18. To upgrade:

1. Create a logical backup:
   ```bash
   pg_dumpall -h haproxy.railway.internal -U railway > cluster_backup.sql
   ```

2. Deploy new template with updated PostgreSQL version

3. Restore data:
   ```bash
   psql -h new-haproxy.railway.internal -U railway < cluster_backup.sql
   ```

4. Update application `DATABASE_URL` to new cluster

5. Delete old cluster after verification

## Read-only credential (opt-in)

Set `READONLY_POSTGRES_PASSWORD` on every Postgres node and the cluster keeps a
second login role beside the main one: it reads every table, view and
sequence of every database and is given no way to change them. It is meant
for whatever only has to look: a dashboard, a report job, an agent.

| Variable | Meaning |
|---|---|
| `READONLY_POSTGRES_PASSWORD` | The role's password. Set: the role exists and can log in. Unset or empty: a role this image created can no longer log in. |
| `READONLY_POSTGRES_USER` | The role's name. Default `railway_readonly`. |

The names these two had first, `READ_ONLY_PASSWORD` and `READ_ONLY_USER`, are
read where the new one is unset or empty.

The variables are the source of truth. A node applies its own when it is the
primary: at boot, and on promotion. Replicas create nothing; they receive the
role through WAL, and it reads on them too. So adding the variable to every
node and redeploying sets the role up on a cluster with years of data, and a
new password is a variable change and a redeploy. Give every node the same
values: while a rolling redeploy leaves them different, the node that became
primary last decides, and the last node to redeploy leaves a primary that
carries the new ones. A standalone server on this image applies them on every
boot.

```
postgresql://railway_readonly:<READONLY_POSTGRES_PASSWORD>@<host>:5432/<database>
```

How it is read-only, and the cases where the role is not set up (each is
logged with the `read-only:` prefix), are the standalone Postgres image's:

- The role is a member of `pg_read_all_data` and holds nothing else, and its
  sessions start with `default_transaction_read_only` on. A session can turn
  that setting off, so the privileges are the guard: the role can still do
  what `PUBLIC` can, which on a cluster first created before PostgreSQL 15
  includes creating tables of its own in schema `public`.
- `pg_read_all_data` covers `pg_authid`, so the role sees every role's
  password verifier. A SCRAM verifier cannot be used to log in; an MD5 one
  can, where `pg_hba.conf` accepts `md5`. The MD5 password of a role whose
  password the node was given (the superuser, the replication user and the
  application user) is stored again as SCRAM, the same password. **While any
  other role that can log in still has an MD5 password the credential is not
  set up**: set that role's password again and redeploy.
- A role named `READONLY_POSTGRES_USER` that this image did not create is left
  exactly as it is; pick another name with `READONLY_POSTGRES_USER`.
- PostgreSQL 13 has no `pg_read_all_data`.

## Collation library changes

An index on a text column is ordered by the collation library (glibc, ICU)
that built it. When a volume ends up under another library version (a
standalone database converted to HA from an image on an older Debian, or a
move of the image's base distro), PostgreSQL warns about a collation version
mismatch on every connection, and rows may no longer be found through those
indexes.

The leader checks for this at boot and on promotion. If a recorded version
differs from the library's, it rebuilds every index that depends on the
changed collation (`REINDEX INDEX CONCURRENTLY`; a plain `REINDEX` for an
exclusion constraint) and only then refreshes the recorded versions. Each
index is logged as `collation-refresh: reindexing <db>.<schema>.<index>`.
Replicas rebuild nothing; they receive the new indexes through WAL.

The rebuild needs free disk for a second copy of each index while it runs,
and writes that copy to WAL. A database whose rebuild failed keeps its old
recorded version, PostgreSQL keeps warning, and the next boot or promotion
tries again.

## Security

- All passwords are auto-generated and encrypted at rest
- Private networking isolates cluster from public internet
- SSL enabled by default for PostgreSQL connections; see [TLS certificates](#tls-certificates) for verifying the server
- Recommend enabling Railway's 2FA for project access

### TLS certificates

Each Postgres member keeps its own certificate authority (`root.crt`,
`root.key`) and a server certificate signed by it in
`/var/lib/postgresql/data/certs`. `init-ssl.sh` runs before Patroni on every
boot and keeps them right. It is the same logic as
[postgres-ssl](https://github.com/railwayapp-templates/postgres-ssl#certificates).

The server certificate names:

| Name | Source |
| --- | --- |
| `localhost` | always |
| the member's private domain | `RAILWAY_PRIVATE_DOMAIN` |
| the member's public TCP proxy domain, if it has one | `RAILWAY_TCP_PROXY_DOMAIN` |
| anything else | `SSL_CERT_EXTRA_SANS`, comma- or space-separated hostnames or IP addresses |

It is issued again when it expires within 30 days, when those names change,
or when it was issued by an older image (those were marked as a CA, which
rustls refuses in a server certificate). A new server certificate is signed
by the CA already on the volume, so a client that holds `root.crt` keeps
verifying the member. The CA is replaced only when it is missing, damaged or
within 30 days of expiry. `SSL_CERT_DAYS` (820) and `SSL_CA_DAYS` (3650) set
the lifetimes.

**Your own certificates.** To serve a certificate from your own CA, replace
`root.crt`, `server.crt` and `server.key` in that directory on every member
(owned by `postgres`, the key with mode 600) and leave the CA's private key
off the member. A member that finds a chain from a CA the image did not
create, with no key to sign under it, keeps the three files as they are and
says so on every boot. The names in that certificate are yours to manage:
`SSL_CERT_EXTRA_SANS` and the domains above are not added to it. The image
takes over again, with a new CA of its own, once the server certificate is
within 30 days of expiry or stops verifying against `root.crt`, so renew it
before then.

**Verifying through HAProxy.** HAProxy and the TCP proxy forward bytes, so a
client that connects to HAProxy ends its TLS session at whichever member is
the primary. For `sslmode=verify-full` through HAProxy's hostnames:

1. Set `SSL_CERT_EXTRA_SANS` on every member to the names clients dial, for
   example `${{Postgres HA.RAILWAY_PRIVATE_DOMAIN}},${{Postgres HA.RAILWAY_TCP_PROXY_DOMAIN}}`
   (`Postgres HA` is the HAProxy service in the template), and redeploy the
   members.
2. Give the client every member's `root.crt` in one file. Each member has its
   own CA, and after a failover the client meets a different one. libpq reads
   all the certificates in `sslrootcert`.

A member's `root.crt` is public. Read it from a shell in the member
(`cat /var/lib/postgresql/data/certs/root.crt`) or with
`SELECT pg_read_file('/var/lib/postgresql/data/certs/root.crt')` while
connected to that member. Every boot logs its sha256 fingerprint.

### Post-quantum key exchange

Traffic recorded today can be decrypted later by whoever breaks its key
exchange, and a quantum computer breaks every classical one. On PostgreSQL 18
and newer every member offers the hybrid groups first
(`ssl_groups = 'X25519MLKEM768:SecP384r1MLKEM1024/X25519:secp384r1:prime256v1'`,
a local Patroni parameter of each member):

- A client that supports a hybrid group gets it (libpq and other clients
  built on OpenSSL 3.5 or newer, for instance), also when its first key share
  is a classical one. `SecP384r1MLKEM1024` (P-384 + ML-KEM-1024) is the pair
  NSA's CNSA 2.0 sizes call for. HAProxy and the TCP proxy forward bytes, so
  this holds through them.
- A classical client gets `X25519`, `secp384r1` (CNSA 1.0) or `prime256v1`,
  whichever it offers. Nothing a client could use before is removed.
- An existing cluster gets it member by member as each one redeploys.

`SSL_GROUPS` on a member replaces its list; `SSL_GROUPS=X25519:prime256v1` is
the previous behaviour. A value the image's OpenSSL does not accept is ignored
with a warning, and so is one with a `?name` or `-name` entry: either can leave
the member with no group, and then every TLS connection fails.

An `ssl_groups` set for the whole cluster in DCS
(`patronictl edit-config -p ssl_groups=...`) is left alone: a member that finds
one at boot does not render its own, so the DCS list applies. A member picks up
a DCS list set after it booted on its next restart. `SSL_GROUPS` on a member
still wins over DCS. A member that boots while etcd does not answer cannot
read DCS and offers the image's list until its next restart.

PostgreSQL 17 and older cannot offer a hybrid
(`ssl_ecdh_curve` takes one elliptic curve) and keep `prime256v1` unless
`SSL_GROUPS` names one curve: `SSL_GROUPS=secp384r1` sets
`ssl_ecdh_curve = 'secp384r1'` (CNSA 1.0). It is not the default because a
client that does not offer P-384 is then refused.
A name that is not an elliptic curve under its OpenSSL name (`X25519`, a
hybrid group, `P-384`) is ignored with a warning: Postgres would not start on
it.

### Certificate keys

Keys are ECDSA P-384 and signatures SHA-384, as NSA's CNSA 1.0 asks
(RSA-2048 and SHA-256 fall short of it). A member created by an older image
keeps its RSA CA, so the `root.crt` clients already hold keeps working; its
server certificate is re-issued with a P-384 key, signed by that CA, on the
next boot (telemetry reason `key`). A new CA is P-384.

A TLS 1.2 client must offer P-384 among its curves to accept a P-384
certificate. Every common driver does; one limited to P-256 on TLS 1.2 is
refused and needs TLS 1.3 or P-384 enabled.

### Control-plane authentication

Two APIs on the private network can change or destroy the cluster: Patroni's REST API (`PATCH /config`, `POST /switchover`, `/restart`, `/reinitialize`) and etcd's key-value API. Both are authenticated:

- **Patroni REST.** With `PATRONI_RESTAPI_PASSWORD` set, mutating endpoints answer `401` without HTTP Basic auth; reads (`/health`, `/patroni`, `/cluster`, `/primary`, `/replica`) stay open for health checks. Every member always *presents* the credential to its peers (`PATRONI_RESTAPI_PASSWORD`, or the superuser password when unset), so enforcement can be turned on one member at a time without a window in which members reject each other.
- **etcd.** With `ETCD_ROOT_PASSWORD` set, the etcd entrypoint creates the `root` user and enables authentication once the cluster is healthy. `/health` and `/metrics` stay open. Patroni presents `PATRONI_ETCD3_USERNAME` / `PATRONI_ETCD3_PASSWORD` (default `root` / the superuser password); the credential is accepted by an etcd cluster with authentication enabled and ignored by one without, so Postgres nodes can carry it before etcd enforces.

Example, from a service on the same private network:

```bash
curl -X PATCH http://postgres-1.railway.internal:8008/config -d '{"loop_wait": 10}'             # 401
curl -u "postgres:$PGPASSWORD" -X PATCH http://postgres-1.railway.internal:8008/config -d '{"loop_wait": 10}'   # 200
```

Rollout order for an existing cluster: Postgres nodes first (they start presenting the credential), then `ETCD_ROOT_PASSWORD` on the etcd nodes, then `PATRONI_RESTAPI_PASSWORD` on the Postgres nodes.

Both passwords are fixed when the cluster is created: etcd's `root` password the moment the entrypoint enables authentication, and the credential a Postgres member presents is re-read from its variables on every boot. Editing the password variable afterwards does not rotate either side. On the template that variable is `POSTGRES_PASSWORD`, which `PATRONI_SUPERUSER_PASSWORD` and the etcd credential are derived from, so a member that restarts after such an edit would present a password etcd does not hold. The runner asks etcd first and stops that member before Patroni starts, logging `etcd rejected this member's credential` with the variables that differ from the cluster's pinned credentials and the fix: restore the previous value of the edited variable and redeploy the member. Members that have not restarted keep serving with the original credentials. An etcd cluster that has not enabled authentication, or one that is unreachable at boot, is left to Patroni's own retry loop. When etcd does not check the password (authentication off, or a dedicated `PATRONI_ETCD3_PASSWORD`) but `PATRONI_RESTAPI_PASSWORD` follows the edited variable, the member would enforce a REST password its peers do not hold and refuse their requests (the leader's failsafe pings included); the runner sees the superuser variable moved and stops the member the same way, logging `REST API credential differs from the one this cluster's members hold`. Both checks run before the reseed handling, so a member rebuilt across majors gets the same message instead of a refusal to wipe.

## Performance Tuning

### PostgreSQL

Patroni dynamically generates PostgreSQL configuration. Override via environment variables:

```yaml
postgresql:
  parameters:
    shared_buffers: 512MB        # 25% of RAM
    effective_cache_size: 2GB    # 50-75% of RAM
    max_connections: 300         # Increase for high concurrency
    work_mem: 4MB                # Per-query memory
```

### HAProxy

Adjust via environment variables:

```bash
HAPROXY_MAX_CONN=2000           # More concurrent connections
HAPROXY_CHECK_INTERVAL=1s       # Faster failover detection
HAPROXY_TIMEOUT_CLIENT=60m      # Longer idle connections
```

## Docker Images

Pre-built images are published to GitHub Container Registry:

```bash
# PostgreSQL + Patroni (multiple versions)
ghcr.io/railwayapp/postgres-ha/postgres-patroni:18
ghcr.io/railwayapp/postgres-ha/postgres-patroni:17
ghcr.io/railwayapp/postgres-ha/postgres-patroni:16
ghcr.io/railwayapp/postgres-ha/postgres-patroni:15
ghcr.io/railwayapp/postgres-ha/postgres-patroni:14

# etcd
ghcr.io/railwayapp/postgres-ha/etcd:3.5.16

# HAProxy
ghcr.io/railwayapp/postgres-ha/haproxy:3.2
```

### Base distro

`postgres-patroni` builds `FROM postgres:<tag>-${DEBIAN_RELEASE}`, with
`DEBIAN_RELEASE` pinned in `postgres-patroni/Dockerfile`: `trixie` (Debian 13,
glibc 2.41) for every major.

The unsuffixed upstream tag (`postgres:17`) follows whichever Debian release
upstream currently prefers. A new glibc orders text differently, so an index
on a text column built under the old glibc is in the wrong order for the new
one, and rows stop being found through it. Moving `DEBIAN_RELEASE` is a
change for a PR of its own.

## Support

- **Issues**: https://github.com/railwayapp/postgres-ha/issues
- **Documentation**: https://docs.railway.app/
- **Community**: https://discord.gg/railway

## License

MIT License - See LICENSE file for details

## Credits

Built with:
- [PostgreSQL](https://www.postgresql.org/) - World's most advanced open source database
- [Patroni](https://patroni.readthedocs.io/) - Template for PostgreSQL HA with Python
- [etcd](https://etcd.io/) - Distributed reliable key-value store
- [HAProxy](https://www.haproxy.org/) - Reliable, high-performance TCP/HTTP load balancer
- [Railway](https://railway.app/) - Infrastructure, instantly
