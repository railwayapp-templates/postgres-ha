#!/bin/sh
# archive_command entry point: /usr/local/bin/pgbackrest-archive-push-wrapper.sh
#
# That one path is written into Postgres configuration in both modes of this
# image, and it is persisted: by standalone mode in $PGDATA/conf.d (and by
# the postgres-ssl image on the volumes it created), by Patroni mode in the
# cluster's configuration. Each mode has its own archive wrapper, with its
# own state files and drop rules, so the path dispatches on the one variable
# that selects the mode.
if [ "${PATRONI_ENABLED:-false}" = "true" ]; then
  exec /usr/local/lib/postgres-ha/pgbackrest-archive-push-wrapper.sh "$@"
fi
exec /usr/local/lib/postgres-standalone/pgbackrest-archive-push-wrapper.sh "$@"
