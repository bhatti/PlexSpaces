# Installation and Operations

How to run PlexSpaces nodes on Docker, Docker Compose, Kubernetes or a plain machine, and how to configure them.
A node is one `plexspaces start` process; gRPC, REST and the dashboard share one port (8000 in the image, 9001 in the StatefulSet).
For a 1-minute local start see [Quick Start: Server](quick-start-server.md). Security settings live in [Security](security.md).

## Contents

1. [Choose a method](#choose-a-method)
2. [Docker](#docker)
3. [Docker Compose](#docker-compose)
4. [Kubernetes](#kubernetes)
5. [Bare metal (from source)](#bare-metal-from-source)
6. [Release config](#release-config)
7. [Databases and backends](#databases-and-backends)
8. [Environment variables](#environment-variables)
9. [Operations: health, metrics, logs](#operations-health-metrics-logs)
10. [WASM applications: auto-deploy and persistence](#wasm-applications-auto-deploy-and-persistence)
11. [AWS](#aws)
12. [Troubleshooting](#troubleshooting)

Related: [CLI](cli.md), [WASM deployment](wasm-deployment.md), [Metrics](metrics.md), [Detailed design](detailed-design.md).

---

## Choose a method

| Method | Good for | Storage | Auth |
|---|---|---|---|
| `docker run` | Trying it, one node | SQLite in the container | Off in the image |
| Docker Compose | One node plus Postgres and an object store | Postgres | On (needs a key file) |
| Kubernetes `deployment.yaml` | Several stateless nodes, quick demo | SQLite in `emptyDir` | On |
| Kubernetes `statefulset.yaml` | Real cluster with a shared database | Postgres (from a Secret) | On |
| From source | Development | SQLite | Your choice |

```mermaid
flowchart TD
    A["Need a node"] --> B{"Where?"}
    B -->|"Laptop"| C["From source or docker run"]
    B -->|"Single server"| D["Docker Compose"]
    B -->|"Cluster"| E["Kubernetes StatefulSet"]
    C --> F["Release config"]
    D --> F
    E --> F
```

Every method ends with the same binary and a [release config](#release-config).

## Docker

The image is built from `Dockerfile` (Debian slim, runs as user `plexspaces`, listens on 8000, includes the dashboard and `grpc_health_probe`).

```bash
docker run -d --name plexspaces-node -p 8000:8000 plexobject/plexspaces:latest
curl -I http://localhost:8000/dashboard
```

**Defaults baked into the image** (override with `-e`):

| Variable | Image default | Why |
|---|---|---|
| `PLEXSPACES_RELEASE_CONFIG_PATH` | `/app/config/release.yaml` | The entrypoint passes it to `--release-config`. |
| `PLEXSPACES_NODE_ID` | `node1` | Passed as `--node-id`. |
| `PLEXSPACES_LISTEN_ADDR` | `0.0.0.0:8000` | Passed as `--listen-addr`. |
| `PLEXSPACES_BASE_DIR` | `/app/data` | Database, apps and blobs live here. Mount a volume. |
| `PLEXSPACES_DISABLE_AUTH` | `1` | Local convenience. `1`, `true` or `yes` forces auth off. `0` or unset leaves the config file's `disable_auth` in charge. |
| `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND` | `1` | Needed because the container binds `0.0.0.0` with auth off. |
| `RUST_LOG` | `warn` | Log filter. |

The entrypoint is `plexspaces start --node-id $PLEXSPACES_NODE_ID --listen-addr $PLEXSPACES_LISTEN_ADDR --release-config $PLEXSPACES_RELEASE_CONFIG_PATH`; extra container arguments are appended. The healthcheck runs `grpc_health_probe -service=readiness`.

**Own config, persistent data, auth on.** The image's default `release.yaml` has `disable_auth: true`, so mount a config where `runtime.security.disable_auth` is `false`, and set the variable to `0` to cancel the image default:

```bash
docker run -d --name plexspaces-node -p 8000:8000 \
  -e PLEXSPACES_DISABLE_AUTH=0 -e PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=0 \
  -e PLEXSPACES_JWT_PRIVATE_KEY_FILE=/app/jwt/jwt-es256.pem \
  -v "$PWD/certs/jwt-es256.pem:/app/jwt/jwt-es256.pem:ro" \
  -v "$PWD/my-release.yaml:/app/config/release.yaml:ro" \
  -v plexspaces-data:/app/data \
  plexobject/plexspaces:latest
```

Create the key with `openssl ecparam -genkey -name prime256v1 -noout -out certs/jwt-es256.pem`. Use the same key on every node of a cluster.

### Build the image

```bash
make docker-build                                   # plexspaces:latest from Dockerfile
make docker-build-firecracker                       # plexspaces:firecracker (partial feature, see CLI vm)
./scripts/build-docker.sh v0.1.0 myregistry/plexspaces      # [tag] [registry] [features] [enable_firecracker]
./scripts/publish-docker.sh v0.1.0                          # builds and pushes plexobject/plexspaces
```

Build arguments of `Dockerfile`: `FEATURES` (extra `plexspaces-cli` features) and `ENABLE_FIRECRACKER=1`. Other Dockerfiles: `Dockerfile.hybrid` (SQLite plus Redis channels, `make docker-build-hybrid`), `Dockerfile.firecracker`, `Dockerfile.firecracker.optimized` and `Dockerfile.firecracker-test`. The Makefile targets `docker-build-sqlite`, `docker-build-postgres` and `docker-build-wasm` name Dockerfiles that are not in the repo, so they fail.

## Docker Compose

`docker-compose.yml` starts three services on one network: Postgres 16, an S3-compatible object store (`rustfs`, port 9000; a node that starts `rustfs` itself passes it the data directory positionally and a generated key pair, see [detailed design](detailed-design.md#blobs)) and one PlexSpaces node on port 8000.

```bash
mkdir -p certs && openssl ecparam -genkey -name prime256v1 -noout -out certs/jwt-es256.pem   # once
docker-compose up -d            # or: make docker-compose-up
docker-compose logs -f plexspaces-node          # make docker-compose-logs follows all services
docker-compose down             # make docker-compose-down
```

How it is wired:
- The node mounts `./config` (so it uses `config/release.yaml`) and the key file at `/app/jwt/jwt-es256.pem`, and keeps data in the `plexspaces-data` volume.
- Auth is **on** by default. For a quick dev run: `PLEXSPACES_DISABLE_AUTH=1 PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 docker-compose up`.
- `config/release.yaml` reads these variables, which the compose file sets: `NODE_ID`, `NODE_LISTEN_ADDRESS`, `GRPC_ADDRESS`, `DATABASE_URL`, `LOCKS_BACKEND` and `LOCKS_DATABASE_URL`, `KEYVALUE_BACKEND` and `KEYVALUE_DATABASE_URL`, `TUPLESPACE_BACKEND` and `TUPLESPACE_DATABASE_URL`, `CHANNEL_BACKEND`, and `BLOB_*`.
- Compose points the shared database, locks and key-value at Postgres. Tuplespace stays on SQLite unless you set `TUPLESPACE_BACKEND` ([why](#databases-and-backends)).

Other files: `docker-compose.dev.yml` (Postgres plus a node, auth off, development only), `docker-compose.aws-local.yml` (DynamoDB Local and LocalStack, see [AWS](#aws)), `docker-compose.firecracker-test.yml`.

## Kubernetes

Manifests are in `k8s/`. They run the image `plexspaces:latest`; build it, push it to a registry your cluster can pull from, and edit `image:` (or `kubectl set image`).

| File | Workload | Port | Storage | Notes |
|---|---|---|---|---|
| `k8s/deployment.yaml` | Deployment, 3 replicas, Service `plexspaces`, ConfigMap | 8000 | SQLite in an `emptyDir` (lost on restart) | Quick demo |
| `k8s/statefulset.yaml` | StatefulSet, 3 replicas, headless Service, ConfigMap, 10Gi volume per pod | 9001 | Postgres from the `plexspaces-db-credentials` Secret | Pods find each other as seed nodes |
| `k8s/secrets.yaml` | Secret templates (empty values) | | | Fill in, never commit real values |

```bash
# Secret with the shared ES256 key (all nodes must use the same key)
openssl ecparam -genkey -name prime256v1 -noout -out jwt-es256.pem
kubectl create secret generic plexspaces-jwt --from-file=jwt-es256.pem=jwt-es256.pem

# StatefulSet also needs a database Secret
kubectl create secret generic plexspaces-db-credentials \
  --from-literal=postgres-host=... --from-literal=postgres-port=5432 \
  --from-literal=postgres-database=... --from-literal=postgres-user=... --from-literal=postgres-password=...

./scripts/deploy-k8s.sh [namespace] [deployment|statefulset]    # checks Secrets, applies the manifest, waits for rollout
kubectl logs -f -l app=plexspaces
```

**Dashboard access.** The dashboard page (`/dashboard`) shares the node's HTTP port and its data comes from `/api/v1/dashboard/*`, which needs a bearer token when auth is on. Reach it with a port-forward: `kubectl port-forward svc/plexspaces 8000:8000` for the Deployment, or `kubectl port-forward pod/plexspaces-node-0 9001:9001` for the StatefulSet (its Service is headless), then open `http://localhost:8000/dashboard` (or `:9001`). Sign-in and tokens: [Security](security.md#authentication).

Facts about the manifests:
- Each pod's node id is its pod name (`PLEXSPACES_NODE_ID` from the downward API). Auth is on (`PLEXSPACES_DISABLE_AUTH=0`) and the key comes from `PLEXSPACES_JWT_PRIVATE_KEY_FILE`.
- Probes use `grpc_health_probe` with the services `startup`, `liveness` and `readiness` (see [health](#operations-health-metrics-logs)).
- `terminationGracePeriodSeconds: 45` must stay above `shutdown.global_timeout_seconds` (default 30), or the kubelet kills a pod mid-shutdown.
- The nodes do not terminate TLS. The StatefulSet ConfigMap sets `allow_insecure_node_transport: true`, which sends the node token in plaintext to the seed nodes. For production put a service mesh or TLS sidecar in front, or enable `inbound_tls` and mTLS ([Security](security.md)) and remove that line.
- The Makefile targets `k8s-deploy`, `k8s-undeploy`, `k8s-status` and `k8s-logs` expect a `k8s/service.yaml` that does not exist. Use `scripts/deploy-k8s.sh` and `kubectl`.

## Bare metal (from source)

```bash
git clone https://github.com/bhatti/PlexSpaces.git && cd PlexSpaces
make build-cli                         # target/debug/plexspaces
cargo build --release -p plexspaces-cli      # target/release/plexspaces
```

Needs Rust 1.95 (`rust-toolchain.toml`). Generated protobuf code is checked in; you only need `buf` and `make proto` when you change `.proto` files. On macOS, if cargo cannot download crates, set `SSL_CERT_FILE` to your CA bundle.

```bash
# Development: no auth, loopback only
PLEXSPACES_DISABLE_AUTH=1 target/debug/plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000

# With a config file and auth on
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=./certs/jwt-es256.pem
target/release/plexspaces start --node-id node1 --listen-addr 0.0.0.0:8000 --release-config my-release.yaml
```

**Slim build for embedding.** A node that hosts only native actors can drop the WASM runtime and the dashboard, which removes `wasmtime` from the dependency tree:

```bash
cargo build --release -p plexspaces-node --no-default-features
cargo tree -p plexspaces-node --no-default-features -e normal | grep -c wasmtime   # 0
```

`--features wasm` and `--features dashboard` add either back. See [plexspaces-node features](../crates/node/README.md#features).

**CLI features and the worker build.** `plexspaces-cli` has the default features `wasm`, `dashboard` and `jemalloc`. A thin worker ([WebSocket](websocket.md#no-listening-port-the-thin_worker-profile)) needs none of them, and drops jemalloc to stay within its memory target:

```bash
cargo build --release -p plexspaces-cli --no-default-features   # worker
cargo build --release -p plexspaces-cli                        # leader / full node
```

`--features jemalloc` adds the allocator back (better throughput under many threads, more idle memory). Measured sizes: [WebSocket](websocket.md#no-listening-port-the-thin_worker-profile).

`scripts/server.sh [PORT]` starts a local development node on a port (default 8091) with certificates and logs for the repo's example tests; it stops whatever listens on that port first, and `AUTH_ENABLED=false` skips the OIDC settings it otherwise requires. To run under a service manager (systemd, launchd), run the same command in the foreground; SIGTERM triggers a graceful shutdown.

---

## Release config

A release config is a YAML file that describes one node: identity, storage, security, limits and applications. Pass it with `plexspaces start --release-config <file>` (the Docker image does this from `PLEXSPACES_RELEASE_CONFIG_PATH`). Generate a starting file with `plexspaces generate-release-config`.

Rules that apply everywhere:
- Precedence: environment variables, then the file, then built-in defaults. The `--node-id` flag beats everything.
- Values may use `${NAME}` (required) or `${NAME:-default}`. The default must be non-empty and cannot contain `}`; substitutions cannot nest. The loader also expands inside comments, so do not write the syntax in a comment.
- Secrets are read from environment variables; the loader rejects hard-coded secrets in `security`.

### Release YAML validation

Unknown keys are errors. Every section rejects a key the loader does not know and names it, so a misspelled option cannot silently do nothing. The accepted keys are the fields in `crates/node/src/config/yaml.rs`. Every `*release*.yaml` file in the repo root and `config/` is loaded by a test, so those files are always valid examples. Keep doc snippets to keys from `yaml.rs`.

### Layout

```yaml
name: my-cluster
version: 1.0.0
node:
  id: node1
  listen_addr: 0.0.0.0:8000      # also accepted as listen_address
  cluster_seed_nodes: []         # "host:port" of peers; empty for a single node
runtime:
  db: { connection_string: "", pool_size: 10, auto_migrate: true }   # shared database
  grpc: { enabled: true, address: 0.0.0.0:8000 }
  channel_provider: in_memory
  security: { disable_auth: false }
applications: []
shutdown: { global_timeout_seconds: 30, grace_period_seconds: 25, grpc_drain_timeout_seconds: 10 }
```

| Section | Keys | Notes |
|---|---|---|
| `node` | `id`, `listen_addr`, `cluster_seed_nodes`, `blob_http_port`, `max_thin_sessions_per_tenant`, `max_thin_sessions`, `actor_quota`, `supervision_limits`, `scheduling_limits` | `0` or absent means the default. Actor quota default is 1,000,000 per tenant. |
| `runtime.db` | `connection_string`, `pool_size`, `auto_migrate`, `migration_paths` | Default `sqlite://${base_dir}/db/plexspaces.db?mode=rwc`. |
| `runtime.base_dir`, `wasm_apps_directory` | | Defaults `~/plexspaces` and `${base_dir}/apps`. |
| `runtime.*_provider` | `locks_provider`, `keyvalue_provider`, `tuplespace_provider`, `workflow_provider`, `channel_provider`, `mailbox_provider` | See [backends](#databases-and-backends). |
| `runtime.blob` | `backend`, `bucket`, `endpoint`, `region`, `prefix`, keys | See [backends](#databases-and-backends). |
| `runtime.grpc` | `enabled`, `address`, `max_connections`, `keepalive_interval_seconds`, `rate_limit`, `compression`, `cors_allowed_origins`, `served_hosts`, `tcp_backlog`, `tracing` | See [gRPC server layers](#grpc-server-layers). |
| `runtime.health` | `heartbeat_interval_seconds` (5), `heartbeat_timeout_seconds` (30), `registry_url` | |
| `runtime.security` | `disable_auth`, `allow_unauthenticated_public_bind`, `allow_insecure_node_transport`, `trusted_proxies`, `application_seed_node_allowlist`, `jwt`, `mtls`, `oidc` | Meaning and hardening: [Security](security.md). |
| `runtime.service_links` | outbound HTTP links apps may use | An app can only use links it declares in `[[required_service_links]]`. |
| `runtime.pools`, `pool_quota`, `outbox`, `tasks`, `task_quota`, `secrets`, `workflow_runner`, `metrics` | | Sections below. |
| `applications` | `name`, `version`, `enabled`, `auto_start`, `dependencies`, `restart_policy`, `start_timeout_seconds`, `shutdown_timeout_seconds`, `required_service_links`, `allowed_namespaces` | Applications started with the node. |
| `shutdown` | see below | |
| `env` | map of strings | Carried in the release spec. |

### Shutdown limits (`shutdown:`)

On SIGTERM or SIGINT the node runs one bounded graceful shutdown.

| Key | Default | Meaning |
|---|---|---|
| `global_timeout_seconds` | 30 | Hard limit for the whole shutdown. |
| `grace_period_seconds` | 25 | Time to stop applications, shared by all of them. |
| `grpc_drain_timeout_seconds` | 10 | How long to wait for in-flight requests after the node reports NOT_SERVING. |

- `0` or missing means the default. Grace and drain must not exceed global, and nothing may exceed 3600; otherwise the file is refused and the key is named.
- An application may set `shutdown_timeout_seconds` to shorten its share. Applications stop one at a time, last listed first. One that overruns is abandoned and marked failed.
- The last 2 s of the global limit are kept for unregistering the node and closing channels.
- Details: [Detailed design: application shutdown](detailed-design.md#node-shutdown).

### gRPC server layers

From the outside in: failed-auth limiter (per client address), call metrics and tracing span, in-flight counter for the shutdown drain, then per service authentication and a per-tenant rate limit.

```yaml
runtime:
  grpc:
    rate_limit: { requests_per_second: 200, burst: 400, max_tenants: 10000 }   # per tenant, per node; off when unset
    tracing: { otlp_endpoint: "http://otel-collector:4317", sampling_rate: 0.1 }
    max_connections: 10000          # accepted connections per listener; 0 = 10000
    keepalive_interval_seconds: 30  # HTTP/2 ping
    tcp_backlog: 1024               # not settable by environment variable
```

- A refused call gets `RESOURCE_EXHAUSTED` with a retry hint. Peer-node calls and the liveness probe are exempt.
- `served_hosts` lists the host names browsers use to reach the node's pages (needed behind a proxy). `cors_allowed_origins` lists other allowed browser origins. See [Security](security.md).

### gRPC compression

`runtime.grpc.compression: { mode, algorithm }` with `mode` = `off` (default), `accept_only` or `enabled`, and `algorithm` = `gzip` (default) or `zstd`.

| `mode` | Receives compressed | Sends compressed |
|---|---|---|
| `off` | No (`UNIMPLEMENTED`) | No |
| `accept_only` | Yes | Only replies to callers that asked |
| `enabled` | Yes | Requests too |

Roll out in two steps: `accept_only` on every node, then `enabled`. A node in `enabled` fails calls to a peer still in `off`. Every message is compressed, so use it only for large payloads over slow links.

### Inbound TLS

`runtime.security.mtls.inbound_tls` is `off` (default; a proxy terminates TLS), `tls` or `mtls`. It reuses `client_certificate`, `client_private_key` and `ca_certificate`, or `PLEXSPACES_MTLS_*`. Certificates are re-read every `inbound_tls_reload_interval_seconds` (60). Native Kubernetes `grpc:` probes cannot talk to a TLS listener; use an `exec` probe with `grpc_health_probe -tls`. Certificate requirements, CRLs and node-to-node rules are in [Security](security.md#node-to-node-authentication).

### Worker pools

`runtime.pools` defines pool templates. A pool for a (tenant, namespace) is created on its first checkout, so scopes never share workers.

```yaml
runtime:
  pools:
    - { name: inference, actor_type: Inferencer, min_size: 1, max_size: 8, initial_size: 2, checkout_timeout_seconds: 5 }
  pool_quota: { max_pools: 16, max_workers: 256 }     # per (tenant, namespace)
```

An impossible template (bad name, `min_size <= initial_size <= max_size` broken, `max_size` over the quota) stops startup and names the template. See [Detailed design: elastic pool](detailed-design.md#elastic-pool).

### Outbox

`runtime.outbox: { enabled, poll_interval_ms (5000), idle_ceiling_ms (30000), batch_size (100), max_destinations (1024) }` stores messages that cannot be delivered now (destination down or mailbox full) in the shared database and retries them with backoff, at least once. It needs `runtime.db`. See [Detailed design: node outbox](detailed-design.md#node-outbox).

### Background tasks

`runtime.tasks` defines queues. A task runs on a worker checked out from the pool named by `pool_name` (which must exist in `runtime.pools`).

```yaml
runtime:
  tasks:
    - { name: reports, pool_name: inference, max_concurrency: 4, durable: true, max_attempts: 3,
        visibility_timeout_seconds: 300, result_ttl_seconds: 3600 }
  task_quota: { max_queues: 8, max_pending: 10000 }
```

Tasks run at least once; `durable: true` keeps the queue in the shared database. See [Detailed design: background tasks](detailed-design.md#background-tasks).

### Secrets

`runtime.secrets` has exactly one source, `env: { prefix: PLEXSPACES_SECRET_ }` (variables `<prefix><TENANT>__<NAME>`) or `directory: { path: /etc/plexspaces/secrets }` (`<path>/<tenant>/<name>`), plus `grants: [{ tenant_id, names: [...] }]`. A tenant not listed reads nothing. See [Detailed design: built-in facets](detailed-design.md#built-in-facets).

### Workflow runner

When the node opens workflow storage (`runtime.workflow_provider`, else `runtime.db`) it starts one runner. It owns and heartbeats the executions started on the node and resumes executions of dead nodes. Every key is optional; `0` or missing means the default.

| Key | Default | Max | Meaning |
|---|---|---|---|
| `stale_threshold_seconds` | 300 | 86400 | An execution silent this long is stale. |
| `scan_interval_seconds` | threshold / 2 | 86400 | How often to scan for stale executions. |
| `heartbeat_interval_seconds` | threshold / 3, at most 30 | 3600 | Must be below the threshold (startup error otherwise). |
| `max_concurrent_runs` | 256 | 100000 | Executions started here running at once. |
| `max_concurrent_resumes` | 16 | 10000 | Takeovers running at once. |
| `drain_seconds` | 0 | 3600 | Let runs finish this long at shutdown. |
| `max_resume_attempts` | 5 | 1000 | After this many takeovers the execution is marked `FAILED`. |
| `resume_backoff_initial_seconds` | `stale_threshold_seconds` | 86400 | Wait after the first takeover; doubles each time. |
| `resume_backoff_max_seconds` | 3600 | 86400 | Longest wait between takeovers. |
| `max_map_concurrency`, `max_map_items`, `max_parallel_branches` | 64, 1000, 256 | 10000, 1000000, 10000 | Limits for map and parallel steps. |

Metrics: [Metrics](metrics.md#workflow-runner). A node with neither `workflow_provider` nor `db` has no runner.

---

## Databases and backends

The **shared database** (`runtime.db`, or `PLEXSPACES_DATABASE_URL`) holds journals, workflows, the outbox, blob metadata and more. SQLite is the default (single node). Use PostgreSQL when several nodes must share state:

```bash
PLEXSPACES_DATABASE_URL=postgres://user:pass@host:5432/plexspaces
```

The URL scheme (`sqlite://` or `postgres://`) picks the engine. Tables are created on start when `auto_migrate` is true.

**Locks, key-value, tuplespace and workflow storage choose their backend separately** with `*_provider` blocks (`provider_type`: `sqlite`, `postgres`, `redis` or `dynamodb`, plus a block of the same name). A Postgres shared database therefore does not move them by itself.

| Configuration | Shared DB | Locks | Key-value | Tuplespace |
|---|---|---|---|---|
| Image default (`release.yaml`, no providers) | `PLEXSPACES_DATABASE_URL`, else SQLite in `/app/data` | shared DB | shared DB | in memory |
| `config/release.yaml` (Compose) | `DATABASE_URL`, else SQLite | `LOCKS_BACKEND` (default `sqlite`) | `KEYVALUE_BACKEND` (`sqlite`) | `TUPLESPACE_BACKEND` (`sqlite`) |
| Kubernetes Deployment / StatefulSet | SQLite in `emptyDir` / Postgres | shared DB | shared DB | in memory |

If the shared database is a server database but a provider still names a SQLite file, the node logs a warning (cluster nodes) or an info note (single node), because SQLite files are not shared across nodes.

| Family | Options | Select with |
|---|---|---|
| Channels and mailbox | `in_memory` (default), `redis`, `kafka`, `nats`, `sqlite`, `postgres`, `sqs`, `udp`, `process_group` | `runtime.channel_provider`, `mailbox_provider` (unknown names fall back to `in_memory`) |
| Key-value | shared DB (default), in memory, Redis, DynamoDB | `runtime.keyvalue_provider` |
| Tuplespace | in memory, SQLite, Redis, PostgreSQL, DynamoDB | `runtime.tuplespace_provider` |
| Workflow | shared DB (default), SQLite, PostgreSQL, DynamoDB | `runtime.workflow_provider` |
| Blob | `local` (filesystem), `s3`, `embedded` (S3-compatible store the node starts) | `runtime.blob.backend` |

`PLEXSPACES_REDIS_URL` switches the channel provider to Redis (and locks, with the image default config). `UDP` channels group nodes by `PLEXSPACES_CLUSTER_NAME`. Use the same cluster name on every node of a cluster.

---

## Environment variables

Each overrides the matching release config key. Client-only variables (`PLEXSPACES_TOKEN` and friends) are in [CLI](cli.md#environment-variables).

| Variable | Meaning | Default |
|---|---|---|
| `PLEXSPACES_NODE_ID` | Node id (the `--node-id` flag wins) | `node-1` |
| `PLEXSPACES_LISTEN_ADDR` | Listen address | `0.0.0.0:8000` |
| `PLEXSPACES_GRPC_ADDRESS` | gRPC address advertised to peers | |
| `PLEXSPACES_CLUSTER_NAME` | Cluster label; same value on every node | `default` |
| `PLEXSPACES_RELEASE_CONFIG_PATH` | Used by the Docker entrypoint only; `plexspaces start` ignores it | |
| `PLEXSPACES_BASE_DIR` | Data directory | `~/plexspaces` |
| `PLEXSPACES_DATABASE_URL` | Shared database URL | `sqlite://${base_dir}/db/plexspaces.db` |
| `PLEXSPACES_WASM_APPS_DIR` | Auto-deploy directory | `${base_dir}/apps` |
| `PLEXSPACES_SAVE_WASM_APPS` | `1` saves API-deployed WASM to disk (testing only) | off |
| `PLEXSPACES_STATIC_DIRS` | `<mount>:<path>[:<mount>:<path>...]` static files | |
| `PLEXSPACES_DISABLE_AUTH` | `1`, `true` or `yes` turns authentication off (development only). It can only turn it off; `0` leaves the file's `disable_auth` as is. | off |
| `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND` | Allow auth off on a non-loopback address | off |
| `PLEXSPACES_JWT_PRIVATE_KEY_FILE` / `PLEXSPACES_JWT_PRIVATE_KEY` | ES256 key (file or inline PEM). Required when auth is on. | |
| `PLEXSPACES_MTLS_CA_CERT`, `_SERVER_CERT`, `_SERVER_KEY` | Certificates for node-to-node TLS | |
| `PLEXSPACES_MTLS_CERT_DIR` | Where development certificates are written | `/app/certs` |
| `PLEXSPACES_OIDC_CLIENT_ID`, `_CLIENT_SECRET`, `_DISCOVERY_URL`, `_REDIRECT_URI` | Browser login ([Security](security.md)) | |
| `PLEXSPACES_REDIS_URL`, `PLEXSPACES_POSTGRES_URL`, `PLEXSPACES_SQLITE_PATH` | Backend connections | |
| `PLEXSPACES_KV_*`, `PLEXSPACES_TUPLESPACE_BACKEND`, `PLEXSPACES_TUPLESPACE_POSTGRES_URL` | Key-value and tuplespace backends | |
| `PLEXSPACES_KAFKA_BROKERS`, `PLEXSPACES_SQS_*`, `PLEXSPACES_DYNAMODB_*`, `PLEXSPACES_DDB_*` | Kafka and AWS backends | |
| `BLOB_BACKEND`, `BLOB_BUCKET`, `BLOB_ENDPOINT`, `BLOB_REGION`, `BLOB_ACCESS_KEY_ID`, `BLOB_SECRET_ACCESS_KEY`, `BLOB_USE_SSL`, `BLOB_PREFIX` | Blob storage | |
| `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | AWS SDK settings (prefer IAM roles) | |
| `PLEXSPACES_WORKER_THREADS`, `PLEXSPACES_MAX_BLOCKING_THREADS` | Tokio sizing | CPU count, 512 |
| `PLEXSPACES_ASK_TIMEOUT_MS` | Default ask timeout | 30000 |
| `RUST_LOG` | Log filter | `warn` |

`PLEXSPACES_TCP_BACKLOG` is not read; use `runtime.grpc.tcp_backlog`. The `${NAME}` variables used by `config/release.yaml` (`DATABASE_URL`, `LOCKS_BACKEND` and so on) only exist for that file.

---

## Operations: health, metrics, logs

**Health.** The node serves the standard `grpc.health.v1` service with the names `startup`, `liveness`, `readiness` and the empty name (whole node). Probe `liveness` for restarts and `readiness` for traffic, so a database outage removes the pod from rotation without restarting it. There is no `/health` HTTP route.

```bash
grpc_health_probe -addr=localhost:8000 -service=readiness
curl -I http://localhost:8000/dashboard      # public page
```

```yaml
readinessProbe:
  exec: { command: ["grpc_health_probe", "-addr=:8000", "-service=readiness"] }
```

**Metrics.** `GET /metrics` returns Prometheus text. With auth on it needs a bearer token and returns only that tenant's series. Metric names and dashboards: [Metrics](metrics.md).

**Logs.** `RUST_LOG=info` or per crate, for example `warn,plexspaces_node=debug,plexspaces_actor=debug`. Docker: `docker logs -f plexspaces-node`. Kubernetes: `kubectl logs -f -l app=plexspaces`. `GET /api/v1/admin/tracing/status` and its `enable` and `disable` siblings control runtime tracing.

**Backup (SQLite).** Copy with `sqlite3 <db> ".backup <file>"` while the node runs. Postgres: use `pg_dump`.

---

## WASM applications: auto-deploy and persistence

How to upload an app is in [WASM deployment](wasm-deployment.md). This section covers apps that load from disk at start.

On start the node scans `wasm_apps_directory` (one folder per tenant, then per application):

```
{wasm_apps_directory}/
  acme/                       # tenant
    payment-handler/          # application id
      app.wasm                # required
      app-config.toml    # optional; records tenant_id
```

- Folder names use `[A-Za-z0-9._-]`, at most 128 bytes. Other entries and symlinked folders are skipped.
- A spec whose `tenant_id` differs from its tenant folder is rejected. The flat layout `apps/<app>/app.wasm` is not read.
- With `PLEXSPACES_SAVE_WASM_APPS=1`, apps deployed through the API are also saved here and come back after a restart. This is for testing; use a real deployment pipeline in production. Saving does not happen for apps that were auto-deployed.

```bash
docker run -d -p 8000:8000 -e PLEXSPACES_WASM_APPS_DIR=/app/data/apps \
  -v /host/apps:/app/data/apps:ro plexobject/plexspaces:latest
```

## AWS

PlexSpaces can run on DynamoDB, SQS and S3. Tables, queues and buckets are created on first use. `AWS_REGION` only supplies a region; the backend is chosen by `provider_type` (or `runtime.blob.backend`), so setting it alone switches nothing.

```yaml
runtime:
  keyvalue_provider:   { provider_type: dynamodb, dynamodb: { region: us-east-1, table_prefix: "plexspaces-" } }
  tuplespace_provider: { provider_type: dynamodb, dynamodb: { region: us-east-1 } }
  locks_provider:      { provider_type: dynamodb, dynamodb: { region: us-east-1 } }
  channel_provider: sqs
  blob: { backend: s3, bucket: my-plexspaces-blobs, region: us-east-1 }
```

- Use an IAM role, not static keys. Needed rights: DynamoDB (`CreateTable`, `DescribeTable`, item and batch operations, `Query`, `Scan`), SQS (queue create, send, receive, delete) and S3 (bucket create, object get, put, delete, list).
- DynamoDB providers need a node built with `--features ddb-backend` (root package) or `-p plexspaces-node --features ddb-backend`.
- `workflow_provider: dynamodb` refuses static credentials and an empty region, and creates `<table_prefix>-definitions`, `-executions` and more. Workflow tables have no migration: after pulling a change to the workflow schema (the runner's takeover bookkeeping added columns to the execution rows), delete the definitions and executions tables and let the node recreate them. For SQL, recreate the workflow database. See the [workflow crate README](../crates/workflow/README.md#database-support).
- Local testing: `docker-compose -f docker-compose.aws-local.yml up -d` (DynamoDB Local on 8000, LocalStack on 4566; see `docker-compose.aws-local.README.md`) or `make docker-compose-aws-local-up`. Endpoints can be overridden with `PLEXSPACES_DDB_ENDPOINT_URL` and `PLEXSPACES_SQS_ENDPOINT_URL`.
- Managed clusters (EKS, GKE, AKS) use the same Kubernetes manifests with a registry image, a cloud database and IAM or workload identity.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| Port already in use | `lsof -i :8000`, then stop the other process. |
| Refuses to start: auth disabled on a public address | Listen on `127.0.0.1`, or set `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1` (development only). |
| Refuses to start: no ES256 key | Set `PLEXSPACES_JWT_PRIVATE_KEY_FILE` or `PLEXSPACES_JWT_PRIVATE_KEY`. With cluster seed nodes a missing key file is not generated; share one key. |
| Auth on with seed nodes refuses to start | The node token needs TLS. Set the `PLEXSPACES_MTLS_*` variables, or for local tests `allow_insecure_node_transport: true` (as in `release-auth.yaml`). |
| "unknown field" at start | A release config key is misspelled or does not exist. The message names it. |
| Peers do not form a cluster | Check `cluster_seed_nodes`, firewalls, and that every node uses the same `PLEXSPACES_CLUSTER_NAME` and the same JWT key. |
| Pod killed during shutdown | Raise `terminationGracePeriodSeconds` above `shutdown.global_timeout_seconds`. |
| Postgres set but data is local | Locks, key-value and tuplespace follow their own `*_provider` ([backends](#databases-and-backends)). |
| Deploy fails or the file is too large | See [WASM deployment](wasm-deployment.md). The CLI sends up to 100 MB; the HTTP zip limit is 200 MB. |
| More detail | `RUST_LOG=debug`, then check the node log. |

Next: [CLI](cli.md), [Security](security.md), [Metrics](metrics.md), [Architecture](architecture.md).
