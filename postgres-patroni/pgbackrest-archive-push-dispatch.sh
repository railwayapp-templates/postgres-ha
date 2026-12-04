#!/bin/sh
# archive_command entry point: /usr/local/bin/pgbackrest-archive-push-wrapper.sh
#
# That one path is written into Postgres configuration by both images this
# one serves: postgres-ssl ($PGDATA/conf.d/pgbackrest.conf, on the volume)
# and Patroni mode (the cluster's configuration). Each has its own archive
# wrapper, with its own state files and drop rules, so the path dispatches
# to the implementation of the stack that is running:
#
# - Patroni mode, and a standalone server on a volume Patroni has managed
#   (postgres-wrapper keeps running this image's own stack there): the
#   wrapper of this image.
# - Any other standalone server: postgres-ssl's wrapper, the one its
#   wrapper.sh configures.
#
# Postgres runs archive_command from the data directory, so the relative
# test below is the data directory's own file; PGDATA covers a manual run.
if [ "${PATRONI_ENABLED:-false}" = "true" ] \
  || [ -f patroni.dynamic.json ] \
  || [ -f "${PGDATA:-/var/lib/postgresql/data/pgdata}/patroni.dynamic.json" ]; then
  exec /usr/local/lib/postgres-ha/pgbackrest-archive-push-wrapper.sh "$@"
fi
exec /usr/local/lib/postgres-ssl/pgbackrest-archive-push-wrapper.sh "$@"
