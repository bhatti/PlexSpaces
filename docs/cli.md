# CLI Reference

The `plexspaces` CLI starts nodes, deploys and manages applications, queries node status, controls node connectivity, and generates configuration and credentials. It talks to a node over gRPC (and HTTP for large uploads); the node address is `host:port`, with gRPC and HTTP sharing a single port.

The set of subcommands below is exactly what `plexspaces --help` prints (source: `crates/cli/src/main.rs`). There are no global flags beyond `--help`.

## Installation

```bash
# Install from source
cargo install --path crates/cli

# Or use the binary directly
cargo run --bin plexspaces -- --help
```

## Commands

| Command | Purpose |
|---------|---------|
| `start` | Start a node |
| `deploy` | Deploy a WASM application |
| `invoke` | Send a message to an actor |
| `list` | List deployed applications |
| `undeploy` | Gracefully stop an application |
| `status` | Node health |
| `node connect` / `disconnect` / `list` | Node-to-node connectivity |
| `vm start` / `stop` / `list` / `status` | Firecracker VM lifecycle (`firecracker` feature only) |
| `generate-mtls` | Generate mTLS certificates |
| `generate-release-config` | Write a default release configuration |
| `jwt-create` | Create a signed JWT for API authentication |

### Start Node

```bash
# Start with defaults
plexspaces start

# Start with custom node ID and address
plexspaces start --node-id node1 --listen-addr 0.0.0.0:8000

# Start with a release configuration file (any file name or path)
plexspaces start \
  --node-id node1 \
  --listen-addr 0.0.0.0:8000 \
  --release-config release.yaml
```

Options:

- `--node-id`: Node ID (default: `node-1`)
- `--listen-addr`: Listen address for the gRPC and HTTP server (default: `0.0.0.0:8000`)
- `--release-config <FILE>`: Release config file (YAML). Without it, the node reads `PLEXSPACES_RELEASE_CONFIG_PATH`, then `release.yaml` in the current directory, and otherwise creates a default configuration.

Logging uses `RUST_LOG` (default level `warn`), for example `RUST_LOG=info plexspaces start`.

Stopping: SIGTERM and SIGINT (Ctrl+C) start a graceful shutdown bounded by the release's `shutdown:` block (defaults: 30 s overall, 25 s to stop the applications, 10 s to drain in-flight requests; zero or unset means the default, grace and drain must not exceed the overall bound, maximum 3600). Applications that do not stop within their share of the grace period are abandoned and listed by name in the log. See [Installation: Shutdown limits](installation.md#shutdown-limits-shutdown).

Exit status: on SIGTERM or SIGINT `plexspaces start` calls the node's shutdown itself (the same single-flight `Node::shutdown` the node's own handlers run, so the call joins a sequence already started and never runs a second one), then keeps waiting for the node, at most the global bound plus 2 s from the signal. It exits **0** when the node reported a clean shutdown and **1** when the shutdown failed or hit the global bound (an application could not be stopped, the sequence was cut off), when the node failed or was still running at that limit, and on a fatal startup error. A signal sent while the node is still starting (before it has installed its own handlers) is handled the same way: the process stops the node and exits 0 when the shutdown is clean. Readiness: the "Node started successfully" line is logged when `Node::wait_ready()` resolves, i.e. when every listener is bound and the node serves; it replaces a fixed 200 ms pause that guessed (and printed "started" for a node that had failed). The wait runs next to the node task and the stop signals, never in front of them: a node that fails to start ends the process with exit 1 at once, and a signal before the node is ready is still answered by the one single-flight `Node::shutdown` call. Design decision: the signal is set by the node (a `watch` channel, see [Detailed Design: Node readiness](detailed-design.md#node-readiness)), not inferred by the CLI by polling the port or the health probe. A shutdown requested while the node is still starting cancels the startup at its next `.await`: `Node::start` returns without ever serving once the shutdown is over, so the process exits 0 instead of the node initializing until it serves and then stopping. The one step running at that moment finishes first, and a background task it spawns can start just after the shutdown stopped that kind of task; the process exit removes it.

```yaml
# release.yaml: give slow applications more time
shutdown:
  global_timeout_seconds: 60
  grace_period_seconds: 50
  grpc_drain_timeout_seconds: 10
```

### Application deployment

Application commands use the gRPC `ApplicationService`, and `deploy` the `ApplicationDeployService` (see `proto/plexspaces/v1/application/application.proto`); large uploads use the HTTP deploy endpoint on the same port. When the node has authentication enabled, set `PLEXSPACES_TOKEN` (see [Client environment variables](#client-environment-variables)).

#### Deploy application

```bash
plexspaces deploy \
  --node localhost:8000 \
  --app-id my-app-id \
  --version 1.0.0 \
  --wasm app.wasm \
  --config app-config.toml
```

Options:

- `--node`: Node address (default: `localhost:8000`)
- `-i, --app-id`: Application ID (required); also the application's namespace
- `-v, --version`: Application version. With neither this flag nor a `version` in the config file the version is `1.0.0`; the file's version is used when only it is present; when both are given and differ the command fails naming both values
- `-w, --wasm` (alias `--wasm-module`): WASM file path
- `-c, --config`: Application config in `app-config.toml` format ([keys](wasm-deployment.md#app-configtoml-keys)). Strict: an unknown key, an invalid value or a `tenant_id` key is an error. The file is validated **locally**, with the same parser the node uses (`load_app_spec_file`, files up to 1 MiB), before the WASM file is read and before any connection is opened; the full spec is sent in the request. The tenant is never sent by the CLI: it comes from the token (`PLEXSPACES_TOKEN`). Without `--config` the CLI sends the default spec the server would build itself (one permanent `worker` child named after the application)

`deploy` has no `--release-config` option: a node release config is given to `plexspaces start --release-config`, and `ApplicationSpec` settings belong in `--config`. `enabled`, `auto_start`, `type` and `metadata` are release-config settings, not keys of `--config`.

How the request is sent depends on the size of the module plus the encoded spec:

- **Encoded request up to 5 MiB (the gRPC message limit)**: gRPC `DeployApplication`. The CLI builds the request first and compares its exact encoded length (module, spec and ids, plus the 5-byte gRPC frame header) with the limit; the size of the config file plays no part, because the spec the server receives can be much larger than the file (defaults added, numbers in `args` sent as text). All application commands (`deploy`, `undeploy`, `list`, and the `--app` deploy of `vm start`) use the same 5 MiB message limits as the server.
- **Over 5MB, up to 100MB**: HTTP multipart upload to `POST /api/v1/applications/deploy`. The CLI builds the app zip in memory (`app.wasm` plus the `--config` file as `app-config.toml`), sends it as the single `app_file` field together with `application_id` and `version`, and presents `PLEXSPACES_TOKEN` as `Authorization: Bearer <token>`. The node accepts a zip of up to 200MB; the zip is deflate-compressed.
- **Over 100MB**: rejected; shrink the module first (for example with `wasm-opt -Oz`).

The upload follows the same transport rules as the gRPC calls: the token is never sent in plaintext to a non-loopback node unless `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN=true`, an `https://` node address needs `PLEXSPACES_TLS_CA`, and redirects are not followed so the token cannot be forwarded to another host. A `401` reply is reported with a reminder to set `PLEXSPACES_TOKEN`.

```bash
# A large module to a TLS node with authentication enabled
export PLEXSPACES_TOKEN=<api token>
export PLEXSPACES_TLS_CA=./certs/ca.pem
plexspaces deploy --node https://node1.example.com:8000 \
  --app-id big-app --wasm big-app.wasm --config app-config.toml
```

`--config` (a supervisor tree, `seed_nodes`, `[[required_service_links]]`, and so on) must be in `app-config.toml` format and is carried on both routes: in the request on gRPC, as `app-config.toml` in the zip on HTTP. The CLI does not add a `static/` directory to the zip.

See [WASM Deployment](wasm-deployment.md) for the HTTP form fields, the default application spec, and the app zip layout.

#### List applications

```bash
plexspaces list --node localhost:8000
plexspaces list --node localhost:8000 --json
```

`--json` prints a single JSON object shaped like `ListApplicationsResponse` (snake_case, for scripts and tooling; `status` is the enum name, such as `APPLICATION_STATUS_RUNNING`).

#### Undeploy application

Gracefully stops an application.

```bash
plexspaces undeploy --node localhost:8000 --app-id my-app-id
```

### Invoke an actor

```bash
plexspaces invoke \
  --node localhost:8000 \
  --actor my-actor \
  --payload '{"msg_type": "increment", "amount": 5}'
```

`invoke` sends the payload as a fire-and-forget (`SendMessage`) request and prints a confirmation; it does not wait for or print a reply. For request-reply calls use the HTTP `/ask` route (`POST /api/v1/actors/{namespace}/{actor_type}/ask`) or an SDK client.

### Node status

```bash
plexspaces status --node localhost:8000
```

Prints the node's overall health status and the number of health checks.

### Node connectivity

```bash
# Connect the node at --node to remote nodes of the same cluster
plexspaces node connect --node localhost:8000 \
  --addresses node2:8000,192.168.1.10:8000 \
  --cluster my-cluster --timeout-secs 5

# List connected nodes (optionally by cluster, with health)
plexspaces node list --node localhost:8000 --include-health

# Disconnect by node ID (see `node list` for IDs)
plexspaces node disconnect --node localhost:8000 --node-ids node2,node3 --notify-remote
```

- `node connect`: `--node` (default `localhost:8000`), `-a, --addresses` (comma-separated), `--cluster` (optional cluster name), `--timeout-secs` (per attempt, default 5).
- `node disconnect`: `--node`, `-i, --node-ids` (comma-separated), `--notify-remote`.
- `node list`: `--node`, `--cluster` (filter), `--include-health`.

**Authentication.** `ConnectNodes`, `DisconnectNodes` and `ListConnectedNodes` are system-only calls on the gRPC API: a node with authentication on refuses them for every user token, an administrator's included (`PERMISSION_DENIED`); only another node, with its node token, may call them. These three commands therefore work against a node started with authentication off (development, tests). Cluster membership of an authenticated node comes from `cluster_seed_nodes` and its own connection management.

There is no command to stop a node; stop the `plexspaces start` process.

### Firecracker VM Management

The `plexspaces vm` command group controls the lifecycle of Firecracker microVMs on this host. It is only compiled when the CLI is built with the `firecracker` cargo feature (`plexspaces-cli/firecracker`, not a default feature; the node's `firecracker` feature is opt-in too) and needs a Linux host with KVM, a Firecracker binary (`/usr/bin/firecracker`), a kernel image, and a root filesystem. There is no in-VM PlexSpaces runtime yet, so a started VM does not run the framework by itself; see the Firecracker integration design (archived, not published) for the intended application-per-VM model and its status.

The commands find VMs through the node-private **runtime directory**: `PLEXSPACES_FIRECRACKER_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/plexspaces/firecracker`, else `~/.plexspaces/run/firecracker` (mode 0700; never `/tmp`). Run `start` and `stop` as the same user.

#### Start VM

```bash
# Create and boot a VM (--kernel and --rootfs override the config file)
plexspaces vm start --id vm-001 --kernel /path/to/vmlinux --rootfs /path/to/rootfs.ext4

# Start a VM with settings from a JSON or YAML file
plexspaces vm start --id vm-001 --config vm.yaml

# Start a VM and deploy nothing (the default; --empty only rejects --app)
plexspaces vm start --id vm-001 --empty

# Boot the VM, then deploy a WASM file to the PlexSpaces node at --node
# (the application runs on that node, not inside the VM; --node is required with --app)
plexspaces vm start --id vm-001 --app app.wasm --node localhost:8000
```

`vm start` runs **in the foreground**: it starts Firecracker, boots the guest, and then waits. Ctrl-C (or SIGTERM) shuts the guest down (Ctrl+Alt+Del, then a kill after a bounded wait) and removes its socket and TAP devices; the command also ends if the guest powers off. The Firecracker process belongs to the CLI process, so it never outlives it; to keep a VM up, run `vm start` under `systemd`, `tmux` or a container. Failing to boot stops the VM and returns the error.

The VM ID may contain letters, digits, `-` and `_` (at most 64 characters). `--config` takes a JSON file, or YAML for `.yaml`/`.yml`, with `vcpu_count` (1-32), `mem_size_mib` (128-32768), `kernel_image_path`, `boot_args`, `rootfs` and `network_interfaces` (an empty `host_dev_name` makes the VM create and delete its own TAP device); missing settings take defaults and unknown ones are an error. `vm_id` always comes from `--id` and `socket_path` is always chosen by the CLI. `--empty` and `--app` are mutually exclusive.

#### List VMs

```bash
plexspaces vm list
```

#### VM Status

```bash
plexspaces vm status --id vm-001
```

#### Stop VM

Stops a VM started by another `vm start` process: sends Ctrl+Alt+Del, waits up to 10 seconds for the Firecracker process to exit, and otherwise kills it by the pid recorded in the runtime directory (and waits up to 10 more seconds). The foreground `vm start` process sees the exit and finishes.

```bash
plexspaces vm stop --id vm-001
```

### Security Operations

#### Generate mTLS Certificates

Generate CA and server certificates for mTLS node-to-node authentication:

```bash
# Generate certificates with defaults (saves to ./certs)
plexspaces generate-mtls

# Generate with custom output directory and names
plexspaces generate-mtls \
  --output /path/to/certs \
  --ca-common-name "My Company CA" \
  --server-common-name "my-node.example.com" \
  --validity-days 365
```

Options:

- `-o, --output`: Output directory (default: `./certs`)
- `--ca-common-name`: CA common name (default: `PlexSpaces CA`)
- `--server-common-name`: Server common name (default: `PlexSpaces Server`)
- `--validity-days`: Server certificate validity in days (default: 90)

This generates:

- `ca.crt` - CA certificate (valid 1 year, or as long as the server certificate when that is longer)
- `ca.key` - CA private key (mode 0600)
- `server.crt` - Server certificate (signed by the CA); its names are `plexspaces.local`, `localhost` and the server common name when that is a host name (no spaces). Nodes verify each other as `plexspaces.local`.
- `server.key` - Server private key (mode 0600)

The files are written by the framework's `CertificateGenerator` (the same code the node uses to generate development certificates); a run replaces all four files together.

To use them, set the mTLS variables (see [Environment Variables](#environment-variables)) or configure the paths in the release config:

```bash
export PLEXSPACES_MTLS_CA_CERT="./certs/ca.crt"
export PLEXSPACES_MTLS_SERVER_CERT="./certs/server.crt"
export PLEXSPACES_MTLS_SERVER_KEY="./certs/server.key"
```

#### Generate Default Release Configuration

```bash
# Generate with defaults (saves to release.yaml)
plexspaces generate-release-config

# Generate with custom values
plexspaces generate-release-config \
  --output my-release.yaml \
  --release-name "production-cluster" \
  --release-version "2.0.0" \
  --node-id "prod-node-1" \
  --listen-addr "0.0.0.0:8000"
```

Options:

- `-o, --output`: Output file (default: `release.yaml`)
- `--release-name`: Release name (default: `plexspaces-cluster`)
- `--release-version`: Release version (default: `1.0.0`)
- `--node-id`: Node ID (default: `node-1`)
- `--listen-addr`: Listen address (default: `0.0.0.0:8000`)

The generated file includes the node configuration (ID, listen address, clustering), runtime configuration (gRPC, health checks), security configuration (JWT, mTLS with auto-generation enabled) and a shutdown section. Review it against the maintained `release.yaml` and `release-auth.yaml` at the repository root before using it.

```bash
plexspaces generate-release-config
vim release.yaml
plexspaces start --node-id node1 --release-config release.yaml
```

#### Create a JWT

Creates a signed ES256 JWT for API and CLI authentication and prints it:

```bash
plexspaces jwt-create \
  --tenant-id my-tenant \
  --sub alice \
  --roles admin,user \
  --groups team-a,team-b \
  --namespaces staging,prod \
  --is-admin \
  --exp-hours 24 \
  --private-key-file certs/jwt-es256.pem

# Use it with the CLI and curl
export PLEXSPACES_TOKEN="<printed token>"
```

Options:

- `--tenant-id` (required): Tenant ID the token is scoped to
- `--sub`: Subject / user ID (default: `cli-user`)
- `--roles`: Comma-separated roles
- `--groups`: Comma-separated groups
- `--namespaces`: Comma-separated namespaces of the tenant the token may reach, or `"*"` for all of them (the `namespaces` claim, see [Security](security.md#jwt-claims-http-and-grpc)). Without it the token reaches no namespace and the command prints a hint on stderr. Invalid entries (empty, characters outside `[A-Za-z0-9._-]`, more than 64) are refused
- `--is-admin`: Set the `is_admin` claim
- `--exp-hours`: Validity in hours (default: 24)
- `--private-key-file`: ES256 private key PEM; defaults to `PLEXSPACES_JWT_PRIVATE_KEY_FILE` (or the inline `PLEXSPACES_JWT_PRIVATE_KEY`), using the same precedence as the node ([Key Management](security.md#key-management))

The key must be the one the node verifies with (see [Security](security.md)). The file must already exist: unlike a node, `jwt-create` never generates a missing key file, so a mistyped path fails with "does not exist" instead of producing a token no node accepts.

## Configuration

### Client environment variables

The commands that call a node (`deploy`, `invoke`, `list`, `undeploy`, `status`, `node ...`) read:

- `PLEXSPACES_TOKEN`: User token (API token or session JWT) sent as `Authorization: Bearer <token>` on every gRPC and HTTP request. Required against a node with authentication enabled; without it such calls fail with `UNAUTHENTICATED`.
- `PLEXSPACES_TLS_CA`: PEM file with the CA that signed the node's certificate. Required to dial an `https://` node address (system roots are not consulted).
- `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN`: Set to `true` to let the CLI send the token to a non-loopback node over plaintext HTTP/2. Anyone on the network path can read such a token; prefer TLS. By default the token is only sent in plaintext to `localhost` and loopback addresses.

Node addresses may be given as `host:port`, `http://host:port` or `https://host:port`.

### Environment Variables

These apply to the node (`start`) and to commands noted below. The full table, with defaults, is in [Installation](installation.md#environment-variables).

- `PLEXSPACES_NODE_ID`: Node ID override for nodes started without the CLI flag (embedded nodes, release-config loading). `plexspaces start` always passes its `--node-id` value (default `node-1`) explicitly into config initialization, which wins over this variable, and the process never writes the variable back; only the Firecracker image entrypoints forward the variable as `--node-id`
- `PLEXSPACES_LISTEN_ADDR`: Listen address override
- `PLEXSPACES_RELEASE_CONFIG_PATH`: Release config file the node loads when `--release-config` is not given
- `PLEXSPACES_CLUSTER_NAME`: Overrides release `node.cluster_name` (multinode: use the same value on every node for registry and `from_registry` placement)
- `PLEXSPACES_JWT_PRIVATE_KEY_FILE`: Path to the ES256 PEM private key (required when authentication is enabled, unless `PLEXSPACES_JWT_PRIVATE_KEY` holds the PEM inline); also the default for `jwt-create --private-key-file`. HS256 secrets are not supported
- `PLEXSPACES_MTLS_CA_CERT`: Path to the CA certificate for outbound node-to-node TLS
- `PLEXSPACES_MTLS_SERVER_CERT`: Path to the certificate presented to peers
- `PLEXSPACES_MTLS_SERVER_KEY`: Path to its private key
- `PLEXSPACES_MTLS_CERT_DIR`: Directory `mtls.auto_generate_certs` writes development certificates to (default: `/app/certs`)
- `PLEXSPACES_DISABLE_AUTH`: Disable auth validation (testing only, never in production)
- `PLEXSPACES_WORKER_THREADS`, `PLEXSPACES_MAX_BLOCKING_THREADS`: Tokio runtime sizing for the CLI process (defaults: CPU count and 512; a value that is not a positive number is ignored)
- `RUST_LOG`: Log level and filters (`debug`, `info`, `warn`, `error`); the CLI has no `--verbose` or `--quiet` flag

## Examples

### Start a node and deploy an application

```bash
# Start a node (authentication disabled in release.yaml)
plexspaces start --node-id node1 --listen-addr 0.0.0.0:8000 --release-config release.yaml

# In another shell: deploy a WASM module
plexspaces deploy --node localhost:8000 \
  --app-id my-app --wasm my_app.wasm --config app-config.toml

# Check it
plexspaces list --node localhost:8000
plexspaces status --node localhost:8000

# Remove it
plexspaces undeploy --node localhost:8000 --app-id my-app
```

### Against a node with authentication

```bash
export PLEXSPACES_TOKEN="$(plexspaces jwt-create --tenant-id my-tenant --is-admin \
  --private-key-file certs/jwt-es256.pem)"
plexspaces list --node localhost:8000
```

`jwt-create` writes only the token to stdout (its informational messages go to stderr), so it can be captured with `$(...)`.

**Namespace-restricted tokens.** The actor command (`plexspaces invoke`) sends its `SendMessage` request with an empty `namespace` and does not send an `x-namespace` header. `ActorService` and the process-group service refuse an empty namespace unless the token grants `*` or has the admin flag, so a token restricted to named namespaces is refused with `PermissionDenied`. Use a token with the `*` grant (or an admin token) for CLI actor calls, or call the HTTP/gRPC API with an `x-namespace` header; see [Security: Namespace authorization](security.md#namespace-authorization).

## See Also

- [Getting Started](getting-started.md): Quick start guide
- [Installation](installation.md): Installation instructions
- [WASM Deployment](wasm-deployment.md): Deploy forms, app zip layout, default application spec
- [Architecture](architecture.md): System design
