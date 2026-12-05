# Standalone mode

What the image runs whenever `PATRONI_ENABLED` is not `true`: one plain
PostgreSQL server under `wrapper.sh`. `postgres-wrapper` execs
`tini -g -- /usr/local/bin/wrapper.sh` with the container's arguments.

| File | Installed as |
|---|---|
| `wrapper.sh` | `/usr/local/bin/wrapper.sh` |
| `pgbackrest-backup-watcher.sh` | `/usr/local/bin/pgbackrest-backup-watcher.sh` |
| `pgbackrest-init.sh` | `/docker-entrypoint-initdb.d/99-pgbackrest-init.sh` |
| `pgbackrest-archive-push-wrapper.sh` | `/usr/local/lib/postgres-standalone/pgbackrest-archive-push-wrapper.sh`, reached through the dispatcher at `/usr/local/bin/pgbackrest-archive-push-wrapper.sh` |

The certificate script (`../init-ssl.sh`) and the pgBackRest launcher
(`../pgbackrest-env-wrapper.sh`) are shared with Patroni mode.

## Where it came from

These four files are the standalone Postgres image's entrypoint stack. They
were moved here unchanged from
[postgres-ssl](https://github.com/railwayapp-templates/postgres-ssl) at
commit `23fc572` (2026-12-04). This repository owns them from that point:
changes to standalone Postgres are made here. postgres-ssl keeps building
for the services still on it (and for PostgreSQL 13 and arm64, which this
image does not build) and receives only what those need.

To see what has changed here since the move:

```
git diff --no-index <postgres-ssl checkout at 23fc572>/wrapper.sh postgres-patroni/standalone/wrapper.sh
```

Not moved yet: postgres-ssl's e2e suite for this stack (`test/e2e.sh`,
`test/e2e-upgrade.sh`) and the major-upgrade job (`Dockerfile.upgrade`,
`upgrade-job.sh`), which the platform still pulls as
`postgres-ssl/upgrade:<from>-<to>`.
