# Installation Guide

This guide covers installing and deploying PlexSpaces in various environments.

## Quick Start

### Docker (Recommended)

The official PlexSpaces Docker image is available at `plexobject/plexspaces`:

```bash
# Pull the latest image
docker pull plexobject/plexspaces:latest

# Run a single node (empty, ready for WASM deployments)
# gRPC and HTTP share a single port (8000)
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_NODE_ID=node1 \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  plexobject/plexspaces:latest
```

**Note**: The default Docker image starts an **empty node** with no pre-deployed applications. You can deploy WASM applications after the node starts. See [Deploying WASM Applications](#deploying-wasm-applications) below.

### Docker Compose (Production Setup)

```bash
# Start node with PostgreSQL and the RustFS object store
docker-compose up -d

# Check status
docker-compose ps

# View logs
docker-compose logs -f plexspaces-node
```

## Installation Methods

### 1. Docker

#### Official Docker Image

The official PlexSpaces Docker image is published to Docker Hub as `plexobject/plexspaces`:

```bash
# Pull latest version
docker pull plexobject/plexspaces:latest

# Or pull a specific version
docker pull plexobject/plexspaces:v0.1.0
```

#### Single Node (Empty, Ready for Deployments)

```bash
# Run empty node (auth disabled for testing)
# gRPC and HTTP share a single port (8000)
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_NODE_ID=node1 \
  -e PLEXSPACES_LISTEN_ADDR=0.0.0.0:8000 \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  plexobject/plexspaces:latest

# Check if node is ready
curl -I http://localhost:8000/dashboard   # public page (no /api/v1/health route; gRPC probes use grpc.health.v1.Health/Check)

# View logs
docker logs -f plexspaces-node
```

**Production Configuration** (with authentication):

```bash
# Run with JWT authentication enabled
# gRPC and HTTP share a single port (8000)
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_NODE_ID=node1 \
  -e PLEXSPACES_LISTEN_ADDR=0.0.0.0:8000 \
  -e PLEXSPACES_DISABLE_AUTH=0 \
  -e PLEXSPACES_JWT_PRIVATE_KEY_FILE=/app/certs/jwt-es256.pem \
  -v /path/to/certs:/app/certs:ro \
  -e PLEXSPACES_MTLS_CA_CERT=/app/certs/ca.crt \
  -e PLEXSPACES_MTLS_SERVER_CERT=/app/certs/server.crt \
  -e PLEXSPACES_MTLS_SERVER_KEY=/app/certs/server.key \
  plexobject/plexspaces:latest
# Outbound TLS also needs runtime.security.mtls.enable_mtls: true in the release config
```

#### Docker Compose (Single Node with Dependencies)

The `docker-compose.yml` file provides a production-ready setup with PostgreSQL and the RustFS object store (one node, authentication on):

```bash
# Start all services (auth enabled by default)
docker-compose up -d

# Check status
docker-compose ps

# View logs
docker-compose logs -f plexspaces-node

# Stop all services
docker-compose down
```

The compose file includes:
- **PlexSpaces Node**: Empty node ready for WASM deployments
- **PostgreSQL**: Shared database for scheduler, workflow, object registry, journaling, blob metadata, locks and the key-value store (`LOCKS_BACKEND`, `KEYVALUE_BACKEND` and their `*_DATABASE_URL` variables point at it)
- **RustFS (`object-store` service)**: S3-compatible blob storage on port 9000, reached through `BLOB_BACKEND=embedded` and `BLOB_ENDPOINT=http://object-store:9000`
- **In the node itself**: in-memory channels (`CHANNEL_BACKEND=in_memory`) and tuple spaces in a SQLite file under `/app/data` (the `plexspaces-data` volume)

**Configuration**:
- Auth is **enabled by default** in `docker-compose.yml` (production-ready); the node needs the ES256 key file named in the header of the compose file
- To disable auth for testing, override at runtime (the node listens on a non-loopback address, so disabling auth also needs `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`):
  ```bash
  # Option 1: Override via environment variables
  PLEXSPACES_DISABLE_AUTH=1 PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 docker-compose up
  
  # Option 2: Run one-off container with override
  docker-compose run -e PLEXSPACES_DISABLE_AUTH=1 -e PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 plexspaces-node
  
  # Option 3: Put both variables in a `.env` file next to docker-compose.yml
  ```
- To enable debug logs (similar to `scripts/server.sh`):
  ```bash
  RUST_LOG=warn,plexspaces_actor=debug,plexspaces_node=debug,plexspaces_services=debug,plexspaces_wasm_runtime=debug,plexspaces_actor=debug,plexspaces_application=debug,plexspaces_facet=debug,plexspaces_mailbox=debug \
  docker-compose up
  ```
- See [Security Configuration](#security-configuration) for production setup

#### Building Docker Image Locally

```bash
# Build from source
docker build -t plexobject/plexspaces:latest .

# Build with Firecracker enabled in addition to the default dashboard support
docker build --build-arg ENABLE_FIRECRACKER=1 -t plexobject/plexspaces:latest .

# Build with version tag
docker build -t plexobject/plexspaces:v0.1.0 .

# Build multiple tags at once
docker build -t plexobject/plexspaces:latest \
             -t plexobject/plexspaces:v0.1.0 \
             .

# Run locally built image
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  plexobject/plexspaces:latest

# Or use the build script
./scripts/build-docker.sh latest
```

#### Publishing Docker Image

To publish the Docker image to Docker Hub:

```bash
# Login to Docker Hub
docker login

# Tag image (replace VERSION with actual version)
docker tag plexobject/plexspaces:latest plexobject/plexspaces:VERSION

# Push latest
docker push plexobject/plexspaces:latest

# Push versioned tag
docker push plexobject/plexspaces:VERSION
```

**Note**: Ensure you have push access to the `plexobject` Docker Hub organization.

#### Starting Server with Debug Logs (Similar to scripts/server.sh)

To start a server similar to `scripts/server.sh` with debug logs and auth disabled:

```bash
# Start with debug logs and auth disabled (for testing)
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_NODE_ID=test-node \
  -e PLEXSPACES_LISTEN_ADDR=0.0.0.0:8000 \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  -e WASMTIME_BACKTRACE_DETAILS=1 \
  -e RUST_LOG=warn,plexspaces_actor=debug,plexspaces_node=debug,plexspaces_services=debug,plexspaces_wasm_runtime=debug,plexspaces_actor=debug,plexspaces_application=debug,plexspaces_facet=debug,plexspaces_mailbox=debug \
  -v $(pwd)/release.yaml:/app/config/release.yaml:ro \
  plexobject/plexspaces:latest

# View logs
docker logs -f plexspaces-node

# Check if server is ready
curl -I http://localhost:8000/dashboard   # public page (no /api/v1/health route; gRPC probes use grpc.health.v1.Health/Check)
```

**With Docker Compose** (override auth and logging at runtime):

```bash
# Start with auth disabled and debug logs
PLEXSPACES_DISABLE_AUTH=1 PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 \
RUST_LOG=warn,plexspaces_actor=debug,plexspaces_node=debug,plexspaces_services=debug,plexspaces_wasm_runtime=debug,plexspaces_actor=debug,plexspaces_application=debug,plexspaces_facet=debug,plexspaces_mailbox=debug \
docker-compose up

# Or run a one-off container with overrides
docker-compose run -e PLEXSPACES_DISABLE_AUTH=1 \
  -e PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 \
  -e RUST_LOG=warn,plexspaces_actor=debug,plexspaces_node=debug,plexspaces_services=debug,plexspaces_wasm_runtime=debug,plexspaces_actor=debug,plexspaces_application=debug,plexspaces_facet=debug,plexspaces_mailbox=debug \
  plexspaces-node
```

**Key differences from `scripts/server.sh`**:
- Uses Docker image instead of local build
- Port is 8000 instead of 8091 (configurable) (configurable)
- Release config path is `/app/config/release.yaml` (mounted or default)
- mTLS certs can be mounted as volume if needed

#### Testing WASM Deployment with Docker

1. **Start empty node** (with auth disabled for testing):
```bash
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_NODE_ID=node1 \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  plexobject/plexspaces:latest
```

2. **Wait for node to be ready**:
```bash
# Check health endpoint
curl -I http://localhost:8000/dashboard   # public page (no /api/v1/health route; gRPC probes use grpc.health.v1.Health/Check)
```

3. **Deploy WASM application** (see [Deploying WASM Applications](#deploying-wasm-applications)):
```bash
# Example: Deploy the calculator WASM app (checked-in fixture + its app-config.toml, zipped)
zip -j /tmp/calculator-app.zip \
  crates/wasm-runtime/tests/fixtures/calculator_actor.wasm \
  examples/python/apps/calculator/app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

4. **Verify deployment**:
```bash
# List deployed applications. The dashboard API needs a bearer token when authentication
# is on (the `/api/v1/dashboard/*` curls in this guide); with authentication off the
# header is ignored.
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/applications | jq
```

### 2. Kubernetes

#### Basic Deployment

The manifests in `k8s/` run with authentication **on**. The container image defaults to authentication off (local development), so a manifest that only sets the node id and address would start an unauthenticated node that every caller can administer. Use the shipped files, which set `PLEXSPACES_DISABLE_AUTH=0`, mount the ES256 key from a Secret read-only (`defaultMode: 0440` with `fsGroup: 1000`, so the non-root container user can read it) and point `PLEXSPACES_JWT_PRIVATE_KEY_FILE` at it. Without the key the node refuses to start.

Create the key Secret first (a Secret you already filled in is never overwritten by the deploy script):

```bash
openssl ecparam -genkey -name prime256v1 -noout -out certs/jwt-es256.pem
kubectl create secret generic plexspaces-jwt --from-file=jwt-es256.pem=certs/jwt-es256.pem

# Deploy one of the two workloads (checks the Secrets, then applies the manifest once)
./scripts/deploy-k8s.sh default deployment      # single-node pods, SQLite in an emptyDir
./scripts/deploy-k8s.sh default statefulset     # 3-node cluster on Postgres

# Check status
kubectl get pods -l app=plexspaces
kubectl get svc -l app=plexspaces
```

The script takes `[namespace] [deployment|statefulset]` and can be run from any directory. The manifests run the image `plexspaces:latest`; to run another tag, set the image of the applied workload (the container is named `plexspaces`):

```bash
kubectl set image deployment/plexspaces-node plexspaces=plexspaces:v0.1.0
kubectl set image statefulset/plexspaces-node plexspaces=plexspaces:v0.1.0
```

- `k8s/deployment.yaml`: stateless pods that do not form a cluster (no seed nodes), listening on port 8000 behind a ClusterIP Service. Needs only the `plexspaces-jwt` Secret.
- `k8s/statefulset.yaml`: a three-node cluster listening on port 9001, with stable pod names, a 10Gi `data` volume per pod (`volumeClaimTemplates`) and a headless Service (`publishNotReadyAddresses: true`, so the nodes find each other while starting). It also needs the `plexspaces-db-credentials` Secret (the ConfigMap builds the shared Postgres URL from it):

```bash
kubectl create secret generic plexspaces-db-credentials \
  --from-literal=postgres-host=postgres-service --from-literal=postgres-port=5432 \
  --from-literal=postgres-database=plexspaces --from-literal=postgres-user=plexspaces \
  --from-literal=postgres-password='...'
```

The two files use different `component` labels (`deployment-node`, `statefulset-node`), so a Service of one never selects the pods of the other. `k8s/secrets.yaml` only shows the shape of the Secrets; do not apply it over Secrets you have already filled in, as its empty values would reset them.

**Cluster transport security (StatefulSet).** The StatefulSet ConfigMap leaves inbound TLS off (`runtime.security.mtls.inbound_tls`, see [Inbound TLS](#inbound-tls)), so the listeners accept plaintext only, and a node with authentication on and seed nodes refuses to start unless it dials peers over TLS or sets `allow_insecure_node_transport`. Outbound-only TLS would make every peer call fail, so the StatefulSet ConfigMap sets `allow_insecure_node_transport: true`: the node token travels in plaintext to the seed nodes. **Run it only in an isolated cluster, and use a service mesh or a TLS sidecar for transport security.** The manifests were checked by reading and by loading their embedded release config in a test; they are not exercised against a live cluster.

### 3. From Source

#### Prerequisites

- Rust 1.95.0 (pinned by `rust-toolchain.toml`; rustup installs it)
- Protocol Buffers compiler (`buf` CLI recommended)
- Git
- **macOS only**: CA certificates for SSL (see SSL Certificate Configuration below)

#### SSL Certificate Configuration (macOS)

On macOS, cargo requires SSL certificates to download dependencies from crates.io. After installing `ca-certificates` via homebrew, configure the system:

**Option 1: Create Symlink (Recommended)**
```bash
# Install ca-certificates
brew install ca-certificates

# Create symlink (requires sudo)
sudo mkdir -p /etc/ssl
sudo ln -sf /opt/homebrew/etc/ca-certificates/cert.pem /etc/ssl/cert.pem

# Verify symlink
ls -la /etc/ssl/cert.pem
```

**Option 2: Copy Certificate File**
```bash
# Install ca-certificates
brew install ca-certificates

# Copy certificate file (requires sudo)
sudo mkdir -p /etc/ssl
sudo cp /opt/homebrew/etc/ca-certificates/cert.pem /etc/ssl/cert.pem

# Verify file exists
ls -la /etc/ssl/cert.pem
```

**Option 3: Environment Variables (No sudo required)**
```bash
# Install ca-certificates
brew install ca-certificates

# Add to ~/.zshrc or ~/.bash_profile
export SSL_CERT_FILE=/opt/homebrew/etc/ca-certificates/cert.pem
export GIT_SSL_CAINFO=/opt/homebrew/etc/ca-certificates/cert.pem

# Reload shell
source ~/.zshrc  # or source ~/.bash_profile
```

**Verify SSL Configuration:**
```bash
# Test cargo can download dependencies
cargo build --package plexspaces-wasm-runtime --lib
```

If you see SSL certificate errors, try Option 2 (copy) instead of Option 1 (symlink), as some tools may not follow symlinks properly.

#### Build Steps

```bash
# Clone repository
git clone https://github.com/bhatti/PlexSpaces.git
cd plexspaces

# Install dependencies (if using buf)
buf --version || (echo "Install buf: https://buf.build/docs/installation" && exit 1)

# Generate proto files (Rust + Python + TypeScript + Go; first run may need plugins)
# make proto-install-deps   # once: venv + betterproto, ts-proto, protoc-gen-go
make proto

# Build release version (recommended)
make release

# Or build CLI manually
cargo build --release --bin plexspaces -p plexspaces-cli

# Binary location
./target/release/plexspaces
```

#### Starting a Node

```bash
# Start with default settings
cargo run --release --bin plexspaces -- start

# Or use the built binary
./target/release/plexspaces start

# Or with custom node ID and address
cargo run --release --bin plexspaces -- start \
  --node-id my-node-1 \
  --listen-addr 0.0.0.0:8000

# With a release config file
cargo run --release --bin plexspaces -- start \
  --node-id my-node-1 \
  --listen-addr 0.0.0.0:8000 \
  --release-config release.yaml
```

**Default port:**
- gRPC + HTTP/Dashboard (single port): `8000`

**Verify node is running:**
```bash
# Check health
curl -I http://localhost:8000/dashboard   # public page (no /api/v1/health route; gRPC probes use grpc.health.v1.Health/Check)

# View dashboard
open http://localhost:8000
```

## Security

PlexSpaces provides comprehensive security features including:

- **Node-to-Node Authentication**: a short-lived node token (signed with the cluster JWT key) that is sent over TLS (outbound client certificates, enabled by `mtls.enable_mtls: true`; paths from the config or `PLEXSPACES_MTLS_*`) or, for development only, over plaintext to the configured seed nodes with `allow_insecure_node_transport: true`. Inbound TLS and mTLS are opt-in (`mtls.inbound_tls`, see [Inbound TLS](#inbound-tls)); with the default `off` the node does not request or verify client certificates.
- **User API Authentication**: ES256 JWT-based authentication for user-facing HTTP and gRPC APIs (identity comes from the verified JWT, never from a certificate)
- **Tenant Isolation**: Mandatory tenant isolation for all operations
- **Security Validation**: Automatic validation that the required JWT key is configured
- **Development certificates**: `mtls.auto_generate_certs` writes a development CA and server certificate to disk (production should use proper key management)

### Security Configuration

#### Authentication Default Behavior

**Important**: The node enables authentication unless `PLEXSPACES_DISABLE_AUTH=1` (or `disable_auth: true`) says otherwise, and it validates that the required key is configured when auth is on. The container image and the checked-in `release.yaml` are exceptions that turn it off for local development (see [Docker Security Configuration](#docker-security-configuration)).

**For Testing**: You can disable authentication via environment variable:
```bash
# Disable auth for testing (Docker)
docker run -e PLEXSPACES_DISABLE_AUTH=1 plexobject/plexspaces:latest

# Disable auth for testing (local)
export PLEXSPACES_DISABLE_AUTH=1
./target/release/plexspaces start --listen-addr 127.0.0.1:8000
```

A node with authentication disabled serves every caller as an administrator of every tenant, so it refuses to start on a **non-loopback** listen address (`0.0.0.0`, a LAN or public address) unless you also set `allow_unauthenticated_public_bind: true` under `runtime.security` (or `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`). With it the node starts and logs a warning. Containers listen on `0.0.0.0`, so the examples below that use `PLEXSPACES_DISABLE_AUTH=1` in Docker also need `-e PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1` (the image's `Dockerfile` sets both). A loopback bind and a node with authentication enabled never need it.

**For Production**: Always configure a persistent ES256 JWT key shared by every node (`PLEXSPACES_JWT_PRIVATE_KEY_FILE` or `PLEXSPACES_JWT_PRIVATE_KEY`) and inter-node TLS (`PLEXSPACES_MTLS_*`). A node with authentication enabled and no persistent JWT key refuses to start. Never disable authentication in production.

#### Environment Variables for Secrets

**CRITICAL**: All secrets must be provided via environment variables, never hardcoded in config files.

| Variable | Description | Required When |
|----------|-------------|---------------|
| `PLEXSPACES_JWT_PRIVATE_KEY_FILE` | Path to the ES256 PEM private key (generated and saved if the file is missing, only on a node without seed nodes) | Authentication enabled (or `PLEXSPACES_JWT_PRIVATE_KEY`) |
| `PLEXSPACES_JWT_PRIVATE_KEY` | Inline ES256 PEM private key (Docker/Kubernetes secrets) | Authentication enabled (or the key file) |
| `PLEXSPACES_OIDC_CLIENT_ID` | OAuth/OIDC client ID | OIDC enabled |
| `PLEXSPACES_OIDC_CLIENT_SECRET` | OAuth/OIDC client secret | OIDC enabled |
| `PLEXSPACES_MTLS_CA_CERT` | Path to CA certificate file | Outbound node-to-node TLS (all three files must exist; needs `mtls.enable_mtls: true`) |
| `PLEXSPACES_MTLS_SERVER_CERT` | Path to the certificate file presented to peers | Outbound node-to-node TLS |
| `PLEXSPACES_MTLS_SERVER_KEY` | Path to its private key file | Outbound node-to-node TLS |
| `PLEXSPACES_MTLS_CERT_DIR` | Directory `mtls.auto_generate_certs` writes development certificates to | Optional (default: `/app/certs`) |
| `PLEXSPACES_DISABLE_AUTH` | Disable auth validation (testing only) | Never in production |
| `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND` | Let a node with auth disabled listen on a non-loopback address (config: `runtime.security.allow_unauthenticated_public_bind`) | Never in production |

Behind a load balancer or reverse proxy set `runtime.security.trusted_proxies` (IP addresses or CIDR ranges, for example `["10.0.0.0/8"]`) so the failed-authentication limit counts each client and not the balancer's address; without it the node warns at startup. A reverse proxy on the same host (loopback) must be listed too (for example `["127.0.0.1"]`): unlisted, every client looks like loopback, which is exempt, and the limiter is off. See [Security: Failed-auth limiter](security.md#failed-auth-limiter).

Applications deployed through the API may list `seed_nodes` only from `runtime.security.application_seed_node_allowlist` (exact `host:port` entries, empty by default); a system administrator and the apps-directory loader are not restricted. See [Security: Application seed nodes](security.md#application-seed-nodes).

#### Docker Security Configuration

**Image default (local development only)**: the `Dockerfile` ships with authentication **off** (`PLEXSPACES_DISABLE_AUTH=1` and `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`) so that `docker run` works on a laptop without a key. This is labelled as a local-development default in the `Dockerfile`; anyone who can reach the port is an administrator of every tenant. `docker-compose.yml` and the Kubernetes manifests override it (see below), and so must any other deployment.

**Testing (disable auth at runtime)**:
The container listens on `0.0.0.0`, so disabled auth also needs the explicit public-bind opt-in (the node refuses to start without it). The image already sets both; they matter when you override them elsewhere:

```bash
# Single container
docker run -e PLEXSPACES_DISABLE_AUTH=1 -e PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 plexobject/plexspaces:latest

# Docker Compose - override at runtime
PLEXSPACES_DISABLE_AUTH=1 PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 docker-compose up
```

**Production (JWT enabled)**: switch authentication on explicitly and mount the key read-only:
```bash
openssl ecparam -genkey -name prime256v1 -noout -out jwt-es256.pem   # once; no CLI command generates it
docker run \
  -e PLEXSPACES_DISABLE_AUTH=0 \
  -e PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=0 \
  -e PLEXSPACES_JWT_PRIVATE_KEY_FILE=/app/jwt/jwt-es256.pem \
  -v "$PWD/jwt-es256.pem:/app/jwt/jwt-es256.pem:ro" \
  plexobject/plexspaces:latest
```
A single node without seed nodes needs nothing more. A cluster with seed nodes also needs inter-node TLS (`mtls.enable_mtls: true` in the release config, with the certificate paths in the config or in `-e PLEXSPACES_MTLS_CA_CERT=... -e PLEXSPACES_MTLS_SERVER_CERT=... -e PLEXSPACES_MTLS_SERVER_KEY=...` naming mounted files). The container runs as uid 1000, so the key file must be readable by that user.

**Docker Compose** (see `docker-compose.yml`):
- Authentication is **on**: the file sets `PLEXSPACES_DISABLE_AUTH=0` (a shell variable of the same name overrides it for a throwaway run) and mounts `certs/jwt-es256.pem` read-only at `/app/jwt`. Create the key first with the `openssl` command above (the compose header repeats it); the node refuses to start without it, and Docker would otherwise create a directory at the missing host path.
- A named volume (`plexspaces-data`) keeps `/app/data` (deployed WASM applications, the tuple-space SQLite file) across container recreation. PostgreSQL holds the shared database, locks and the key-value store.
- It uses `config/release.yaml`, which reads `DATABASE_URL`, `LOCKS_BACKEND`, `LOCKS_DATABASE_URL`, `KEYVALUE_BACKEND`, `KEYVALUE_DATABASE_URL`, `TUPLESPACE_BACKEND`, `TUPLESPACE_DATABASE_URL`, `CHANNEL_BACKEND` and the `BLOB_*` variables (see [Release YAML validation](#release-yaml-validation)).
- For a cluster set `mtls.enable_mtls: true` in the release config and add the `PLEXSPACES_MTLS_*` variables (commented in the file). A path set under `runtime.security.mtls` in the release config wins over these variables; the variables only fill what the file leaves blank.
- The node logs a startup note (info, not a warning, because it has no seed nodes) that tuplespace storage is a node-local SQLite file while the shared database is Postgres. That is intended for this single node (see [Changed defaults](#changed-defaults-storage-families-and-the-shared-database)).

**Kubernetes** (`k8s/`): `deployment.yaml` and `statefulset.yaml` set `PLEXSPACES_DISABLE_AUTH=0`, mount the `plexspaces-jwt` Secret read-only at `/app/jwt` and point `PLEXSPACES_JWT_PRIVATE_KEY_FILE` at it. The StatefulSet also sets the seed nodes and `allow_insecure_node_transport: true` in its ConfigMap, because the manifest leaves inbound TLS off: it is for an **isolated cluster only; use a service mesh or sidecar for transport security** (see [Kubernetes](#2-kubernetes)). Create the Secrets before applying (`./scripts/deploy-k8s.sh` checks them); the file mode `0440` of the mounted key is accepted without a warning (the node warns only when the group can write the key or others can access it). These manifests have not been run in CI; their embedded release config is loaded by a test.

#### JWT Configuration

```bash
# ES256 private key shared by every node (generate once, distribute to all nodes)
openssl ecparam -genkey -name prime256v1 -noout -out jwt-es256.pem
export PLEXSPACES_JWT_PRIVATE_KEY_FILE="$PWD/jwt-es256.pem"
# or inline: export PLEXSPACES_JWT_PRIVATE_KEY="$(cat jwt-es256.pem)"
```

JWT signing is ES256-only. With authentication on, the node refuses to start if the key is missing, **even when `jwt.enable_jwt` is `false`** (node-to-node tokens are signed with the same key; `enable_jwt` only controls the early validation message), and refuses to start if `PLEXSPACES_JWT_SECRET` is set, with or without `enable_jwt` (HS256 secrets are not supported; unset the variable; an empty value counts as unset). Key precedence: if the release config sets `private_key_pem` or `private_key_file`, the environment variables are ignored; otherwise `PLEXSPACES_JWT_PRIVATE_KEY` and `PLEXSPACES_JWT_PRIVATE_KEY_FILE` are read; blank values are treated as unset and a file path is trimmed; with both a PEM and a file the PEM wins and a warning is logged. A missing key file is generated once and saved (mode `0600`) on first start by a node **without seed nodes**, safely even when several nodes start at once on a shared path; a node with seed nodes refuses to start when the file is missing, naming the path, so distribute one key to every node instead. External JWKS validation (`jwks_url`) is not implemented and does not replace the key. See the [Security Guide](security.md#key-management) for the reasons behind each rule.

#### OAuth/OIDC Configuration

PlexSpaces supports OAuth 2.0 / OpenID Connect for browser-based authentication. Configure your OIDC provider:

```bash
# Required environment variables
export PLEXSPACES_OIDC_CLIENT_ID="your-oauth-client-id"
export PLEXSPACES_OIDC_CLIENT_SECRET="your-oauth-client-secret"
export PLEXSPACES_JWT_PRIVATE_KEY_FILE="/path/to/jwt-es256.pem"
```

```yaml
# In release.yaml
runtime:
  security:
    oidc:
      enabled: true
      discovery_url: "https://accounts.google.com/.well-known/openid-configuration"
      redirect_uri: "http://localhost:8091/api/v1/auth/oidc/callback"
      scopes: ["openid", "email", "profile"]
      tenant_claim: "hd"                 # Claim that maps to tenant (varies by provider)
      admin_groups: ["platform-admins"]  # Groups that grant admin privilege
      default_tenant_id: "acme"          # Fallback when tenant_claim is absent ("default" is reserved when auth is on)
      group_namespaces:                  # user group (stored on the user, not an IdP claim) -> namespaces (names or "*") added to the login token
        platform-admins: ["*"]
        dev-team: ["staging", "dev"]
```

A login token's `namespaces` claim is the user record's `allowed_namespaces` united with the namespaces mapped from the user's groups here, computed at each login and not stored; entries are validated at startup ([Security Guide](security.md#namespace-mapping)).

Supported providers: Google, Okta, Auth0, Keycloak, or any OIDC-compliant provider. See [Security Guide](security.md#provider-examples) for provider-specific configuration.

#### API Token Configuration

API tokens provide long-lived programmatic access. They are ES256 JWTs signed with the node's JWT key, so no additional configuration is needed beyond the key (a token is verified like any JWT, then checked for revocation in the database).

Create tokens via the dashboard (`/dashboard/tokens`) or API:

```bash
curl -X POST http://localhost:8091/api/v1/auth/tokens \
  -H "Authorization: Bearer <session-jwt>" \
  -H "Content-Type: application/json" \
  -d '{"name": "ci-token", "scopes": ["read","write"], "ttl_seconds": 7776000}'
```

See [Security Guide](security.md#api-tokens-programmatic-access) for full details.

#### mTLS Configuration

By default (`inbound_tls: off`) the node serves gRPC and HTTP on one plain listener and never requests or verifies client certificates; set `inbound_tls` to `tls` or `mtls` to terminate TLS in the node (see [Inbound TLS](#inbound-tls)), or run a TLS-terminating proxy or mesh in front of it. This section covers **outbound** TLS for node-to-node calls, plus the node token that proves a caller is a cluster node (see the [Security Guide](security.md#what-is-and-is-not-enforced)).

**Outbound TLS: provide certificate files**

```yaml
runtime:
  security:
    mtls:
      enable_mtls: true   # the switch: outbound TLS is on only when this is true
      ca_certificate: /path/to/ca.crt
      client_certificate: /path/to/server.crt
      client_private_key: /path/to/server.key
```

```bash
# Or leave the paths out of the file and name them in the environment; enable_mtls: true
# is still required in the release config
export PLEXSPACES_MTLS_CA_CERT="/path/to/ca.crt"
export PLEXSPACES_MTLS_SERVER_CERT="/path/to/server.crt"
export PLEXSPACES_MTLS_SERVER_KEY="/path/to/server.key"
```

**Outbound TLS is on only when `runtime.security.mtls.enable_mtls` is explicitly `true`.** The node then dials peers over TLS, presenting that certificate and verifying the peer against the CA. Certificate defaults alone (for example `auto_generate_certs` without `enable_mtls`) and leftover `PLEXSPACES_MTLS_*` variables never switch the transport. If `enable_mtls` is true but one of the three files is missing, the node logs a warning and stays on plaintext (and, with authentication and seed nodes, then refuses to start unless `allow_insecure_node_transport` is set).

**Precedence: the release config first, then the environment** (the same rule as the JWT key). A path set under `runtime.security.mtls` (`ca_certificate`, `client_certificate`, `client_private_key`, `cert_dir`) wins; the `PLEXSPACES_MTLS_*` variables only fill what the file leaves blank, so a stale variable in the shell or image cannot replace what a reviewed release file names. The startup check (below) and the code that dials peers resolve the paths through the same function (`MtlsFilePaths::resolve`), so what is validated is what is loaded.

With authentication enabled and `cluster_seed_nodes` configured, the node refuses to start unless this outbound TLS is configured or the development-only opt-in `allow_insecure_node_transport: true` is set (the node token is then sent over plaintext to `cluster_seed_nodes` only). A single node without seed nodes needs neither: it never sends a node token, and a call to a peer that is not reachable over TLS or a trusted seed is refused rather than sent without credentials:

```yaml
runtime:
  security:
    allow_insecure_node_transport: true   # development and isolated test clusters only
```

**Development certificates: `mtls.auto_generate_certs`**

```yaml
runtime:
  security:
    mtls:
      enable_mtls: true
      auto_generate_certs: true
      cert_dir: "/app/certs"  # Optional; PLEXSPACES_MTLS_CERT_DIR is used only when this is blank; defaults to /app/certs
```

This block only runs a startup check. With `enable_mtls: true` (the default when the block is present) the node exits unless the `PLEXSPACES_MTLS_*` files exist, or `auto_generate_certs: true` is set, in which case it writes the following files to `cert_dir` (skipped if all four already exist):
- `ca.crt` - CA certificate
- `ca.key` - CA private key
- `server.crt` - Server certificate
- `server.key` - Server private key

Generating the files does not make the node use them. Outbound TLS loads the paths named by `ca_certificate`, `client_certificate` and `client_private_key` (or `PLEXSPACES_MTLS_CA_CERT`, `PLEXSPACES_MTLS_SERVER_CERT` and `PLEXSPACES_MTLS_SERVER_KEY`) when `enable_mtls` is true, so point them at the generated `ca.crt`, `server.crt` and `server.key`.

**⚠️ Security Note**: Auto-generated certificates are for development/testing only. Production should use proper certificate management (cert-manager, Vault, AWS Certificate Manager, etc.).

#### Validation Behavior

- **If auth is enabled but keys are missing**: Node will fail to start with a fatal error
- **If `PLEXSPACES_DISABLE_AUTH=1`**: Validation is skipped (testing only)
- **If `disable_auth=true` in config**: Validation is skipped (testing only)

**For detailed security configuration and best practices, see [Security Guide](security.md).**

## Configuration

### Centralized Configuration Management

PlexSpaces uses a centralized configuration manager (`config_manager::initialize`) that handles all configuration with a clear priority order:

1. **Environment Variables** (highest priority) - Always override config file settings
2. **Configuration File** (release.yaml) - Default settings
3. **Built-in Defaults** - Sensible defaults for all settings

**Key Design Principle**: `config_manager` (`crates/common/src/config_manager.rs`) owns the node-level `PLEXSPACES_*` overrides of the release config: node ID, listen and advertised addresses, directories, database URL, auth and mTLS settings, and static directories. Some components also read their own variables directly: the CLI client (`PLEXSPACES_TOKEN`, `PLEXSPACES_TLS_CA`, `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN`, see [CLI](cli.md#client-environment-variables)), the OIDC login settings, the storage and channel backends (for example `PLEXSPACES_REDIS_URL`, `PLEXSPACES_KAFKA_BROKERS`, `SQS_ENDPOINT_URL`), and the release-config loader (`PLEXSPACES_RELEASE_CONFIG_PATH`). Settings that have no environment variable (channel and mailbox providers, seed nodes, tuple space backend) are configured only in the release file.

### Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `PLEXSPACES_NODE_ID` | Unique node identifier (overrides `node.id`; for `plexspaces start` the `--node-id` flag, default `node-1`, takes precedence; the image entrypoints of `Dockerfile`, `Dockerfile.firecracker` and `Dockerfile.firecracker.optimized` forward this variable as that flag; `Dockerfile.hybrid` still passes `--node-id node1` in its default `CMD`, so override the flag there) | `node-1` (the `plexspaces start --node-id` default) |
| `PLEXSPACES_LISTEN_ADDR` | gRPC and HTTP listen address (overrides `node.listen_addr`) | `0.0.0.0:8000` |
| `PLEXSPACES_GRPC_ADDRESS` | gRPC address advertised to other nodes (overrides `runtime.grpc.address`) | - |
| `PLEXSPACES_RELEASE_CONFIG_PATH` | Release config file loaded when `--release-config` is not given (otherwise `release.yaml` in the working directory is used if present) | - |
| `PLEXSPACES_STATIC_DIRS` | Static file directories served over HTTP, as `<mount>:<fs_path>[:<mount2>:<fs_path2>...]` | - |
| `PLEXSPACES_OIDC_CLIENT_ID` | OIDC client ID for user login | - |
| `PLEXSPACES_OIDC_CLIENT_SECRET` | OIDC client secret | - |
| `PLEXSPACES_OIDC_DISCOVERY_URL` | OIDC discovery document URL | - |
| `PLEXSPACES_OIDC_REDIRECT_URI` | OIDC redirect URI for the login callback | - |
| `PLEXSPACES_DATABASE_URL` | Database connection string | `sqlite://${base_dir}/db/plexspaces.db` |
| `PLEXSPACES_BASE_DIR` | Base directory for all data | `~/plexspaces` |
| `PLEXSPACES_WASM_APPS_DIR` | Directory for WASM applications (auto-deploy on startup) | `${base_dir}/apps` |
| `PLEXSPACES_SAVE_WASM_APPS` | Save deployed WASM files to disk (testing only, default: disabled) | `0` or `1` |
| `PLEXSPACES_CLUSTER_NAME` | Overrides `spec.node.cluster_name` after load. Used for node registry membership labels, `ListConnectedNodes` / `from_registry` shard placement when the placement cluster field is empty, SWIM reconciliation with peers that omit cluster on ping, and UDP/multicast channel grouping. Set the **same** value on every node in a multinode deployment. If unset or empty and the release file leaves `node.cluster_name` empty, `config_manager::initialize` sets `node.cluster_name` to `default`. | - |
| `PLEXSPACES_JWT_PRIVATE_KEY_FILE` | Path to the ES256 PEM private key (required when auth is enabled, unless `PLEXSPACES_JWT_PRIVATE_KEY` is set) | - |
| `PLEXSPACES_JWT_PRIVATE_KEY` | Inline ES256 PEM private key | - |
| `PLEXSPACES_MTLS_CA_CERT` | Path to the CA certificate for outbound node-to-node TLS | - |
| `PLEXSPACES_MTLS_SERVER_CERT` | Path to the certificate presented to peers | - |
| `PLEXSPACES_MTLS_SERVER_KEY` | Path to its private key | - |
| `PLEXSPACES_MTLS_CERT_DIR` | Directory `mtls.auto_generate_certs` writes development certificates to | `/app/certs` |
| `PLEXSPACES_DISABLE_AUTH` | Disable auth validation (testing only) | - |
| `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND` | Allow a node with auth disabled to listen on a non-loopback address (refused at startup otherwise; testing only) | - |
| `AWS_REGION` | AWS region used by the AWS SDK clients (does not select a backend; use `provider_type`) | - |
| `AWS_ACCESS_KEY_ID` | AWS access key (use IAM roles in production) | - |
| `AWS_SECRET_ACCESS_KEY` | AWS secret key (use IAM roles in production) | - |
| `DYNAMODB_ENDPOINT_URL` | DynamoDB endpoint read by the test utilities (the node reads `endpoint_url` of its `dynamodb` provider block) | - |
| `SQS_ENDPOINT_URL` | SQS endpoint of the SQS channel backend (for local testing) | - |
| `S3_ENDPOINT_URL` | S3 endpoint read by the test utilities (the node reads `runtime.blob.endpoint`) | - |

### Channel Providers

PlexSpaces supports multiple channel providers:

| Provider | Enum Value | Description |
|----------|------------|-------------|
| `IN_MEMORY` | 0 | Fast, non-persistent (testing) |
| `REDIS` | 1 | Distributed, durable (leases on sorted sets) |
| `KAFKA` | 2 | High-throughput, durable |
| `SQLITE` | 3 | File-based, durable (single-node) |
| `NATS` | 4 | Lightweight pub/sub (multi-node) |
| `UDP` | 5 | Low-latency multicast (best-effort) |
| `SQS` | 6 | AWS-managed, auto-scaling |
| `PROCESS_GROUP` | 7 | In-cluster multicast |
| `POSTGRES` | 8 | PostgreSQL-based durable messaging |
| `CUSTOM` | 99 | User-provided implementation (not selectable from the release YAML) |

In the release YAML the provider is a name, matched ignoring case: `in_memory` (or `memory`), `redis`, `kafka`, `nats`, `sqlite`, `postgres` (or `postgresql`), `sqs`, `udp` or `process_group`. An unset, empty or unrecognized name selects `in_memory`.

### HTTP Endpoints

PlexSpaces exposes HTTP endpoints via gRPC-Gateway on the same port as gRPC (default: 8000):

**FaaS-Style Actor Invocation**:
- `GET /api/v1/actors/{namespace}/{actor_type}?param1=value1` - Read operations (tenant from JWT when auth is enabled)
- `POST /api/v1/actors/{namespace}/{actor_type}` - Update operations (tenant from JWT when auth is enabled)

**Example**:
```bash
# Get counter value (tenant comes from JWT when auth is enabled)
curl "http://localhost:8000/api/v1/actors/default/counter?action=get"

# Increment counter (tenant comes from JWT when auth is enabled)
curl -X POST "http://localhost:8000/api/v1/actors/default/counter" \
  -H "Content-Type: application/json" \
  -d '{"action":"increment"}'
```

See [Concepts: FaaS-Style Invocation](concepts.md#faas-style-invocation) for detailed documentation.

### Configuration File (release.yaml)

PlexSpaces uses a release configuration file (`release.yaml`) inspired by Erlang/OTP releases:

```yaml
# release.yaml
name: my-release
version: "1.0.0"
description: "My PlexSpaces release"

node:
  id: node1
  listen_address: "0.0.0.0:8091"
  cluster_seed_nodes: []
  # Concurrent /ws (thin node) sessions: one tenant, and all tenants on this node.
  # 0 = default (256 and 4096). Over the limit an upgrade gets 429 or 503.
  max_thin_sessions_per_tenant: 0
  max_thin_sessions: 0
  # Actors one tenant may have registered on this node (every cap must be positive;
  # absent = 100,000). An override replaces the default for that tenant id.
  # actor_quota:
  #   default_max_actors: 100000
  #   tenant_overrides:
  #     big-tenant: 1000000
  # Shape of a deployable supervision tree, checked before any child starts
  # (0 or absent = default: depth 8, at most 64; children 10000, at most 1000000;
  # a value above a maximum is refused with a configuration error).
  # supervision_limits:
  #   max_tree_depth: 8
  #   max_tree_children: 10000
  # Scheduler: claims of one request before it is ended FAILED ("abandoned"; default 5, max 1000)
  # and requests one sweep handles per page (default 100, max 10000). A request whose claims
  # keep lapsing (a scheduler dying on it) is bounded by the `attempts` count stored with it.
  # scheduling_limits:
  #   max_attempts: 5
  #   sweep_limit: 100

runtime:
  # Base directory for all data (overridable via PLEXSPACES_BASE_DIR)
  base_dir: ""  # Defaults to ~/plexspaces
  
  # WASM applications directory (overridable via PLEXSPACES_WASM_APPS_DIR)
  wasm_apps_directory: ""  # Defaults to ${base_dir}/apps
  # Saving deployed WASM files to disk is testing only and has no YAML key:
  # set PLEXSPACES_SAVE_WASM_APPS=1 (only when deploying via API, not during auto-deploy)
  
  # Shared database configuration (overridable via PLEXSPACES_DATABASE_URL)
  db:
    connection_string: ""  # Defaults to sqlite://${base_dir}/db/plexspaces.db?mode=rwc
    pool_size: 10
    auto_migrate: true
  
  # Channel provider: in_memory, redis, kafka, nats, sqlite, postgres, sqs, udp, process_group
  channel_provider: in_memory
  
  # Mailbox provider (same values as channel_provider)
  mailbox_provider: in_memory
  
  # gRPC configuration
  grpc:
    enabled: true
    address: "0.0.0.0:8091"
    max_connections: 10000
    keepalive_interval_seconds: 30
    # Optional wire compression (default off); see "gRPC compression" below
    # compression:
    #   mode: accept_only   # off | accept_only | enabled
    #   algorithm: gzip     # gzip | zstd
    # Browser origins allowed to call the HTTP routes and gRPC-Web cross-origin
    # (default: none, same-origin only; see docs/security.md "Browser access (CORS)")
    # cors_allowed_origins:
    #   - https://console.example.com
    # Host names (host[:port], as in the Host header) the node's own pages are reached under;
    # a WebSocket whose Origin equals its Host is accepted only for these (default: loopback
    # only, and only when listen_addr is loopback; see docs/security.md "Browser access (CORS)")
    # served_hosts:
    #   - node1.example.com:8000
    # Listen backlog of the TCP socket (default 0 = 1024; the kernel caps it at somaxconn).
    # tcp_backlog: 4096
  
  # Health check configuration
  health:
    heartbeat_interval_seconds: 5
    heartbeat_timeout_seconds: 30
  
  # Security configuration. With authentication on, node startup requires an ES256 key
  # (PLEXSPACES_JWT_PRIVATE_KEY_FILE or PLEXSPACES_JWT_PRIVATE_KEY) even when enable_jwt is
  # false; see "JWT Configuration" above.
  security:
    disable_auth: false
    mtls:
      enable_mtls: false
      auto_generate_certs: false
    jwt:
      enable_jwt: false

# Applications to deploy on startup
applications: []

# Graceful shutdown limits, in seconds (the values shown are the defaults; see below)
shutdown:
  global_timeout_seconds: 30
  grace_period_seconds: 25
  grpc_drain_timeout_seconds: 10
```

### Shutdown limits (`shutdown:`)

On SIGTERM or SIGINT the node runs one graceful shutdown that is bounded in time. Three limits nest:

| Key | Default | Meaning |
|-----|---------|---------|
| `global_timeout_seconds` | 30 | Hard bound of the whole shutdown. |
| `grace_period_seconds` | 25 | Budget for stopping the applications, shared by all of them. |
| `grpc_drain_timeout_seconds` | 10 | Cap on waiting for in-flight requests after the node reports NOT_SERVING. |

Rules:

- A missing `shutdown:` block, a missing key and `0` all mean the default.
- `grace_period_seconds` and `grpc_drain_timeout_seconds` must not exceed `global_timeout_seconds`, and no value may exceed 3600; the node refuses to load a file that breaks either rule and names the key. Setting only `global_timeout_seconds: 20` therefore fails (the default grace of 25 is above it): lower `grace_period_seconds` with it.
- An application entry may set `dependencies` (registered applications of the same tenant that start first and stop last) `restart_policy` (`max_restarts`, `window_seconds`, `backoff_seconds`: the node restarts the application, up to `max_restarts` times within the window, when its supervision tree loses a child for good; unset means it stays `Failed`) and `start_timeout_seconds` (limit for one start; unset or `0` means 60 s, at most 3600; a start that exceeds it is abandoned, the application is stopped best-effort and marked failed).
- An application entry may set `shutdown_timeout_seconds`. Unset or `0` means no own limit: the application gets what is left of the grace period. A larger value than the grace period is capped by it. It can only shorten an application's share.
- Applications stop one after another, last listed first; an application that finishes early gives its time to the next. One that exceeds its limit is abandoned and marked failed, and applications not reached when the grace period ends are not stopped and are logged by name. The last 2 s of `global_timeout_seconds` (a quarter of it for a bound under 8 s) are reserved for the teardown: the drain and the applications end by `global_timeout_seconds - 2`, so a hung application cannot keep the node from unregistering and closing its channels. A `grace_period_seconds` above `global_timeout_seconds - 2` is cut at that point (startup warning). If `global_timeout_seconds` passes in the first two stages or in the teardown itself, the node logs one summary, skips the later stages and leaves the node registered (peers remove it after the heartbeat timeout); what is still running is abandoned. `Node::shutdown(timeout)` called from code treats `timeout` as the bound even when it is zero, while a configured `0` means the default. The listener stops accepting connections after NOT_SERVING is published; requests already accepted finish during the drain.
- A grace period or an application limit below 10 s, and a deliberate `grpc_drain_timeout_seconds + grace_period_seconds` above `global_timeout_seconds`, are accepted with a startup warning. The defaults overlap on purpose, because a drain with nothing in flight ends at once.
- Kubernetes: keep `terminationGracePeriodSeconds` above `global_timeout_seconds` (the shipped manifests use 45 against the default 30), or the kubelet kills the pod mid-shutdown.

```yaml
# A node whose applications need up to two minutes to stop
shutdown:
  global_timeout_seconds: 150
  grace_period_seconds: 120
  grpc_drain_timeout_seconds: 15

applications:
  - name: billing
    version: "1.0.0"
    shutdown_timeout_seconds: 60   # at most 60 s of the 120 s
  - name: reports                  # no own limit: the rest of the grace period
    version: "1.0.0"
```

Design and metrics: [Detailed Design: Application shutdown](detailed-design.md#application-shutdown), [Metrics](metrics.md).

### Release YAML validation

**Unknown keys are errors.** Every section of a release YAML rejects keys the loader does not know, and the error names the key, for example an "unknown field" error naming `locks_backend`. The reason: serde ignores unknown keys by default, so a misspelled option, or a key that nothing reads (an HS256 `secret`, `*_backend` blocks, `disable_auth_for_testing`, `security.api_keys`, `security.authz_config`, `service_identity.public_key`, an application's `config_path`), would start the node with the setting silently doing nothing. The accepted keys are the fields of the structs in `crates/node/src/config/yaml.rs`.

**Shipped files that must load.** Every file named `*release*.yaml` in the repository root and in `config/` (today `release.yaml`, `release-auth.yaml` and `config/release.yaml`) is discovered and loaded by the `test_every_shipped_release_yaml_loads` test (`crates/node/tests/suite/config_loader_tests.rs`), so a new shipped config needs no test change; give snippets and templates that are not releases a different name. The file generated by `plexspaces generate-release-config` has its own load test in the CLI crate. The release config embedded in the Kubernetes manifests (`data."release.yaml"` of the ConfigMap in `k8s/deployment.yaml` and `k8s/statefulset.yaml`) is extracted and loaded by `test_release_yaml_embedded_in_the_k8s_manifests_loads`; add a manifest to `SHIPPED_K8S_MANIFESTS`. Snippets in these docs are illustrative; keep them to keys from `yaml.rs`.

**Environment substitution.** Values can use `${NAME}` (required) or `${NAME:-default}`. The loader applies a simple pattern: the default must be non-empty, it cannot contain `}`, and substitutions cannot be nested (so `${A:-${B:-x}}` is wrong). It also runs inside YAML comments, so never write the syntax in a comment.

**Per-service providers (`config/release.yaml`).** The file mounted by `docker-compose.yml` selects storage with real `*_provider` blocks: `locks_provider`, `keyvalue_provider` and `tuplespace_provider` take a `provider_type` (`sqlite`, `postgres`, `redis`, `dynamodb`) and a block of the same family, and `channel_provider` is a plain name. For SQL providers the `postgres:` block carries a connection string of either engine (the scheme `sqlite://` or `postgres://` decides), which is why one environment variable pair per service, `<SERVICE>_BACKEND` and `<SERVICE>_DATABASE_URL`, is enough to move a service to PostgreSQL. A provider type must match its block (a `redis` type with only a `sqlite` block fails at startup), so switching a service to Redis or DynamoDB means editing the block, not just an environment variable.

### gRPC server layers

The node's gRPC stack is tower/axum layers over its final router, in this order from the outside in: the failed-auth limiter (per client address, before the token is read), the call lifecycle layer (`grpc_server_*` metrics and the OpenTelemetry server span), the in-flight counter for the shutdown drain, then, per gRPC service, authentication (`node::grpc_auth`) and inside it the per-tenant rate limit. Two are configured under `runtime.grpc`; unset means off, and an unknown key (for example a `middleware` list) fails config loading.

```yaml
runtime:
  grpc:
    rate_limit:
      requests_per_second: 200    # sustained, per tenant
      burst: 400                  # calls a tenant may make at once after idling
      max_tenants: 10000          # buckets kept; 0 = 10000, least recently used is dropped
    tracing:
      otlp_endpoint: http://otel-collector:4317   # OTLP/gRPC collector
      service_name: plexspaces-node               # default
      sampling_rate: 0.1          # new traces; a caller's sampled trace is always continued
```

**Rate limit.** A token bucket per VERIFIED tenant: the layer runs after authentication, which replaces any client-sent identity header, so a caller cannot choose its bucket. A refused call fails with `RESOURCE_EXHAUSTED` and `grpc-retry-pushback-ms` (the gRPC push-back hint; clients that honour it back off), counted in `grpc_server_rate_limited_total`. Calls of peer nodes are exempt (they carry cluster work such as placement), and so is the public liveness check (an anonymous flood must not starve the orchestrator's probes; the failed-auth limiter and the body limit bound it). With authentication off there is no tenant and all callers share one bucket. The limit is node-local: N nodes admit up to N times the rate. Time comes from the node's injected clock, so tests move a `ManualClock` instead of sleeping. Rejected alternatives: keying by client address (tenants behind one proxy would share a bucket, one tenant behind many addresses would escape it; the failed-auth limiter already covers addresses) and the `governor` crate (real clock only, one more dependency).

**Tracing.** Each gRPC call gets an OpenTelemetry server span (`service/method`, `rpc.*` attributes, the numeric status; only UNKNOWN, DEADLINE_EXCEEDED, UNIMPLEMENTED, INTERNAL, UNAVAILABLE and DATA_LOSS mark it as an error) that continues the caller's W3C `traceparent`. The handler runs inside the span's context, and `NodeTokenInterceptor` adds the current `traceparent` to every node-to-node call made from it, so one trace spans the cluster (a call from a task the handler spawns loses the context). Spans are exported over OTLP/gRPC by a batch processor and flushed when the node stops. The spans are native OpenTelemetry spans, not `tracing` spans: the node may be embedded in an application that owns the process-wide `tracing` subscriber, so the exporter does not depend on a layer installed there; `tracing` log spans therefore do not nest under the RPC span. Unsampled calls (caller unsampled and below `sampling_rate`) cost one span-context check. Span names and attributes use the policy-table service and method, never the client's path.

### Connection limits

`runtime.grpc.max_connections` (0 or absent = 10000) is the number of open connections each public listener (the main HTTP/gRPC port and the blob REST port) accepts at once; at the limit the node stops accepting and new clients wait in the kernel backlog, so a connection flood queues instead of exhausting file descriptors (`plexspaces_http_connection_limit_reached_total` counts the pauses; size the process `ulimit -n` above twice the value). `runtime.grpc.keepalive_interval_seconds` (0 or absent = 30) is the HTTP/2 PING interval: a connection silent that long is pinged and closed when the client does not answer within 20 s. A client has 10 s to send its request head, and a REST request body may stall at most 30 s between frames. See [security](security.md) "Slow clients".

### Inbound TLS

`runtime.security.mtls.inbound_tls` makes the node terminate TLS on its HTTP/gRPC port and its blob REST port: `off` (default, plain TCP; a proxy in front terminates TLS), `tls` (server certificate; browsers and clients without certificates connect) or `mtls` (every client must present a certificate signed by the CA). It reuses the certificate, key and CA paths of the outbound connections (`server_certificate_path`, `server_key_path`, `ca_certificate_path`, or `PLEXSPACES_MTLS_SERVER_CERT`/`_SERVER_KEY`/`_CA_CERT`); a missing path or a bad file fails startup naming the key. Peers that dial a TLS node must use TLS (`enable_mtls: true`); a client certificate gates the connection only, it does not authenticate calls. The YAML keys are `inbound_tls`, `client_certificate` (the certificate the node presents), `client_private_key` and `ca_certificate`; they fill the proto fields `inbound_tls_mode`, `server_certificate_path`, `server_key_path` and `ca_certificate_path` that the startup errors name.

Requirements of the one certificate: peers verify a node as the name `plexspaces.local` (so the certificate needs that SAN as well as the names clients use), and under `mtls` it is also the client certificate of the node's own dials, so it must be valid for both server and client authentication (extended key usage `serverAuth` and `clientAuth`, or none). The node re-reads the certificate, key, CA and CRL files every `inbound_tls_reload_interval_seconds` (default 60) and serves a renewed set to new connections without a restart; a bad new set is refused and the old one keeps serving. Under `mtls`, list PEM certificate revocation lists in `inbound_tls_crl_paths`: a revoked client certificate is refused, and so is one whose issuer has no list among them, and an expired list is an error, so keep the lists fresh (they are reloaded with the certificate).

**Health probes with inbound TLS.** Kubernetes native `grpc:` probes and `grpc_health_probe` without TLS flags speak plaintext HTTP/2 and fail against a TLS or mTLS listener, so liveness would restart the pod in a loop. Probe with `grpc_health_probe -tls -tls-ca-cert ... [-tls-client-cert ... -tls-client-key ...]` through an `exec` probe, or keep probes on a plain listener of a sidecar.

```yaml
runtime:
  security:
    mtls:
      enable_mtls: true
      inbound_tls: mtls
      ca_certificate: /certs/ca.crt
      client_certificate: /certs/node.crt     # the certificate the node presents, in and out
      client_private_key: /certs/node.key
      inbound_tls_crl_paths: [/certs/ca.crl]  # optional, mtls only
      inbound_tls_reload_interval_seconds: 60
```

### Worker pools

`runtime.pools` defines pool templates that WASM guests (`pool-checkout`) and embedded code (`ElasticPoolClient`) check workers out of. A template is only a definition: the pool of a (tenant, namespace) is created, with real actors as workers, on that scope's first checkout of the template's name, so scopes never share workers.

```yaml
runtime:
  pools:
    - name: inference          # letters, digits, '_' and '-', at most 64 characters
      actor_type: Inferencer   # a behavior class registered in the scope (for example a WASM actor)
      min_size: 1
      max_size: 8
      initial_size: 2          # defaults to min_size
      checkout_timeout_seconds: 5  # longest a checkout waits, whatever the guest asks
  pool_quota:                  # per (tenant, namespace); 0 or absent = the defaults
    max_pools: 16
    max_workers: 256           # the sum of max_size over the scope's pools
```

A template that could never create a pool (blank, repeated or ill-formed name, blank `actor_type`, sizes that do not satisfy `min_size <= initial_size <= max_size` with `max_size >= 1`, or a `max_size` above `pool_quota.max_workers`) fails startup naming the template. `scaling_threshold` and `scale_down_threshold` default to 0.8 and 0.3; `scale_to`/`scale_by` are clamped to `min_size..=max_size`. A checkout of a name without a template is `PoolNotFound`; a pool over the quota is `QuotaExceeded`. See [Detailed design](detailed-design.md#elastic-pool).

### Outbox

`runtime.outbox` turns on the node outbox: a message that cannot be delivered now (the destination node is down or its mailbox is full) is stored durably in the shared database and relayed with backoff, sooner when the destination is seen reachable again (a WebSocket connect or a SWIM probe). `tell_reliable` and a WASM guest's outbox dispatch use it when a direct send fails. Delivery is at least once.

```yaml
runtime:
  outbox:
    enabled: true            # false or absent: no relay runs
    poll_interval_ms: 5000   # the sweep that finds rows no event announced (after a restart)
    idle_ceiling_ms: 30000   # longest wait of an idle destination relay
    batch_size: 100
    max_destinations: 1024   # live relay pumps; an enqueue never fails at the cap, the sweep delivers the overflow
```

The outbox needs the shared database (`runtime.db`). A relay that holds nothing is retired after three empty sweeps.

### Background tasks

`runtime.tasks` defines queues of background work. A caller submits a method and payload to a queue (`TaskService` gRPC/REST, or embedded code); the framework checks a worker out of the queue's pool, runs the task, retries with backoff and records the result for `result_ttl_seconds`. The pool template named by `pool_name` must exist in `runtime.pools`.

```yaml
runtime:
  tasks:
    - name: reports            # letters, digits, '_' and '-', at most 64 characters
      pool_name: inference     # a template of runtime.pools
      max_concurrency: 4       # defaults to 8
      durable: true            # false: in-memory queue; true: the shared database
      max_attempts: 3          # per task, including the first
      visibility_timeout_seconds: 300  # longest a task may run; a longer one is cut off (defaults to 30)
      result_ttl_seconds: 3600
  task_quota:                  # per (tenant, namespace); 0 or absent = the defaults
    max_queues: 8
    max_pending: 10000
```

A task runs at least once. `max_attempts` is at most 1000. A running task cannot be cancelled, and `priority` is recorded but does not reorder a queue. See [Detailed design](detailed-design.md#background-tasks).

### Secrets

```yaml
runtime:
  secrets:
    env:                       # or `directory: {path: /etc/plexspaces/secrets}` (<path>/<tenant>/<name>)
      prefix: PLEXSPACES_SECRET_   # variables <prefix><TENANT>__<NAME>; default shown
    grants:                    # a tenant not listed reads nothing; an ungranted name is "not found"
      - tenant_id: acme
        names: [db-password, api.key]
```

Exactly one of `env` and `directory`. A name is 1..128 characters of `[A-Za-z0-9._-]` not starting with `.`; a blank or repeated tenant, a bad name, two grants that map to one environment variable, or no provider fails startup. See [Detailed design](detailed-design.md#secretsfacet).

### TCP backlog and served hosts

`runtime.grpc.tcp_backlog` sets the listen backlog (0 or absent = 1024; the kernel caps it at `somaxconn`). The environment variable `PLEXSPACES_TCP_BACKLOG` is not read: a node that finds it set logs a `warn` (fields `variable`, `config_key`) and ignores it, so the value belongs in the release config. Rationale: one place for server settings, and an unparsable variable would be dropped silently. Rejected: keeping the variable as an override (two sources that can disagree).

`runtime.grpc.served_hosts` lists the `Host` values (`host[:port]`, compared ignoring case; port must match) under which browsers reach the node's own pages. A WebSocket upgrade whose `Origin` equals its `Host` is accepted only for a listed host, or a loopback host when `listen_addr` is loopback; any other origin must be in `cors_allowed_origins`. A node behind a proxy or DNS name that serves the dashboard must list that name. Entries with a scheme, path, user info or whitespace fail startup. See [security](security.md) "Browser access (CORS)".

### gRPC compression

`runtime.grpc.compression` turns on tonic's message compression for every gRPC service the node serves and for the node-to-node clients (`GrpcConnectionManager`). It is a transport setting of tonic's codec, not a middleware: a layer sees only the framed bytes.

| `mode` | Server (inbound) | Client (outbound) |
|--------|------------------|-------------------|
| `off` (default) | rejects compressed requests (`UNIMPLEMENTED`) | sends and accepts uncompressed only |
| `accept_only` | accepts gzip and zstd requests; compresses a response only if the caller advertised support in `grpc-accept-encoding` | advertises gzip and zstd, sends uncompressed requests |
| `enabled` | same as `accept_only` | also compresses the requests it sends, with `algorithm` (`gzip` default, `zstd`) |

A tonic client cannot learn whether a server accepts compressed requests, so a node in `enabled` mode fails calls to a peer in `off` mode with `UNIMPLEMENTED`. Roll a cluster out in two steps: set `accept_only` on every node, then switch to `enabled`. Old and new peers keep interoperating in `off`/`accept_only` because responses are only compressed for callers that asked for it.

Cost: tonic has no size threshold, so every message is compressed, including small control messages. Enable it for clusters whose traffic is dominated by large payloads over constrained links. The `min_size_bytes` and `compression_level` fields of the proto `CompressionMiddlewareConfig` are not supported by the transport and are ignored. gRPC-Web browser clients are unaffected: they send no `grpc-encoding`. The receiving side bounds decompression (a message inflates at most to the server's decode limit); see [Proto generation and gRPC transport](detailed-design.md#proto-generation-and-grpc-transport).

### Key Configuration Names

| Setting | Location |
|---------|----------|
| Shared database | `runtime.db` |
| Channel provider | `runtime.channel_provider` |
| Mailbox provider | `runtime.mailbox_provider` |
| WASM applications directory | `runtime.wasm_apps_directory` |

Release configs generated by the CLI also use the shared database under `${base_dir}/db/plexspaces.db?mode=rwc`. PlexSpaces does not place the runtime SQLite database in `/tmp`.

### Changed defaults: storage families and the shared database

Locks, key-value and tuplespace storage are chosen by their own `*_provider` blocks, separately from the shared database (`runtime.db`). Pointing `DATABASE_URL` / `PLEXSPACES_DATABASE_URL` at Postgres therefore does not by itself move them. What each default configuration does:

| Configuration | Shared database | Locks | Key-value | Tuplespace | `PLEXSPACES_REDIS_URL` |
|---------------|-----------------|-------|-----------|------------|------------------------|
| Image default `release.yaml`, no provider blocks | `PLEXSPACES_DATABASE_URL`, else SQLite under `/app/data` | follows the shared database | follows the shared database | in memory | switches locks and channels to Redis |
| `config/release.yaml` (mounted by `docker-compose.yml`) | `DATABASE_URL`, else `sqlite:///app/data/plexspaces.db` | `LOCKS_BACKEND` (default `sqlite`, file `/app/data/locks.db`) | `KEYVALUE_BACKEND` (default `sqlite`, file `/app/data/keyvalue.db`) | `TUPLESPACE_BACKEND` (default `sqlite`, file `/app/data/tuplespace.db`) | switches only the channel provider |
| Kubernetes manifests (`k8s/`) | StatefulSet: Postgres from the credentials Secret; Deployment: SQLite in an `emptyDir` | follows the shared database | follows the shared database | in memory | not used |

**Startup warning.** When the shared database is a server database (anything but `sqlite`) and a provider block still names a SQLite file, the node logs one message at startup, naming each family (`locks`, `keyvalue`, `tuplespace`) in its `families` field. On more than one node those files are not shared: locks stop excluding across nodes and the data diverges. A node that has `cluster_seed_nodes` (it is part of a cluster) gets a **warning**; a node without seed nodes, a single node as in `docker-compose.yml` which keeps tuplespace in a SQLite file, gets only an info note, because node-local files are the supported layout there. The node does not refuse to start, because it cannot tell a deliberate setup from a forgotten block.

### AWS Configuration (Optional)

The release YAML has no top-level `aws:` or `udp:` section (the loader rejects them). AWS settings come from the `AWS_*`, `DYNAMODB_ENDPOINT_URL`, `SQS_ENDPOINT_URL` and `S3_ENDPOINT_URL` environment variables and from the per-service blocks shown under [AWS Deployment](#aws-deployment) (`provider_type: dynamodb` with a `dynamodb:` block). The UDP channel groups nodes by `PLEXSPACES_CLUSTER_NAME` (or `node.cluster_name`).

## Backend Options

### Journaling Backends

The node opens its journal storage in the shared database (`runtime.db`), so the backend is the one that database uses:

- **SQLite**: File-based, single-node (default)
- **PostgreSQL**: Multi-node, production-ready

The journaling crate also contains a DynamoDB storage that the release config does not select.

### TupleSpace Backends

- **InMemory**: Single-node, testing
- **Redis**: Multi-node, production-ready
- **PostgreSQL**: Multi-node, transactional
- **DynamoDB**: AWS-managed, auto-scaling, serverless (selected with `provider_type: dynamodb`; needs a region)

### Channel Backends

- **InMemory**: Single-node, testing (non-durable)
- **Redis**: Multi-node, pub/sub, durable (leases on sorted sets)
- **Kafka**: Multi-node, high-throughput, durable
- **SQLite**: Single-node, durable, file-based persistence
- **NATS**: Multi-node, lightweight, pub/sub
- **UDP**: Multi-node, low-latency multicast pub/sub (best-effort, non-durable)
- **PostgreSQL**: Multi-node, durable
- **SQS**: AWS-managed, auto-scaling, serverless with DLQ support (needs a region)

The release config selects one with `runtime.channel_provider` (`in_memory`, `redis`, `kafka`, `nats`, `sqlite`, `postgres`, `sqs`, `udp` or `process_group`; an unrecognised value falls back to `in_memory`).

### KeyValue Backends

- **Shared database**: SQLite or PostgreSQL through `runtime.db` (default when `runtime.keyvalue_provider` is unset)
- **InMemory**: Single-node, testing
- **Redis**: Multi-node, production-ready
- **DynamoDB**: AWS-managed, auto-scaling, serverless (selected with `provider_type: dynamodb`; needs a region)

### Blob Storage Backends

- **FileSystem**: Local file storage, single-node
- **S3**: AWS object storage (`runtime.blob.backend: s3`; needs a region)
- **Embedded**: S3-compatible object store the node starts itself (`backend: embedded`)

Blob metadata lives in the shared database (`runtime.db`) for every backend.

**Channel Selection Guide**:
- **Development/Testing**: InMemory or SQLite
- **Production (Durable)**: Redis, Kafka, SQLite, or SQS
- **AWS Production**: SQS (auto-scaling, DLQ support, serverless)
- **Low-Latency Cluster Messaging**: UDP multicast (requires `cluster_name` configuration)
- **High-Throughput**: Kafka
- **Lightweight Pub/Sub**: NATS or Redis

**AWS Backend Selection**:
- **Selection**: each component's `provider_type` (or the `runtime.blob` backend) in the release config selects its backend. `AWS_REGION` only supplies the region; setting it alone switches nothing.
- **Full AWS Stack**: set `provider_type: dynamodb` on the locks, key-value, tuple space and workflow providers, `channel_provider: sqs` and `blob.backend: s3`
- **Hybrid**: Mix AWS and other backends by configuring individual components
- **Cost-Effective**: DynamoDB On-Demand, SQS Standard, S3 Standard

## Production Deployment

### AWS Deployment

PlexSpaces supports full AWS deployment using DynamoDB, SQS, and S3 as backends. All tables, queues, and buckets are automatically created on first use.

> **Workflow tables must be created from the current schema (there is no migration).** The workflow storage's global secondary indexes are keyed as follows: the executions table's `status_index` is keyed by `status_scope` / `created_key`, its `node_index` by `node_owner` / `created_key`, and the definitions table's `scope_index` by `tenant_namespace` / `definition_order`. At startup the storage checks every index and fails naming the one whose keys differ, rather than failing later on a query. Delete the `<prefix>-definitions` and `<prefix>-executions` tables (the step and signal tables are not affected) and let the node create them again; SQL databases likewise must be recreated, because the keyset indexes, including `(tenant_id, namespace, created_at, execution_id)`, are part of the creating migrations. The status write that ends an execution removes its `node_owner`, so the `node_index` holds in-flight executions only; a table whose `node_index` still holds finished entries must be recreated. See the [workflow crate README](../crates/workflow/README.md#database-support).

#### Prerequisites

1. **AWS Account**: Active AWS account with appropriate permissions
2. **AWS CLI**: Installed and configured (`aws configure`)
3. **IAM Permissions**: The following permissions are required:
   - DynamoDB: `CreateTable`, `DescribeTable`, `PutItem`, `GetItem`, `UpdateItem`, `DeleteItem`, `Query`, `Scan`, `BatchWriteItem`
   - SQS: `CreateQueue`, `GetQueueUrl`, `SendMessage`, `ReceiveMessage`, `DeleteMessage`, `GetQueueAttributes`
   - S3: `CreateBucket`, `PutObject`, `GetObject`, `DeleteObject`, `ListBucket`

#### Configuration

Set environment variables, or configure the DynamoDB provider in your `release.yaml` (below):

```bash
# AWS Region (required)
export AWS_REGION=us-east-1

# AWS Credentials (use IAM roles in production, not hardcoded keys)
export AWS_ACCESS_KEY_ID=your-access-key-id
export AWS_SECRET_ACCESS_KEY=your-secret-access-key

# Optional: Override endpoints for local testing
# export DYNAMODB_ENDPOINT_URL=http://localhost:8000
# export SQS_ENDPOINT_URL=http://localhost:4566
# export S3_ENDPOINT_URL=http://localhost:4566
```

Or select DynamoDB per storage provider in `release.yaml` (`runtime.keyvalue_provider`, `runtime.tuplespace_provider` and `runtime.locks_provider` take the same block; leave `access_key_id` / `secret_access_key` empty and use an IAM role or the environment variables above):

```yaml
runtime:
  keyvalue_provider:
    provider_type: dynamodb
    dynamodb:
      region: "us-east-1"
      table_prefix: "plexspaces-"
      endpoint_url: ""  # Leave empty for production
```

##### Workflow storage provider

Workflow definitions, executions, step history and signals live in the shared database
(`runtime.db`, SQLite or PostgreSQL) unless `runtime.workflow_provider` selects another store.
It takes the same `provider_type` block as the other `*_provider` keys, with `sqlite`,
`postgres` or `dynamodb`:

```yaml
runtime:
  db:
    connection_string: sqlite:///var/lib/plexspaces/plexspaces.db
  workflow_provider:           # optional; omit to use the shared db above
    provider_type: dynamodb
    dynamodb:
      region: "us-east-1"
      table_prefix: "plexspaces"   # tables: plexspaces-definitions, plexspaces-executions, ... (default if empty)
      endpoint_url: ""         # set for DynamoDB Local
```

- `dynamodb` needs a node built with the `ddb-backend` feature (`cargo build --features
  ddb-backend` on the root package, or `-p plexspaces-node --features ddb-backend`). Without it
  the node fails at startup with "Workflow storage configuration: the DynamoDB workflow backend
  requires a build with the 'ddb-backend' feature"; it never falls back to the shared database.
- `redis` is refused (there is no Redis workflow backend).
- A `sqlite` or `postgres` provider that carries its own database (`sqlite.database_path`, a
  `postgres` connection string) is migrated when the node opens it; one without a block of its
  own uses `runtime.db`. An in-memory `database_path` (`:memory:`) is opened without a second
  migration (it builds its own schema). An empty `sqlite.database_path` is a startup
  configuration error (it would create a database file in the working directory).
- DynamoDB provider rules (startup configuration errors, "Workflow storage configuration: ..."):
  static credentials (`access_key_id`, `secret_access_key`) are refused - the store uses the
  standard AWS credential chain (environment variables, a profile, an instance or task role),
  like the rest of PlexSpaces; an empty `region` is refused; an empty `table_prefix` means the
  default `plexspaces`. The store appends `-` to the prefix (`{prefix}-definitions`), so the
  default gives `plexspaces-definitions`; give an explicit prefix without a trailing `-`.
- DynamoDB tables are created on first use. Tables and databases must use the tenant-scoped key
  layouts (see the workflow crate README); labels use the `workflow_execution_labels` table and
  the DynamoDB `labels` attribute. The DynamoDB path is compile-checked and unit-tested; the conformance suite against
  DynamoDB Local (`make test-aws-local`, then `cargo test -p plexspaces-workflow --features
  ddb-backend --test integration_tests ddb_conformance -- --include-ignored`) is not part of the default test run.

##### Workflow runner

Whenever the node opens its workflow storage at start (`runtime.workflow_provider`, or the shared
`runtime.db`), it runs one **workflow runner**: executions started on the node are owned by it and
heartbeated, executions of nodes that stopped heartbeating are taken over and resumed, and on
shutdown the node aborts its runs, waits for them and releases its executions so that peers take
them over at once. `runtime.workflow_runner` tunes it; every key is optional and `0` or a missing
key means the default:

```yaml
runtime:
  workflow_runner:
    stale_threshold_seconds: 300      # an execution silent this long is stale (max 86400)
    scan_interval_seconds: 150        # default stale_threshold / 2, jittered down by up to 20 % (max 86400)
    heartbeat_interval_seconds: 30    # default stale_threshold / 3, at most 30 (max 3600)
    max_concurrent_runs: 256          # executions started on this node that run at once (max 100000)
    max_concurrent_resumes: 16        # executions taken over from dead nodes that run at once (max 10000)
    drain_seconds: 0                  # at shutdown let runs finish this long before aborting them (max 3600)
    max_resume_attempts: 5            # takeovers of one execution before it is failed (max 1000)
    resume_backoff_initial_seconds: 300  # default stale_threshold; wait after the first takeover (max 86400)
    resume_backoff_max_seconds: 3600  # longest wait between two takeovers (max 86400); unset = 3600 or the initial wait if longer
    max_map_concurrency: 64           # items of one map step that run at once; a step asking for more is refused (max 10000)
    max_map_items: 1000               # items one map step may have (max 1000000; the save-time width limit is 1000)
    max_parallel_branches: 256        # branches of one parallel step (max 10000)
```

- A heartbeat interval at or above the stale threshold is a **startup configuration error**
  (a live execution would be claimed away from under itself; the threshold counts in whole
  seconds, as the storage compares it). A threshold below three heartbeat intervals starts with
  a warning. Keys above their maximum are refused; unknown keys are refused. The defaults (a 0 or
  missing key) are filled in and the block is validated by `RunnerConfig::from_proto` in the
  workflow crate, not by the YAML/config layer (which passes the values through), and the check
  runs BEFORE the workflow storage is opened: a bad block refuses the start also on a node whose
  workflow storage cannot be opened. A program that builds the config in code gets the same
  checks from `WorkflowRunner::new` and the same defaults from `RunnerConfig::defaults_for`.
- **Signal waits.** A signal step is woken when its storage stores the signal (a bell rung by
  `send_signal`), and re-checks on a backoff capped at 30 s for signals stored by another node
  (1 s on a storage without a bell). The bell is registered before each check, so a signal
  stored in between is not missed.
- **Per-tenant quota (not built).** `max_concurrent_runs` is node-wide: one tenant can use all of
  it. A per-tenant run quota is a hard prerequisite of mounting `WorkflowService` on the public
  API (see PROJECT_TRACKER.md).
- `max_concurrent_resumes` bounds recovery: the scan claims only as many stale executions as it
  has free capacity, and leaves the rest stale for other nodes, so a backlog spreads over the
  cluster. `max_concurrent_runs` is a separate budget, so recovery cannot starve new starts; a
  start at the limit is refused (`RESOURCE_EXHAUSTED` on the gRPC service).
- `drain_seconds` runs inside the shutdown grace period (`shutdown.grace_period_seconds`), as part
  of the first step of the `applications` stage; scopes that could not be released before the
  grace deadline stay owned and count as a timeout of that stage (peers take them after the stale
  threshold, as after a crash).
- **Poison executions.** An execution whose resume never succeeds (an unreadable history, a
  panic, a node that dies on it) is bounded by a counter stored with the execution, so a
  restart or another node does not forget it. Every takeover increments `resume_attempts` and
  backs the execution off (`not_before`): the wait is `resume_backoff_initial_seconds * 2^n`
  (n = takeovers so far), capped at `resume_backoff_max_seconds` and jittered down by up to 20 %.
  A backed-off execution is not listed as stale and cannot be claimed. An execution taken over
  `max_resume_attempts` times is marked `FAILED` (error: `exceeded N resume attempts: ...`),
  loses its owner (the node that last ran it stops at its next heartbeat) and is never
  recovered again. A run that stays alive past its backoff (its next heartbeat) and a
  graceful release reset the count. An explicit initial wait above an explicit maximum is a
  startup configuration error; an unset `resume_backoff_max_seconds` (default 3600) is raised to
  the initial wait when that is longer. With the defaults the first wait equals the stale
  threshold. A manual `Resume` of an execution this node already owns is not counted (a known
  limit); the unattended stale scan is bounded.
  **The two columns/attributes need the current tables:** workflow databases (SQLite,
  PostgreSQL) and DynamoDB execution tables must be created from the current schema (the
  `recovery_index` of DynamoDB projects `not_before`; the storage refuses to start on
  a table whose index lacks it and names it).
- Metrics: `plexspaces_workflow_runs_active`, `plexspaces_workflow_runs_total`,
  `plexspaces_workflow_recovery_scans_total`, `plexspaces_workflow_claims_total` (with
  `result="exhausted"`), `plexspaces_workflow_executions_exhausted_total` (see
  [Metrics](metrics.md#workflow-runner)); a non-critical readiness check `workflow-runner` reports
  a recovery scan that ended or failed three times in a row.
- A node with neither `workflow_provider` nor `db` has no workflow storage and no runner.

Object storage is configured under `runtime.blob` (`backend`, `bucket`, `region`, `endpoint`, `prefix`). See [Configuration File (release.yaml)](#configuration-file-releaseyaml) and `config/release.yaml` for the full schema.

#### Enable AWS Backends

The release config selects the backends (`provider_type: dynamodb` per provider, `channel_provider: sqs`, `blob.backend: s3`); `AWS_REGION` only supplies the region (and enables the DynamoDB and SQS health checks). With every selectable component set to AWS the stack is:

- **Locks**: DynamoDB (`runtime.locks_provider`)
- **KeyValue**: DynamoDB (`runtime.keyvalue_provider`)
- **Channel**: SQS (with DLQ support)
- **Workflow**: DynamoDB (selected with `runtime.workflow_provider`, see [Workflow storage provider](#workflow-storage-provider))
- **Blob Storage**: S3 (object storage)
- **TupleSpace**: DynamoDB (`runtime.tuplespace_provider`)

The scheduler state, journal and blob metadata stay in the shared database (`runtime.db`).

#### Deployment Steps

1. **Configure AWS Credentials**:
   ```bash
   # Option 1: Environment variables
   export AWS_REGION=us-east-1
   export AWS_ACCESS_KEY_ID=your-key
   export AWS_SECRET_ACCESS_KEY=your-secret
   
   # Option 2: AWS CLI configuration
   aws configure
   
   # Option 3: IAM Role (recommended for EC2/ECS)
   # Attach IAM role to EC2 instance or ECS task
   ```

2. **Start PlexSpaces Node**:
   ```bash
   # With AWS backends (selected by provider_type in the release config; AWS_REGION supplies the region)
   export AWS_REGION=us-east-1
   ./target/release/plexspaces start --node-id node1
   ```

3. **Verify AWS Resources**:
   ```bash
   # List DynamoDB tables
   aws dynamodb list-tables --region us-east-1 | grep plexspaces
   
   # List SQS queues
   aws sqs list-queues --region us-east-1 | grep plexspaces
   
   # List S3 buckets
   aws s3 ls | grep plexspaces
   ```

#### AWS EKS Deployment

```bash
# Create EKS cluster
eksctl create cluster --name plexspaces-cluster --region us-east-1

# Create IAM OIDC provider
eksctl utils associate-iam-oidc-provider --cluster plexspaces-cluster --approve

# Create IAM service account with DynamoDB, SQS, S3 permissions
eksctl create iamserviceaccount \
  --name plexspaces-sa \
  --namespace default \
  --cluster plexspaces-cluster \
  --attach-policy-arn arn:aws:iam::aws:policy/AmazonDynamoDBFullAccess \
  --attach-policy-arn arn:aws:iam::aws:policy/AmazonSQSFullAccess \
  --attach-policy-arn arn:aws:iam::aws:policy/AmazonS3FullAccess \
  --approve

# Deploy with IAM role (create the plexspaces-jwt Secret first, see Kubernetes above)
kubectl apply -f k8s/deployment.yaml

# Expose via LoadBalancer (the manifest's own Service `plexspaces` is ClusterIP)
kubectl expose deployment plexspaces-node --name=plexspaces-lb --type=LoadBalancer
```

#### Kubernetes Deployment with AWS

Start from `k8s/deployment.yaml` (authentication on, key Secret mounted) and change only what AWS needs. The container image defaults to authentication **off**, so a manifest that omits the first three environment entries below would deploy an unauthenticated node.

```yaml
# k8s/deployment-aws.yaml (differences from k8s/deployment.yaml)
apiVersion: apps/v1
kind: Deployment
metadata:
  name: plexspaces-node
  labels:
    app: plexspaces
spec:
  replicas: 3
  selector:
    matchLabels:
      app: plexspaces
  template:
    metadata:
      labels:
        app: plexspaces
    spec:
      serviceAccountName: plexspaces-sa  # IAM role via service account
      securityContext:
        fsGroup: 1000                    # lets uid 1000 read the mounted key
      containers:
      - name: plexspaces
        image: plexspaces:latest
        ports:
        - containerPort: 8000
          name: http-grpc
        env:
        - name: PLEXSPACES_DISABLE_AUTH      # override the image's local-development default
          value: "0"
        - name: PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND
          value: "0"
        - name: PLEXSPACES_JWT_PRIVATE_KEY_FILE
          value: "/app/jwt/jwt-es256.pem"
        - name: AWS_REGION
          value: "us-east-1"
        - name: PLEXSPACES_NODE_ID
          valueFrom:
            fieldRef:
              fieldPath: metadata.name
        - name: PLEXSPACES_LISTEN_ADDR
          value: "0.0.0.0:8000"
        # AWS credentials via IAM role (no need to set AWS_ACCESS_KEY_ID)
        volumeMounts:
        - name: jwt
          mountPath: /app/jwt
          readOnly: true
        resources:
          requests:
            cpu: 100m
            memory: 256Mi
          limits:
            cpu: 1000m
            memory: 1Gi
      volumes:
      - name: jwt
        secret:
          secretName: plexspaces-jwt   # kubectl create secret generic plexspaces-jwt --from-file=jwt-es256.pem
          defaultMode: 0440
```

#### Cost Optimization

- **DynamoDB**: Use On-Demand billing mode (auto-scaling, pay per request)
- **SQS**: Standard queues are cost-effective for most workloads
- **S3**: Use S3 Standard for active data, S3 Intelligent-Tiering for variable access patterns
- **Auto-created Resources**: All tables/queues/buckets are created with optimal settings

#### Monitoring

```bash
# CloudWatch metrics are automatically exported
# View in AWS Console:
# - DynamoDB: Tables > Metrics
# - SQS: Queues > Monitoring
# - S3: Buckets > Metrics

# Or use AWS CLI
aws cloudwatch get-metric-statistics \
  --namespace AWS/DynamoDB \
  --metric-name ConsumedReadCapacityUnits \
  --dimensions Name=TableName,Value=plexspaces-locks \
  --start-time 2025-01-01T00:00:00Z \
  --end-time 2025-01-01T23:59:59Z \
  --period 3600 \
  --statistics Sum
```

#### Local Testing with AWS Services

For local development, use Docker Compose to run DynamoDB Local and LocalStack:

```bash
# Start local AWS services
docker-compose -f docker-compose.aws-local.yml up -d

# Set local endpoints
export DYNAMODB_ENDPOINT_URL=http://localhost:8000
export SQS_ENDPOINT_URL=http://localhost:4566
export S3_ENDPOINT_URL=http://localhost:4566
export AWS_REGION=us-east-1
export AWS_ACCESS_KEY_ID=test
export AWS_SECRET_ACCESS_KEY=test

# Run the DynamoDB workflow storage tests against DynamoDB Local
make test-aws-local
```

See [docker-compose.aws-local.README.md](../docker-compose.aws-local.README.md) for details.

### AWS EKS

```bash
# Create EKS cluster
eksctl create cluster --name plexspaces-cluster

# Deploy
kubectl apply -f k8s/deployment.yaml

# Expose via LoadBalancer
kubectl expose deployment plexspaces-node --name=plexspaces-lb --type=LoadBalancer
```

### GCP GKE

```bash
# Create GKE cluster
gcloud container clusters create plexspaces-cluster

# Deploy
kubectl apply -f k8s/deployment.yaml
```

### Azure AKS

```bash
# Create AKS cluster
az aks create --name plexspaces-cluster --resource-group myResourceGroup

# Deploy
kubectl apply -f k8s/deployment.yaml
```

## Health Checks

### gRPC Health Check

```bash
# Using grpc_health_probe
grpc_health_probe -addr=localhost:8000

# Using curl: the HTTP gateway has no /health route; the node list needs a token when
# authentication is on
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/nodes
```

### Kubernetes Health Probes

```yaml
startupProbe:
  grpc:
    port: 8000
    service: startup      # startup complete
  periodSeconds: 5
  failureThreshold: 30

livenessProbe:
  grpc:
    port: 8000
    service: liveness     # alive and not shutting down; ignores dependencies
  initialDelaySeconds: 30
  periodSeconds: 10

readinessProbe:
  grpc:
    port: 8000
    service: readiness    # alive and critical dependencies healthy
  initialDelaySeconds: 10
  periodSeconds: 5
```

The node answers the `grpc.health.v1` service names `startup`, `liveness` and `readiness` (and the empty name for the whole node). Probing `liveness` rather than `readiness` for restarts means a database outage takes the pod out of rotation without restarting it. The shipped manifests use `grpc_health_probe -service=...` with the same names.

## Monitoring

### Metrics Endpoint

```bash
# Prometheus metrics (authentication off: the whole registry; with authentication on a
# bearer token is required and only that token's tenant is returned)
curl http://localhost:8000/metrics
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/metrics
```

### Logging

```bash
# View logs (Docker)
docker logs -f plexspaces-node

# View logs (Kubernetes)
kubectl logs -f -l app=plexspaces
```

## Troubleshooting

### Port Already in Use

```bash
# Find process using port
lsof -i :8000

# Kill process
kill -9 <PID>
```

### Node Won't Start

1. Check logs: `docker logs plexspaces-node`
2. Verify configuration: Check environment variables
3. Test connectivity: `telnet localhost 8000`

### Cluster Not Forming

1. Verify seed nodes are accessible
2. Check firewall rules
3. Ensure all nodes use same cluster configuration

## Deploying WASM Applications

> **📖 For comprehensive WASM deployment guide with polyglot examples, see [WASM Deployment Guide](wasm-deployment.md)**

### Quick Reference

### Method 1: HTTP Multipart Upload (Recommended for Large Files)

**Best for**: Files >5MB (Python WASM, unoptimized builds)

The HTTP deploy endpoint takes a single `app_file` zip containing the WASM module (required), an optional `app-config.toml`, and an optional `static/` directory. See `crates/node/src/http_routes/deploy_routes.rs`.

```bash
# gRPC and HTTP share a single port (e.g., 8000)
zip -j /tmp/calculator-app.zip \
  crates/wasm-runtime/tests/fixtures/calculator_actor.wasm \
  examples/python/apps/calculator/app-config.toml

# With auth enabled, add: -H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN"
# (see scripts/gen-test-jwt.sh and examples/python/apps/calculator/test.sh)
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

**Max zip size**: 200MB

### Method 2: Using the CLI Tool (Small Files Only)

**Best for**: Files <5MB (Rust, optimized JavaScript/Go)

```bash
# Deploy using the CLI (gRPC, 5MB limit)
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id calculator-app \
  --version 1.0.0 \
  --wasm crates/wasm-runtime/tests/fixtures/calculator_actor.wasm

# Or using --wasm-module (alias)
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id calculator-app \
  --wasm-module crates/wasm-runtime/tests/fixtures/calculator_actor.wasm
```

**Note**: The CLI command is `deploy`, not `application deploy`. Use `--wasm` or `--wasm-module` for the WASM file path. For files >5MB, use HTTP multipart upload instead.

> **📖 See [WASM Deployment Guide](wasm-deployment.md) for complete polyglot examples (Rust, Python, TypeScript, Go)**

### Method 3: Using an Example's test.sh

Each WASM example ships a `test.sh` that builds the actor, zips it with its `app-config.toml`, deploys it over HTTP (with a JWT from `scripts/gen-test-jwt.sh`) and exercises it:

```bash
# Terminal 1: start an authenticated node from the repo root
PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem target/debug/plexspaces start \
  --node-id test-node-8091 --listen-addr 0.0.0.0:8091 --release-config release-auth.yaml

# Terminal 2: build, deploy and test the Python calculator example
cd examples/python/apps/calculator
HTTP_PORT=8091 bash test.sh
```

### Method 4: Using gRPC Directly (grpcurl) - Small Files Only

```bash
# Install grpcurl if needed
# macOS: brew install grpcurl
# Linux: See https://github.com/fullstorydev/grpcurl

# Encode WASM file
WASM_BASE64=$(base64 -w 0 calculator_actor.wasm)

# Deploy via gRPC
grpcurl -plaintext \
  -d "{
    \"application_id\": \"calculator-app\",
    \"version\": \"1.0.0\",
    \"wasm_module\": {
      \"name\": \"calculator\",
      \"version\": \"1.0.0\",
      \"module_bytes\": \"${WASM_BASE64}\"
    }
  }" \
  localhost:8000 \
  plexspaces.application.v1.ApplicationDeployService/DeployApplication
```

The node's HTTP gateway serves no JSON deploy route: HTTP deploys use the multipart `POST /api/v1/applications/deploy` of Method 1.

## Deploying Python WASM Actors

### Step 1: Build Python WASM Actors

```bash
cd examples/python/apps/calculator

# Build the actor with the PlexSpaces Python SDK (plexspaces-py build)
./build.sh

# Output: calculator_actor.wasm (next to calculator_actor.py)
```

Each Python example under `examples/python/apps/<name>/` has its own `build.sh`, `app-config.toml` and `test.sh`. `scripts/build-all-wasm.sh` builds them all.

**Prerequisites for Python WASM:**
- Python 3.9+
- `componentize-py` (install with `pip install componentize-py`)

### Step 2: Deploy Each Actor

```bash
# Deploy the calculator actor (zip = WASM module + app-config.toml, uploaded as app_file)
cd examples/python/apps/calculator
zip -j /tmp/calculator-app.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  ${PLEXSPACES_TEST_TOKEN:+-H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN"} \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

To deploy any other Python example, repeat the same steps from its directory (for example `examples/python/apps/bank_account` or `examples/python/apps/payment_handler`). To undeploy: `curl -X DELETE http://localhost:8000/api/v1/applications/calculator-app`.

## WASM Applications Auto-Deploy and Persistence

PlexSpaces supports automatic deployment of WASM applications on node startup and optional persistence of deployed applications to disk.

### Auto-Deploy on Startup

When a node starts, it automatically scans the `wasm_apps_directory` and deploys all valid WASM applications found. This enables Tomcat-style auto-deployment where applications persist across node restarts.

**File Structure** (one directory per tenant, then one per application):
```
{wasm_apps_directory}/
  acme/                          # tenant
    payment-handler/             # application id
      app.wasm                   # Required: WASM module
      application-spec.toml      # Optional: ApplicationSpec config (records tenant_id)
    calculator/
      app.wasm
      application-spec.toml
  globex/
    calculator/
      app.wasm
```

**Supported Format**:
- **Subdirectories**: `apps/<tenant>/<application-id>/app.wasm` + `apps/<tenant>/<application-id>/application-spec.toml`
- Tenant and application directory names must be `[A-Za-z0-9._-]`, at most 128 bytes, not only dots; other entries and symlinked directories are skipped. A spec whose `tenant_id` differs from its tenant directory is rejected; a spec without one takes the directory's tenant.
- **Flat layout** (`apps/<application-id>/app.wasm`): not read. Each application must be in its tenant's directory (`mkdir -p apps/acme && mv apps/payment-handler apps/acme/`); `tenant_id = "acme"` in its `application-spec.toml` is optional.

**Configuration**:
- **Environment Variable**: `PLEXSPACES_WASM_APPS_DIR` (default: `${base_dir}/apps`)
- **Config File**: `runtime.wasm_apps_directory` in `release.yaml`

**Example**:
```bash
# Set custom apps directory
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_NODE_ID=node1 \
  -e PLEXSPACES_WASM_APPS_DIR=/app/data/apps \
  -v /host/path/apps:/app/data/apps:ro \
  plexobject/plexspaces:latest
```

### Saving WASM Files on API Deployment

When deploying WASM applications via HTTP/gRPC API, you can optionally save the WASM files to disk for persistence and auto-deploy on next restart.

**Configuration**:
- **Environment Variable**: `PLEXSPACES_SAVE_WASM_APPS=1` (default: disabled)
- There is no release YAML key for this setting (the environment variable is the only switch)

**Important Notes**:
- ⚠️ **Only saves during API deployments** (HTTP/gRPC) - NOT during auto-deploy
- ⚠️ **Disabled by default** - only enable for testing/development
- ⚠️ **Production**: Use proper deployment pipelines, don't save arbitrary WASM files
- Files are saved atomically (temp file → atomic move) to prevent corruption
- Saved files live under the deploying tenant: `{wasm_apps_directory}/{tenant}/{application-id}/app.wasm` and `.../application-spec.toml` (the spec records the tenant, so the app reloads under it)

**Example**:
```bash
# Enable saving WASM files on API deployment
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_NODE_ID=node1 \
  -e PLEXSPACES_WASM_APPS_DIR=/app/data/apps \
  -e PLEXSPACES_SAVE_WASM_APPS=1 \
  -v /host/path/apps:/app/data/apps \
  plexobject/plexspaces:latest

# Deploy via API as tenant "acme" - files will be saved to /app/data/apps/acme/payment-handler/app.wasm and application-spec.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -F "application_id=payment-handler" \
  -F "version=1.0.0" \
  -F "app_file=@payment-handler.zip"   # zip containing the .wasm (+ optional app-config.toml)

# On next restart, payment-handler will be auto-deployed automatically from the subdirectory
```

**Workflow**:
1. Deploy WASM app via API with `PLEXSPACES_SAVE_WASM_APPS=1`
2. Files are atomically saved to `{wasm_apps_directory}/{tenant}/{application-id}/app.wasm` and `.../application-spec.toml`
3. On next node restart, the application is automatically detected and deployed from the subdirectory
4. Redeploying via API overwrites the old files with the new version

## Verifying Deployment

### Check Applications

```bash
# List all applications
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/applications | jq

# Or check via dashboard API
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/applications | jq '.applications[]'
```

### View Dashboard

```bash
# Open dashboard in browser
open http://localhost:8000

# Or view specific endpoints
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/summary | jq
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/applications | jq
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/actors | jq
```

## Complete Deployment Example

```bash
# 1. Build PlexSpaces binaries
make release

# 2. Start node (in one terminal)
cargo run --release --bin plexspaces -- start --node-id test-node --listen-addr 0.0.0.0:8000

# 3. Build the Python WASM actor (in another terminal)
cd examples/python/apps/calculator
./build.sh

# 4. Zip the module with its config and deploy over HTTP (add an Authorization header if auth is enabled)
zip -j /tmp/calculator-app.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"

# 5. Verify deployment
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/applications | jq '.applications[] | select(.name == "calculator")'

# 6. View dashboard
open http://localhost:8000
```

## Troubleshooting Deployment

### Deployment fails

```bash
# Check node is running
curl -I http://localhost:8000/dashboard   # public page (no /api/v1/health route; gRPC probes use grpc.health.v1.Health/Check)

# Check WASM file exists and is valid
file crates/wasm-runtime/tests/fixtures/calculator_actor.wasm

# Check gRPC connection
grpcurl -plaintext localhost:8000 list
```

### WASM file too large

```bash
# Check file size
ls -lh crates/wasm-runtime/tests/fixtures/*.wasm examples/python/apps/*/*.wasm

# Python WASM files are typically ~39MB (includes Python runtime)
# This is normal for componentize-py builds
```

## Docker Quick Reference

### Official Docker Image

- **Image**: `plexobject/plexspaces:latest`
- **Registry**: Docker Hub (https://hub.docker.com/r/plexobject/plexspaces)
- **Default Behavior**: Starts empty node, ready for WASM deployments
- **Authentication**: The image sets `PLEXSPACES_DISABLE_AUTH=1` (and `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`) for local development; run with `-e PLEXSPACES_DISABLE_AUTH=0` and a JWT key to enable it. `docker-compose.yml` enables it by default.

### Common Docker Commands

```bash
# Pull latest image
docker pull plexobject/plexspaces:latest

# Run empty node (production, auth enabled)
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -v /path/to/certs:/app/certs:ro \
  -e PLEXSPACES_DISABLE_AUTH=0 \
  -e PLEXSPACES_JWT_PRIVATE_KEY_FILE=/app/certs/jwt-es256.pem \
  plexobject/plexspaces:latest

# Run empty node (testing, auth disabled)
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  plexobject/plexspaces:latest

# Run with debug logs (similar to scripts/server.sh)
docker run -d \
  --name plexspaces-node \
  -p 8000:8000 \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  -e RUST_LOG=warn,plexspaces_actor=debug,plexspaces_node=debug,plexspaces_services=debug,plexspaces_wasm_runtime=debug,plexspaces_actor=debug,plexspaces_application=debug,plexspaces_facet=debug,plexspaces_mailbox=debug \
  plexobject/plexspaces:latest

# Run with docker-compose (auth enabled by default)
docker-compose up -d

# Run docker-compose with auth disabled (testing)
PLEXSPACES_DISABLE_AUTH=1 PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 docker-compose up

# View logs
docker logs -f plexspaces-node

# Stop node
docker stop plexspaces-node

# Remove container
docker rm plexspaces-node
```

### Docker Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `PLEXSPACES_NODE_ID` | Node identifier | `node1` |
| `PLEXSPACES_LISTEN_ADDR` | gRPC listen address | `0.0.0.0:8000` |
| `PLEXSPACES_CLUSTER_NAME` | Logical cluster (registry, placement, messaging); same on all nodes in a cluster. When unset and release `node.cluster_name` is empty, `initialize` uses `default`. | - |
| `PLEXSPACES_RELEASE_CONFIG_PATH` | Path to the release config the node loads (the variable the binary reads; the `Dockerfile`s and compose files set it to `/app/config/release.yaml`) | `/app/config/release.yaml` in the provided images |
| `PLEXSPACES_BASE_DIR` | Base directory for data | `/app/data` |
| `PLEXSPACES_DISABLE_AUTH` | Disable auth (testing only) | `1` in the published image; set `0` and configure a JWT key to enable auth |
| `PLEXSPACES_JWT_PRIVATE_KEY_FILE` | Path to the ES256 PEM private key shared by all nodes | Not set |
| `PLEXSPACES_MTLS_CA_CERT` | Path to the CA certificate for outbound node-to-node TLS | Not set |
| `PLEXSPACES_MTLS_SERVER_CERT` | Path to the certificate presented to peers | Not set |
| `PLEXSPACES_MTLS_SERVER_KEY` | Path to its private key | Not set |

### Building Docker Image

#### Build Locally

```bash
# Build latest image
docker build -t plexobject/plexspaces:latest .

# Build with Firecracker enabled in addition to the default dashboard support
docker build --build-arg ENABLE_FIRECRACKER=1 -t plexobject/plexspaces:latest .

# Build with version tag
docker build -t plexobject/plexspaces:v0.1.0 .

# Build and tag multiple versions
docker build -t plexobject/plexspaces:latest \
             -t plexobject/plexspaces:v0.1.0 \
             -t plexobject/plexspaces:v0.1 .
```

#### Build Options

```bash
# Build default image (dashboard enabled, firecracker disabled)
docker build -t plexobject/plexspaces:latest .

# Build with extra plexspaces-cli features
docker build \
  --build-arg FEATURES="some-cli-feature" \
  -t plexobject/plexspaces:latest .

# Build with Firecracker enabled
docker build \
  --build-arg ENABLE_FIRECRACKER=1 \
  -t plexobject/plexspaces:latest .

# Build without cache (force rebuild)
docker build --no-cache -t plexobject/plexspaces:latest .

# Build and see build output
docker build --progress=plain -t plexobject/plexspaces:latest .
```

**Note**: By default, the Dockerfile builds with `plexspaces-node/dashboard` enabled and Firecracker disabled. Set `ENABLE_FIRECRACKER=1` to include both `plexspaces-cli/firecracker` and `plexspaces-node/firecracker`. Firecracker is opt-in everywhere: `plexspaces-node` has `default = ["dashboard"]` and `plexspaces-cli` has no default features, so a plain `cargo build` links no VM code (for a source build, `cargo build -p plexspaces-cli --features firecracker`). Even when enabled, the node does not register the Firecracker gRPC service (see [Services](services.md#firecrackervmservice)); the `plexspaces vm` commands need a Linux host with KVM.

**Entrypoint** (`Dockerfile`, `Dockerfile.firecracker`, `Dockerfile.firecracker.optimized`): the entrypoint is a shell that runs `exec plexspaces start --node-id "$PLEXSPACES_NODE_ID" --listen-addr "$PLEXSPACES_LISTEN_ADDR" --release-config "$PLEXSPACES_RELEASE_CONFIG_PATH"`, so `-e PLEXSPACES_NODE_ID=...` (and the other two variables) change what the node starts with, and the node stays PID 1 and receives SIGTERM. Arguments given after the image name (or `args:` in a Kubernetes manifest) are appended, so repeating one of those flags duplicates it: set the variables instead. The shipped `k8s/` manifests set `PLEXSPACES_NODE_ID` from the pod name this way.

**Firecracker images** (`Dockerfile.firecracker`, `Dockerfile.firecracker.optimized`): unlike the main image they do not turn authentication off, so a node started from them refuses to run without a key. Mount an ES256 key and set `PLEXSPACES_JWT_PRIVATE_KEY_FILE`, or for local development only set `PLEXSPACES_DISABLE_AUTH=1` together with `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1` (as `docker-compose.firecracker-test.yml` does, labelled as local testing). Both install Firecracker v1.4.0.

#### Verify Build

```bash
# Check image was created
docker images | grep plexspaces

# Test the image locally
docker run --rm \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  -p 8000:8000 \
  
  plexobject/plexspaces:latest

# Check image size
docker images plexobject/plexspaces:latest
```

### Publishing Docker Images to Docker Hub

#### Prerequisites

1. **Docker Hub Account**: Ensure you have an account at https://hub.docker.com
2. **Organization Access**: You must have push access to the `plexobject` organization
3. **Docker CLI**: Docker must be installed and configured

#### Step-by-Step Publishing Process

**Step 1: Login to Docker Hub**

```bash
# Login to Docker Hub
docker login

# Or login with username explicitly
docker login -u plexobject

# Login with password from stdin (for CI/CD)
echo $DOCKER_PASSWORD | docker login -u plexobject --password-stdin
```

**Step 2: Build the Image**

```bash
# Build the image with proper tags
docker build -t plexobject/plexspaces:latest \
             -t plexobject/plexspaces:v0.1.0 \
             .
```

**Step 3: Tag the Image (if needed)**

```bash
# Tag existing image
docker tag plexobject/plexspaces:latest plexobject/plexspaces:v0.1.0

# Tag with commit hash (for traceability)
docker tag plexobject/plexspaces:latest plexobject/plexspaces:$(git rev-parse --short HEAD)

# Tag with date
docker tag plexobject/plexspaces:latest plexobject/plexspaces:$(date +%Y%m%d)
```

**Step 4: Push to Docker Hub**

```bash
# Push latest tag
docker push plexobject/plexspaces:latest

# Push version tag
docker push plexobject/plexspaces:v0.1.0

# Push all tags at once
docker push plexobject/plexspaces:latest
docker push plexobject/plexspaces:v0.1.0
```

#### Using the Publishing Script

A complete publishing script is available at `scripts/publish-docker.sh`:

```bash
# Make executable (if not already)
chmod +x scripts/publish-docker.sh

# Publish with version (also tags as latest)
./scripts/publish-docker.sh v0.1.0

# Publish latest only
./scripts/publish-docker.sh latest

# Publish default image (dashboard enabled, firecracker disabled)
./scripts/publish-docker.sh v0.1.0

# Publish with Firecracker enabled
./scripts/publish-docker.sh v0.1.0 "" 1
```

The script will:
1. Build the Docker image
2. Verify the image was created
3. Prompt for Docker Hub login (if not already logged in)
4. Push the version tag
5. Push the latest tag (if version provided)
6. Display success message with Docker Hub URL

**Manual Publishing** (if you prefer to run commands manually):

```bash
# Build image
docker build -t plexobject/plexspaces:v0.1.0 -t plexobject/plexspaces:latest .

# Login to Docker Hub
docker login

# Push version tag
docker push plexobject/plexspaces:v0.1.0

# Push latest tag
docker push plexobject/plexspaces:latest
```

#### Versioning Best Practices

```bash
# Semantic versioning
docker build -t plexobject/plexspaces:v1.2.3 .
docker push plexobject/plexspaces:v1.2.3

# Major version tag (v1)
docker tag plexobject/plexspaces:v1.2.3 plexobject/plexspaces:v1
docker push plexobject/plexspaces:v1

# Minor version tag (v1.2)
docker tag plexobject/plexspaces:v1.2.3 plexobject/plexspaces:v1.2
docker push plexobject/plexspaces:v1.2

# Latest tag
docker tag plexobject/plexspaces:v1.2.3 plexobject/plexspaces:latest
docker push plexobject/plexspaces:latest
```

#### Publishing from CI/CD

**GitHub Actions Example**:

```yaml
name: Build and Push Docker Image

on:
  push:
    tags:
      - 'v*'

jobs:
  build-and-push:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v3
      
      - name: Set up Docker Buildx
        uses: docker/setup-buildx-action@v2
      
      - name: Login to Docker Hub
        uses: docker/login-action@v2
        with:
          username: ${{ secrets.DOCKER_USERNAME }}
          password: ${{ secrets.DOCKER_PASSWORD }}
      
      - name: Extract version from tag
        id: tag
        run: echo "VERSION=${GITHUB_REF#refs/tags/}" >> $GITHUB_OUTPUT
      
      - name: Build and push
        uses: docker/build-push-action@v4
        with:
          context: .
          push: true
          tags: |
            plexobject/plexspaces:${{ steps.tag.outputs.VERSION }}
            plexobject/plexspaces:latest
```

#### Verify Published Image

```bash
# Pull and test published image
docker pull plexobject/plexspaces:latest

# Run published image
docker run --rm \
  -e PLEXSPACES_DISABLE_AUTH=1 \
  -p 8000:8000 \
  
  plexobject/plexspaces:latest

# Check image on Docker Hub
# Visit: https://hub.docker.com/r/plexobject/plexspaces/tags
```

#### Troubleshooting

**Permission Denied**:
```bash
# Ensure you're logged in
docker login

# Check you have access to plexobject organization
# Visit: https://hub.docker.com/orgs/plexobject/members
```

**Image Not Found**:
```bash
# Verify image exists locally
docker images | grep plexspaces

# Check image name matches Docker Hub repository
# Repository: plexobject/plexspaces
```

**Push Fails**:
```bash
# Check Docker Hub rate limits
# Free tier: 200 pulls per 6 hours
# Authenticated: 200 pulls per 6 hours
# Pro: Unlimited

# Retry push
docker push plexobject/plexspaces:latest
```

**Note**: Ensure you have push access to the `plexobject` Docker Hub organization. Contact your organization administrator if you don't have access.

## Next Steps

- [Getting Started](getting-started.md): Learn the basics and create your first actor
- [Usage Guide](usage.md): Practical usage patterns and examples
- [Security Guide](security.md): Configure security, mTLS, JWT, and tenant isolation
- [Concepts Guide](concepts.md): Understand core concepts
- [Architecture](architecture.md): Understand the system design
- [Examples](../examples/README.md): Explore example applications
- [Use Cases](use-cases.md): See real-world applications
