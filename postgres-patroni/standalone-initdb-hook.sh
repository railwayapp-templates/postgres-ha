#!/bin/sh
# docker-entrypoint runs every executable *.sh in /docker-entrypoint-initdb.d
# once, as postgres, right after initdb of a standalone server (Patroni mode
# bootstraps through patroni-initdb instead). postgresql.conf exists only
# from this point, so this is where a new database gets its archive
# settings, its repo-path marker, or the invalid-bucket sentinel. The work
# is postgres-wrapper's: see standalone_pitr::initdb_hook.
exec /usr/local/bin/postgres-wrapper --standalone-initdb-hook
