ARG ETCD_VERSION=3.6.17

# ============================================================
# Rust builder stage: Compile etcd-entrypoint binary (musl)
# Build context must be repo root (.) to access workspace
# ============================================================
FROM rust:1.83-alpine AS rust-builder

RUN apk add --no-cache musl-dev openssl-dev openssl-libs-static

WORKDIR /build

# Copy entire workspace (Cargo needs all members to load)
COPY Cargo.toml Cargo.lock ./
COPY common ./common
COPY etcd ./etcd
COPY haproxy ./haproxy
COPY postgres-patroni ./postgres-patroni

# Build statically linked release binary
RUN cargo build --release -p etcd-entrypoint

# Minimal stage with just binaries (used as cache target in CI)
FROM scratch AS rust-builder-local-output
COPY --from=rust-builder /build/target/release/etcd-entrypoint /etcd-entrypoint

# Stage for CI: pull pre-built binaries (overridden via --build-context rust-binaries=...)
FROM scratch AS rust-binaries
COPY --from=rust-builder-local-output / /

# ============================================================
# Final stage: etcd with Rust entrypoint
# ============================================================
FROM quay.io/coreos/etcd:v${ETCD_VERSION}

# Copy Rust binary (statically linked, no glibc needed)
COPY --from=rust-binaries --chmod=755 /etcd-entrypoint /entrypoint

ENV ETCD_DATA_DIR=/var/lib/etcd
# Enable gRPC gateway for Patroni etcd3 client compatibility
ENV ETCD_ENABLE_GRPC_GATEWAY=true
# Retry settings (5 min total with defaults: 60 retries * 5s delay)
ENV ETCD_MAX_RETRIES=60
ENV ETCD_RETRY_DELAY=5
ENV ETCD_STABILIZE_TIME=30
# Tolerances for slower network-attached volumes (etcd defaults 100ms/1000ms are tuned for NVMe).
# Slow fsyncs cause missed heartbeats → unnecessary leader elections → Patroni lock renewal failures.
# Rule: ETCD_ELECTION_TIMEOUT must be 5-10x ETCD_HEARTBEAT_INTERVAL.
ENV ETCD_HEARTBEAT_INTERVAL=500
ENV ETCD_ELECTION_TIMEOUT=5000

EXPOSE 2379 2380

# Exec form: the base image is distroless (no /bin/sh, no curl), so the check
# is the entrypoint itself probing GET /health on the local client port. etcd
# serves /health outside its RBAC layer, so the probe keeps answering once
# ETCD_ROOT_PASSWORD has enabled authentication and carries no credential.
HEALTHCHECK --interval=10s --timeout=5s --start-period=60s --retries=3 \
  CMD ["/entrypoint", "healthcheck"]

ENTRYPOINT ["/entrypoint"]
