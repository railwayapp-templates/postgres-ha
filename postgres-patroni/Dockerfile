# Dockerfile for PostgreSQL with Patroni HA
#
# Usage:
#   docker build --build-arg POSTGRES_VERSION=17 -t postgres:17-ha .
#
# For CI with pre-built binaries (skips Rust compilation):
#   docker build --build-arg POSTGRES_VERSION=17 \
#     --build-context rust-binaries=docker-image://ghcr.io/org/postgres-rust-binaries:latest \
#     -t postgres:17-ha .

ARG POSTGRES_VERSION=18

# Exact upstream tag to build FROM. Defaults to the (floating) major, so
# every existing caller is unchanged; the per-minor CI builds pass e.g.
# 16.12 so an already-published minor tag keeps being rebuilt from exactly
# that upstream patch while still receiving new wrapper binaries and
# refreshed apt/pip layers. POSTGRES_VERSION stays the MAJOR either way —
# apt package names (postgresql-<major>-pgvector) are per-major only.
ARG POSTGRES_IMAGE_TAG=${POSTGRES_VERSION}

# The image this one is built FROM: Railway's standalone Postgres image, at
# the same tag (this repo publishes exactly the tags postgres-ssl does). This
# image is postgres-ssl plus Patroni, and `PATRONI_ENABLED=true` is the one
# thing that turns the Patroni half on: without it the container runs
# postgres-ssl's own entrypoint and is that image, byte for byte. Override to
# build on a local postgres-ssl.
ARG POSTGRES_SSL_IMAGE=ghcr.io/railwayapp-templates/postgres-ssl:${POSTGRES_IMAGE_TAG}

# ============================================================
# Rust builder stage: Compile all Rust binaries (local builds)
# ============================================================
FROM rust:1.83-bookworm AS rust-builder

WORKDIR /build

# Copy entire workspace (Cargo needs all members to load)
COPY Cargo.toml Cargo.lock ./
COPY common ./common
COPY etcd ./etcd
COPY haproxy ./haproxy
COPY postgres-patroni ./postgres-patroni

# Build release binaries
RUN cargo build --release -p postgres-patroni

# Minimal stage with just binaries (used as cache target in CI)
FROM scratch AS rust-builder-local-output
COPY --from=rust-builder /build/target/release/postgres-wrapper /postgres-wrapper
COPY --from=rust-builder /build/target/release/post-bootstrap /post-bootstrap
COPY --from=rust-builder /build/target/release/patroni-runner /patroni-runner
COPY --from=rust-builder /build/target/release/on-role-change /on-role-change

# Stage for CI: pull pre-built binaries (overridden via --build-context rust-binaries=...)
FROM scratch AS rust-binaries
COPY --from=rust-builder-local-output / /

# ============================================================
# Final stage: PostgreSQL with Patroni HA
# ============================================================
FROM ${POSTGRES_SSL_IMAGE} AS ha

ARG PATRONI_VERSION=4.1.3
# Bumps the cache key so the layer below re-runs on every build that passes
# the content gate.
ARG APT_REFRESH=none

# Everything standalone Postgres needs is already here, installed by
# postgres-ssl's own build: the server, pgvector, PostGIS and pgaudit (each
# picked and pinned the way that build does it), pgBackRest, openssl, sudo,
# tini, jq. This layer adds only what Patroni needs and upgrades nothing: an
# `apt-get upgrade` here would move the extensions past the builds
# postgres-ssl chose for this server minor, and the two images would stop
# being the same Postgres. OS fixes arrive through the base image, whose
# digest the content gate keys on.
RUN echo "refresh key: ${APT_REFRESH}" \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
    python3 \
    python3-pip \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Allow postgres user to execute specific commands as root
RUN echo "postgres ALL=(root) NOPASSWD: /usr/bin/mkdir, /bin/chown, /bin/chmod, /usr/bin/openssl" > /etc/sudoers.d/postgres

# Install Patroni and dependencies
RUN pip3 install --no-cache-dir --break-system-packages \
    setuptools \
    psycopg2-binary \
    patroni[etcd]==${PATRONI_VERSION}

# Create required directories. The pgBackRest spool lives on the data
# volume ($PGDATA/pgbackrest-spool) so segments staged but not yet pushed
# survive container restarts; patroni-runner creates it at runtime when
# WAL_ARCHIVE_BUCKET is set, so nothing to pre-create here.
RUN mkdir -p /home/postgres /var/run/postgresql /etc/patroni /etc/pgbackrest \
    && chown -R postgres:postgres /home/postgres /var/run/postgresql /etc/patroni /etc/pgbackrest

# ----- Standalone mode ------------------------------------------------------
# Nothing to add: postgres-ssl's entrypoint stack (wrapper.sh, the backup
# watcher, init-ssl.sh and the pgBackRest init script in initdb.d) is in the
# base image, untouched. postgres-wrapper execs `tini -g -- wrapper.sh`
# whenever PATRONI_ENABLED is not "true".

# ----- Patroni mode ---------------------------------------------------------
# This image's own certificate script (SSL_DIR follows the mount path, and
# it leaves postgresql.conf to Patroni).
COPY --chmod=755 postgres-patroni/init-ssl.sh /usr/local/lib/postgres-ha/init-ssl.sh
# /usr/local/bin precedes /usr/bin for Rust, Patroni, shell wrappers, and
# operator commands. Leave the packaged binary intact behind the launcher.
# (A superset of postgres-ssl's launcher, so it serves both modes.)
COPY --chmod=755 postgres-patroni/pgbackrest-env-wrapper.sh /usr/local/bin/pgbackrest
# archive_command names one path in both modes, and that path is persisted:
# in standalone volumes ($PGDATA/conf.d) and in every cluster's Patroni
# configuration. The two wrappers differ, so the path is a dispatcher on
# PATRONI_ENABLED; postgres-ssl's wrapper moves aside unchanged.
RUN mkdir -p /usr/local/lib/postgres-ssl \
    && mv /usr/local/bin/pgbackrest-archive-push-wrapper.sh /usr/local/lib/postgres-ssl/pgbackrest-archive-push-wrapper.sh
COPY --chmod=755 postgres-patroni/pgbackrest-archive-push-wrapper.sh /usr/local/lib/postgres-ha/pgbackrest-archive-push-wrapper.sh
COPY --chmod=755 postgres-patroni/pgbackrest-archive-push-dispatch.sh /usr/local/bin/pgbackrest-archive-push-wrapper.sh
COPY --chmod=755 postgres-patroni/pgbackrest-archive-get-wrapper.sh /usr/local/bin/pgbackrest-archive-get-wrapper.sh
COPY --chmod=755 postgres-patroni/pgbackrest-replica-restore-wrapper.sh /usr/local/bin/pgbackrest-replica-restore-wrapper.sh
COPY --chmod=755 postgres-patroni/initdb-first-bootstrap.sh /usr/local/bin/patroni-initdb
COPY --from=rust-binaries --chmod=755 /postgres-wrapper /usr/local/bin/postgres-wrapper
COPY --from=rust-binaries --chmod=755 /post-bootstrap /usr/local/bin/post-bootstrap
COPY --from=rust-binaries --chmod=755 /patroni-runner /usr/local/bin/patroni-runner
COPY --from=rust-binaries --chmod=755 /on-role-change /usr/local/bin/on-role-change

EXPOSE 5432 8008

HEALTHCHECK --interval=5s --timeout=3s --start-period=30s --retries=2 \
    CMD if [ "${PATRONI_ENABLED:-false}" = "true" ]; then \
            curl -sf http://localhost:8008/health || exit 1; \
        else \
            pg_isready -U ${POSTGRES_USER:-postgres} || exit 1; \
        fi

ENTRYPOINT ["postgres-wrapper"]
CMD ["postgres", "-p", "5432", "-c", "listen_addresses=*"]
