# CLI - Command-Line Interface for PlexSpaces

**Purpose**: CLI tool for PlexSpaces framework management, providing commands for node management, actor operations, application deployment, and system administration.

## Overview

The PlexSpaces CLI provides a unified command-line interface for managing PlexSpaces nodes, actors, applications, and system resources.

## Authentication

A node with authentication enabled requires a user token on every RPC. Export it before running a command:

```bash
export PLEXSPACES_TOKEN="<API token or session JWT>"
plexspaces list --node localhost:8000
```

The CLI dials `host:port` and `http://` addresses in plaintext and `https://` addresses over TLS. For `https://` set `PLEXSPACES_TLS_CA` to the PEM file of the CA that signed the node's certificate (system roots are not consulted; without the variable an `https://` address is refused). To protect the token, the CLI refuses to send it in plaintext to any host other than `localhost` or a loopback IP; set `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN=true` only if you accept that anyone on the network path can read and replay it. Connecting gives up after 10 seconds.

```bash
export PLEXSPACES_TLS_CA=/certs/ca.crt
plexspaces status --node https://node1.example.com:8000
```

`plexspaces jwt-create --namespaces a,b` (or `"*"`) puts the namespaces the token may reach in its `namespaces` claim; without it the token reaches no namespace. See [CLI reference](../../docs/cli.md#create-a-jwt).

Without a token such a node answers `UNAUTHENTICATED` ("missing bearer token"). Node-administration commands that change cluster membership or shut a node down (`ConnectNodes`, `Shutdown`, ...) are system-only on the gRPC API and are refused for user tokens, so `plexspaces node connect|disconnect|list` work only against a node with authentication off; see [Security](../../docs/security.md).

## Commands

The full reference, with every option, is [docs/cli.md](../../docs/cli.md).

### Node Management

```bash
# Start a node (stop it by stopping the process)
plexspaces start --node-id node1 --listen-addr 0.0.0.0:8000

# Node status, and connectivity between nodes of a cluster
plexspaces status --node localhost:8000
plexspaces node list --node localhost:8000 --include-health
plexspaces node connect --node localhost:8000 --addresses node2:8000
```

### Actor Operations

```bash
# Send a fire-and-forget message to an actor
plexspaces invoke --node localhost:8000 --actor counter --payload '{"msg_type": "increment"}'
```

### Application Deployment

`--config app-config.toml` is parsed locally with the node crate's strict `load_app_spec_file` before anything else happens (an unknown key, a `tenant_id` key or an unreadable file fails at once, naming the path), and the full `ApplicationSpec` travels in the request; the tenant always comes from the token. `--version` and the file's `version` must agree when both are given. Without `--config` the node's default spec is deployed. A deploy whose exact encoded request (module and spec, measured with `prost`) fits one 5 MiB gRPC message goes over gRPC, carrying `--config` in the request; a larger one (module up to 100MB) is uploaded over HTTP as the zip the node's deploy route reads (`app.wasm` plus the `--config` file as `app-config.toml`, in the multipart field `app_file`), with the same token and TLS rules as the gRPC calls. `deploy` has no `--release-config`; node release configs belong to `plexspaces start --release-config`.

```bash
# Deploy a WASM application
plexspaces deploy --node localhost:8000 --app-id my-app --wasm app.wasm

# A large module with an application config, to a TLS node
PLEXSPACES_TOKEN=... PLEXSPACES_TLS_CA=./certs/ca.pem \
  plexspaces deploy --node https://node1.example.com:8000 \
  --app-id big-app --wasm big-app.wasm --config app-config.toml

# List applications (gRPC ListApplications; JSON for scripts)
plexspaces list --node localhost:8000 --json

# Stop an application
plexspaces undeploy --node localhost:8000 --app-id my-app
```

### Firecracker VM Management

Built only with the `firecracker` cargo feature (`cargo build -p plexspaces-cli --features firecracker`); needs a Linux host with KVM and a Firecracker binary. `vm start` runs in the foreground and stops the VM on Ctrl-C; `--app` deploys a WASM file to the node given by `--node` (it runs on that node, not inside the VM). See [docs/cli.md](../../docs/cli.md#firecracker-vm-management) and the [Firecracker crate](../firecracker/README.md).

```bash
# Start a VM (blocks; Ctrl-C stops it)
plexspaces vm start --id vm-001 --kernel /var/lib/firecracker/vmlinux --rootfs /var/lib/firecracker/rootfs.ext4

# From another shell
plexspaces vm list
plexspaces vm status --id vm-001
plexspaces vm stop --id vm-001
```

## Dependencies

This crate depends on:
- `plexspaces-proto`: Protocol buffer definitions
- `plexspaces-firecracker`: Firecracker VM management (optional, `firecracker` feature)
- `tonic`, `reqwest`: gRPC client and HTTP client on the workspace rustls backend (large uploads)
- `prost`: exact encoded size of the deploy request (route choice)
- `zip`: builds the app zip for HTTP uploads
- `clap`: Command-line argument parsing
- `tokio`: Async runtime

## Dependents

This crate is a standalone binary used by:
- Developers: For managing PlexSpaces deployments
- Operators: For system administration
- CI/CD: For automated deployments

## Runtime Tuning Environment Variables

Set these before starting the node to override Tokio thread pool defaults:

| Variable | Default | Description |
|----------|---------|-------------|
| `PLEXSPACES_WORKER_THREADS` | `num_cpus` | Number of Tokio async worker threads |
| `PLEXSPACES_MAX_BLOCKING_THREADS` | `512` | `spawn_blocking` thread pool size |

```bash
PLEXSPACES_WORKER_THREADS=8 PLEXSPACES_MAX_BLOCKING_THREADS=64 plexspaces start
```

Unset or non-numeric values are silently ignored (Tokio defaults apply).

## References

- Implementation: `crates/cli/src/`
- Binary: `plexspaces` (installed via `cargo install`)
- [Architecture — Performance Tuning](../../docs/architecture.md#performance-tuning)
