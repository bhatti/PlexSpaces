# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# Multi-stage Dockerfile for PlexSpaces framework
# Framework-only container (Model 1: Dynamic WASM Deployment)
# Ready to accept WASM modules and actors via gRPC
# Shared base Dockerfile for all deployments
#
# Uses cargo-chef to cache dependency compilation as a separate layer.
# Only changed crates recompile on rebuild; the dependency layer stays cached
# unless Cargo.toml / Cargo.lock change.

# ─── Stage 0: cargo-chef planner ────────────────────────────────────────────
FROM rust:1.95.0-bookworm AS chef

RUN cargo install cargo-chef --version 0.1.71 --locked

WORKDIR /app

# ─── Stage 1: Compute the build recipe ───────────────────────────────────────
FROM chef AS planner

# Copy everything cargo-chef needs to fingerprint the dependency graph.
# .dockerignore keeps examples/, target/, .git/, docs/, etc. out of context.
COPY Cargo.toml Cargo.lock ./
COPY build.rs ./
COPY src/ ./src/
COPY db/ ./db/
COPY crates/ ./crates/
COPY sdks/ ./sdks/
COPY wit/ ./wit/

RUN cargo chef prepare --recipe-path recipe.json

# ─── Stage 2: Pre-build ALL dependencies (cached unless deps change) ─────────
FROM chef AS builder

# Install build-time system libraries once; layer is cached.
# clang/llvm/libclang-dev are required by wasmtime's cranelift backend; lld is the linker that .cargo/config.toml selects on Linux. This image does not copy that file (it links with the default linker); lld is installed so a build context that does include it works unchanged.
RUN apt-get update && apt-get install -y --no-install-recommends \
    protobuf-compiler \
    pkg-config \
    libssl-dev \
    cmake \
    build-essential \
    clang \
    lld \
    llvm \
    libclang-dev \
    git \
    curl \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=planner /app/recipe.json recipe.json

# Build arguments for optional features
ARG FEATURES=""
ARG ENABLE_FIRECRACKER="0"

# This layer is ~95% of total build time and is fully cached until
# Cargo.toml / Cargo.lock change.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    feature_args="--features plexspaces-node/dashboard"; \
    if [ -n "${FEATURES}" ]; then \
        feature_args="${feature_args} --features ${FEATURES}"; \
    fi; \
    if [ "${ENABLE_FIRECRACKER}" = "1" ]; then \
        feature_args="${feature_args} --features firecracker --features plexspaces-node/firecracker"; \
    fi; \
    cargo chef cook --release -p plexspaces-cli ${feature_args} --recipe-path recipe.json

# ─── Stage 3: Build application code ─────────────────────────────────────────
# Only this stage re-runs when source files change.
COPY Cargo.toml Cargo.lock ./
COPY build.rs ./
COPY src/ ./src/
COPY db/ ./db/
COPY crates/ ./crates/
COPY sdks/ ./sdks/
COPY wit/ ./wit/

RUN mkdir -p ./config
COPY release.yaml ./config/release.yaml
COPY release-auth.yaml ./config/release-auth.yaml

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    feature_args="--features plexspaces-node/dashboard"; \
    if [ -n "${FEATURES}" ]; then \
        feature_args="${feature_args} --features ${FEATURES}"; \
    fi; \
    if [ "${ENABLE_FIRECRACKER}" = "1" ]; then \
        feature_args="${feature_args} --features firecracker --features plexspaces-node/firecracker"; \
    fi; \
    cargo build --release -p plexspaces-cli ${feature_args} && \
    cp /app/target/release/plexspaces /tmp/plexspaces

# ─── Stage 4: Runtime image ───────────────────────────────────────────────────
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    libssl3 \
    ca-certificates \
    curl \
    netcat-openbsd \
    && rm -rf /var/lib/apt/lists/*

# Install grpc_health_probe for K8s health checks
RUN curl -sSL "https://github.com/grpc-ecosystem/grpc-health-probe/releases/download/v0.4.24/grpc_health_probe-linux-amd64" \
    -o "/usr/local/bin/grpc_health_probe" && \
    chmod +x /usr/local/bin/grpc_health_probe

RUN useradd -m -u 1000 plexspaces

WORKDIR /app

COPY --from=builder /tmp/plexspaces /usr/local/bin/plexspaces

RUN mkdir -p /app/config /app/data /app/data/blob /app/certs && \
    chown -R plexspaces:plexspaces /app

COPY --from=builder /app/config/release.yaml /app/config/release.yaml
COPY --from=builder /app/config/release-auth.yaml /app/config/release-auth.yaml
RUN chown plexspaces:plexspaces /app/config/release.yaml /app/config/release-auth.yaml

USER plexspaces

EXPOSE 8000

# ─── Runtime Configuration ────────────────────────────────────────────────────
# All configs are proto-first: define in release.yaml, override via env vars.
# Env vars take precedence over YAML values.

# Core node config
ENV PLEXSPACES_RELEASE_CONFIG_PATH=/app/config/release.yaml
ENV PLEXSPACES_NODE_ID=node1
ENV PLEXSPACES_LISTEN_ADDR=0.0.0.0:8000
ENV PLEXSPACES_BASE_DIR=/app/data

# LOCAL-DEVELOPMENT DEFAULT, NOT FOR SHARED OR PRODUCTION USE: authentication is OFF, so every
# caller that can reach the port is an administrator of every tenant. A container binds
# 0.0.0.0, and the node refuses disabled auth on a non-loopback address unless the second
# variable opts in. Deployments override both and supply a key:
#   docker-compose.yml  sets PLEXSPACES_DISABLE_AUTH=0 and mounts the ES256 key read-only
#   k8s/*.yaml          set PLEXSPACES_DISABLE_AUTH=0 and mount the plexspaces-jwt Secret
# Equivalent for `docker run`: -e PLEXSPACES_DISABLE_AUTH=0 -e PLEXSPACES_JWT_PRIVATE_KEY_FILE=...
# -v /host/jwt-es256.pem:/app/jwt/jwt-es256.pem:ro (see docs/installation.md).
ENV PLEXSPACES_DISABLE_AUTH=1
ENV PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1

# mTLS paths for node-to-node communication. The release config wins: a path set under
# runtime.security.mtls is used and these variables only fill what the file leaves blank.
# Certificates are generated into the certs directory only when the config sets
# auto_generate_certs: true.
# ENV PLEXSPACES_MTLS_CA_CERT=/app/certs/ca.crt
# ENV PLEXSPACES_MTLS_SERVER_CERT=/app/certs/server.crt
# ENV PLEXSPACES_MTLS_SERVER_KEY=/app/certs/server.key

# OIDC for dashboard UI login (only when PLEXSPACES_DISABLE_AUTH=0)
# Configure in release-auth.yaml; override secret via env var:
# ENV PLEXSPACES_OIDC_CLIENT_SECRET=

# Database backends. PLEXSPACES_DATABASE_URL replaces the shared database URL.
# - The image's default release.yaml sets no per-service providers, so locks and key-value
#   follow the shared database, and PLEXSPACES_REDIS_URL switches locks and channels to Redis.
# - config/release.yaml (the file docker-compose.yml mounts) sets locks_provider,
#   keyvalue_provider and tuplespace_provider explicitly, to SQLite files under /app/data.
#   There PLEXSPACES_DATABASE_URL does NOT move them and PLEXSPACES_REDIS_URL only switches the
#   channel provider; choose them with LOCKS_BACKEND, KEYVALUE_BACKEND, TUPLESPACE_BACKEND and
#   CHANNEL_BACKEND. With a Postgres shared database the node logs a warning naming every
#   family still on a node-local SQLite file.
# ENV PLEXSPACES_DATABASE_URL=postgres://user:pass@host:5432/db
# ENV PLEXSPACES_REDIS_URL=redis://host:6379

# Observability
ENV RUST_LOG=warn

HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
    CMD grpc_health_probe -addr=:8000 -service=readiness || nc -z localhost 8000 || exit 1

# The shell expands the variables at start (an exec-form CMD never does, so the node would have
# been called "${PLEXSPACES_NODE_ID}"), and `exec` keeps the node as PID 1 for signal handling.
# Change the node id, address or config path with the PLEXSPACES_NODE_ID,
# PLEXSPACES_LISTEN_ADDR and PLEXSPACES_RELEASE_CONFIG_PATH variables; arguments after the image
# name are appended, so passing --node-id, --listen-addr or --release-config again duplicates the
# entrypoint's own flag: set the variables instead.
ENTRYPOINT ["/bin/sh", "-c", "exec plexspaces start --node-id \"${PLEXSPACES_NODE_ID}\" --listen-addr \"${PLEXSPACES_LISTEN_ADDR}\" --release-config \"${PLEXSPACES_RELEASE_CONFIG_PATH}\" \"$@\"", "plexspaces"]
