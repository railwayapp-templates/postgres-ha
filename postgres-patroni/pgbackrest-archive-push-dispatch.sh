#!/bin/sh
# archive_command entry point: /usr/local/bin/pgbackrest-archive-push-wrapper.sh
#
# That one path is written into Postgres configuration by both images this
# one serves: postgres-ssl ($PGDATA/conf.d/pgbackrest.conf, on the volume)
# and Patroni mode (the cluster's configuration). Each has its own archive
# wrapper, with its own state files and drop rules, so the path dispatches
# to the implementation of the stack that is running:
#
# - Patroni mode (PATRONI_ENABLED=true, the one thing that selects it): the
#   wrapper of this image.
# - Standalone: postgres-ssl's wrapper, the one its wrapper.sh configures.
if [ "${PATRONI_ENABLED:-false}" = "true" ]; then
  exec /usr/local/lib/postgres-ha/pgbackrest-archive-push-wrapper.sh "$@"
fi
exec /usr/local/lib/postgres-ssl/pgbackrest-archive-push-wrapper.sh "$@"
