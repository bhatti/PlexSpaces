# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# Multi-stage Dockerfile for a Genomics Pipeline node.
#
# Design decision: the binary is compiled inside the image build, so it matches the runtime
# image's libraries and works from any host (a binary built on macOS cannot run in a Debian
# container). Rejected alternative: copying a host-built binary, which only works on a Linux
# host with compatible glibc/OpenSSL. The build context is the REPOSITORY ROOT because the
# example depends on the workspace crates by path (docker-compose.yml sets it). The
# Dockerfile.dockerignore next to this file takes precedence over the root .dockerignore and
# lets this example's sources into the context.
#
# The node needs three inputs at run time (docker-compose.yml provides them):
#   - the release YAML:        --release-config /config/node.yaml
#   - the application TOML:    APP_CONFIG_PATH=/config/app.toml
#   - the shared ES256 key:    PLEXSPACES_JWT_PRIVATE_KEY_FILE=/run/secrets/jwt_key
#
# Not exercised in CI: the image build was checked by reading, not run.

# ─── Stage 1: build ──────────────────────────────────────────────────────────
FROM rust:1.95.0-bookworm AS builder

# clang/llvm/libclang-dev: wasmtime's cranelift backend; the rest as in the repository Dockerfile.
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
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src/ ./src/
COPY db/ ./db/
COPY crates/ ./crates/
COPY sdks/ ./sdks/
COPY wit/ ./wit/
COPY examples/rust/embedded/genomics_pipeline/ ./examples/rust/embedded/genomics_pipeline/

# The example's .cargo/config.toml points its target directory at /src/target.
WORKDIR /src/examples/rust/embedded/genomics_pipeline
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --bin genomics-node && \
    cp /src/target/release/genomics-node /tmp/genomics-node

# ─── Stage 2: runtime ────────────────────────────────────────────────────────
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    curl \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -u 1000 plexspaces

COPY --from=builder /tmp/genomics-node /usr/local/bin/genomics-node

WORKDIR /app
RUN chown plexspaces /app
USER plexspaces

# /ready is open (no token) and answers once the node serves. docker-compose.yml sets the check
# per service, because every node listens on its own port.
HEALTHCHECK --interval=10s --timeout=5s --start-period=30s --retries=3 \
  CMD [ "sh", "-c", "curl -fsS http://127.0.0.1:${NODE_PORT:-8000}/ready || exit 1" ]

ENTRYPOINT ["genomics-node"]
CMD ["--release-config", "/config/node.yaml"]
