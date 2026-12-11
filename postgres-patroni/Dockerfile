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

# Debian release of the upstream image, pinned. The unsuffixed upstream tag
# (postgres:17, postgres:17.12) follows whichever Debian release
# docker-library currently prefers: on 2026-08-29 it moved from bookworm
# (glibc 2.36) to trixie (glibc 2.41) with no change on our side, and
# postgres-ssl's daily rebuild republished the same tags on the new glibc.
# A new glibc orders text differently, so every index on a text column of a
# volume built under the old one is in the wrong order and rows stop being
# found through it. Every tag this repo publishes is on trixie today (each
# postgres:<tag> has the digest of postgres:<tag>-trixie), so trixie is the
# value that changes nothing. Moving it is a decision for a PR of its own:
# the next boot of every volume then runs on another glibc. The build
# workflow's content gate reads this ARG.
ARG DEBIAN_RELEASE=trixie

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
# pgmq (mirrors postgres-ssl): no PGDG package, so its files come from the
# upstream release tarball, pinned by version AND checksum: a re-cut tarball
# fails the build instead of changing what ships. It is SQL and PL/pgSQL
# only (no shared library, nothing to preload), so installing it is copying
# files (install-pgmq.sh, a copy of postgres-ssl's); this stage keeps the
# tarball out of the image's layers. A version bump moves both ARGs together.
# ============================================================
FROM postgres:${POSTGRES_IMAGE_TAG}-${DEBIAN_RELEASE} AS pgmq
ARG PGMQ_VERSION=1.13.2
ARG PGMQ_SHA256=a09f6db254a72a8b240f7071f8adf6540108cd959adf0f7ddfcfa118ee345ccc
ADD --checksum=sha256:${PGMQ_SHA256} https://github.com/pgmq/pgmq/archive/refs/tags/v${PGMQ_VERSION}.tar.gz /pgmq.tar.gz
COPY --chmod=755 postgres-patroni/install-pgmq.sh /usr/local/bin/install-pgmq.sh
RUN install-pgmq.sh /pgmq.tar.gz /out

# ============================================================
# Final stage: PostgreSQL with Patroni HA
# ============================================================
FROM postgres:${POSTGRES_IMAGE_TAG}-${DEBIAN_RELEASE} AS ha

ARG PATRONI_VERSION=4.1.3

# Extension packages are pinned AT THE MINOR (mirrors postgres-ssl): the
# volume keeps each extension's SQL catalog at install-time version while
# the image carries the .so, and these tags rebuild daily (APT_REFRESH
# below) - an unpinned package would let pgdg move the binaries a whole
# minor (where catalog/.so compatibility actually breaks) under every
# existing catalog overnight, with no gate anywhere. PATCH releases and
# Debian packaging revisions float freely: they are the bugfix/CVE stream
# and upstream keeps them catalog-compatible (verified empirically
# 0.8.4->0.8.6). A MINOR bump is the deliberate act: the scheduled bump
# workflow opens a one-line PR moving this ARG, gated by the extension
# compat matrix (old catalogs under the candidate .so). If pgdg ever
# prunes the whole minor from the pool, the daily rebuild fails loudly -
# a human decides, never a nightly accident.
ARG PGVECTOR_PKG_VERSION=0.8.*
# PostGIS is pinned at its minor the same way (this image has no Postgres 13,
# so every major takes 3.7). Its build is picked by postgis-newest-loadable.sh,
# which checks that the library loads on the held minor (copy of postgres-ssl's).
ARG POSTGIS_PKG_VERSION=3.7.*
# pg_cron is pinned at its minor like pgvector (mirrors postgres-ssl). The
# image preloads it next to pgaudit (patroni/preload.rs; init-ssl.sh +
# postgres-wrapper in standalone mode): its scheduler is a background worker
# that only starts from shared_preload_libraries, so CREATE EXTENSION pg_cron
# could not work otherwise. cron.database_name stays at pg_cron's default,
# the postgres database (see README "Extensions" for why).
ARG PG_CRON_PKG_VERSION=1.6.*
# pgaudit is deliberately NOT version-pinned (mirrors postgres-ssl). Upstream
# keeps one release branch per Postgres major (1.5 for 13, 1.6 for 14, 1.7
# for 15, 16.x for 16, 17.x for 17, ...) and pgdg's postgresql-<major>-pgaudit
# package only ever carries that major's branch, so the package name already
# fixes the line a tag can move along — there is no minor for the nightly
# rebuild to drift across. Within a branch, patch releases ship empty catalog
# upgrade scripts (1.7->1.7.1, 16.0->16.1 are both bare \echo guards), so a
# refreshed .so under an older catalog is the same bugfix stream the pgvector
# wildcard admits. The image preloads it next to pg_stat_statements (each
# member's own patroni.yml, patroni/preload.rs, never DCS; init-ssl.sh +
# postgres-wrapper in standalone mode): pgaudit
# refuses to load any other way, and preloaded with pgaudit.log unset it is
# inert, so CREATE EXTENSION pgaudit simply works (see README "Extensions").

ARG POSTGRES_VERSION
# CI passes its content key here (see the build workflow's content gate):
# the value only changes when the repo code, the upstream base, or Debian's
# pending-security-fix set moved, so this layer re-runs exactly when there is
# something to pick up — and stays byte-cached (stable digest) otherwise.
# Upstream never re-mints a superseded patch tag, so the apt-get upgrade
# below is the only way OS security updates reach a pinned old minor.
ARG APT_REFRESH=none
# apt-mark hold: the OS upgrade must never touch the packages that define
# the bundled Postgres minor — PGDG's repo always carries the major's NEWEST
# minor, so an unheld `apt-get upgrade` silently turns a pinned :16.12 image
# into one that bundles 16.14, poisoning the tag's contract. Everything else
# (glibc, openssl, libpq, ...) upgrades freely.
# newest_installable: when PGDG rebuilds an extension against a new Postgres
# minor, the rebuilt package depends on that minor and the previous build
# stays in the pool. Each extension is installed at the newest build whose
# dependencies the held minor satisfies: the latest one on the major's newest
# minor, the build made for it on a pinned older minor.
# pgdg-archive: PGDG's index keeps the three newest builds of a package and
# prunes the rest. On 2026-12-09 that removed the last PostGIS build an older
# minor can load, and every pinned minor tag stopped building. On 2026-12-11
# it removed the last pgvector 0.8 build an older minor can install: the
# pinned minors of 15, 16 and 18 stopped building and those of 17 took
# Debian's own pgvector 0.8.0. The archive repository keeps every build ever
# published, so it is added for every pick: after the OS upgrade, which must
# not see it, and removed again before the layer ends. It is served over
# https, hence ca-certificates first. If it cannot be fetched, the picks fall
# back to what the live index offers.
COPY --chmod=755 postgres-patroni/postgis-newest-loadable.sh /usr/local/bin/postgis-newest-loadable.sh
RUN echo "refresh key: ${APT_REFRESH}" \
    && apt-mark hold "postgresql-${POSTGRES_VERSION}" "postgresql-client-${POSTGRES_VERSION}" \
    && apt-get update && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends ca-certificates \
    && sed -E 's#https?://apt\.postgresql\.org#https://apt-archive.postgresql.org#; s#-pgdg main.*#-pgdg-archive main#' \
         /etc/apt/sources.list.d/pgdg.list > /etc/apt/sources.list.d/pgdg-archive.list \
    && grep -q 'apt-archive\.postgresql\.org.*-pgdg-archive main$' /etc/apt/sources.list.d/pgdg-archive.list \
    && apt-get update \
    && newest_installable() { \
         for v in $(apt-cache madison "$1" | awk -F'|' '{gsub(/ /, "", $2); if (!seen[$2]++) print $2}'); do \
           case "$v" in $2) ;; *) continue ;; esac; \
           if apt-get install -s --no-install-recommends "$1=$v" >/dev/null 2>&1; then echo "$1=$v"; return 0; fi; \
         done; \
         echo "no build of $1 matching '$2' installs against the held Postgres minor" >&2; return 1; \
       } \
    && PGVECTOR_PKG=$(newest_installable "postgresql-${POSTGRES_VERSION}-pgvector" "${PGVECTOR_PKG_VERSION}") \
    && PGAUDIT_PKG=$(newest_installable "postgresql-${POSTGRES_VERSION}-pgaudit" "*") \
    && PG_CRON_PKG=$(newest_installable "postgresql-${POSTGRES_VERSION}-cron" "${PG_CRON_PKG_VERSION}") \
    && echo "extensions: ${PGVECTOR_PKG} ${PGAUDIT_PKG} ${PG_CRON_PKG}" \
    && apt-get install -y --no-install-recommends \
    openssl \
    sudo \
    python3 \
    python3-pip \
    curl \
    pgbackrest \
    ca-certificates \
    jq \
    "${PGVECTOR_PKG}" \
    "${PGAUDIT_PKG}" \
    "${PG_CRON_PKG}" \
    && POSTGIS_VERSION="$(postgis-newest-loadable.sh "${POSTGRES_VERSION}" "${POSTGIS_PKG_VERSION}")" \
    && echo "postgis: postgresql-${POSTGRES_VERSION}-postgis-3=${POSTGIS_VERSION}" \
    && rm /etc/apt/sources.list.d/pgdg-archive.list \
    && apt-mark unhold "postgresql-${POSTGRES_VERSION}" "postgresql-client-${POSTGRES_VERSION}" \
    && rm -rf /var/lib/apt/lists/*

# pgmq's files, on the majors upstream supports (Postgres 15 and newer).
RUN --mount=type=bind,from=pgmq,source=/out,target=/pgmq \
    if [ "${POSTGRES_VERSION}" -ge 15 ]; then \
      cp /pgmq/* "/usr/share/postgresql/${POSTGRES_VERSION}/extension/"; \
    fi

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

# Copy SSL init script, archive-push wrapper, and Rust binaries
COPY --chmod=755 postgres-patroni/init-ssl.sh /docker-entrypoint-initdb.d/init-ssl.sh
COPY --chmod=755 postgres-patroni/standalone-initdb-hook.sh /docker-entrypoint-initdb.d/99-standalone-archive.sh
# /usr/local/bin precedes /usr/bin for Rust, Patroni, shell wrappers, and
# operator commands. Leave the packaged binary intact behind the launcher.
COPY --chmod=755 postgres-patroni/pgbackrest-env-wrapper.sh /usr/local/bin/pgbackrest
COPY --chmod=755 postgres-patroni/pgbackrest-archive-push-wrapper.sh /usr/local/bin/pgbackrest-archive-push-wrapper.sh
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
