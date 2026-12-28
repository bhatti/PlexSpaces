# CLI Reference

`plexspaces` is one binary that starts nodes, deploys applications, checks a node, and makes certificates, release configs and login tokens.
It talks to a node over gRPC (large uploads go over HTTP). gRPC and HTTP share one port, and a node address is `host:port`.
This page matches the clap definitions in `crates/cli/src/main.rs`; `plexspaces --help` prints the same list.

## Contents

1. [Install](#install)
2. [Commands at a glance](#commands-at-a-glance)
3. [Talking to a node: token and TLS](#talking-to-a-node-token-and-tls)
4. [start](#start)
5. [Application commands](#application-commands)
6. [invoke and status](#invoke-and-status)
7. [node connect, disconnect, list](#node-connect-disconnect-list)
8. [generate-release-config, generate-mtls, jwt-create](#generate-release-config-generate-mtls-jwt-create)
9. [token create, list, revoke](#token-create-list-revoke)
10. [Firecracker VM management](#firecracker-vm-management)
11. [Environment variables](#environment-variables)
12. [Recipes](#recipes)

Related: [Quick start server](quick-start-server.md), [Installation](installation.md), [WASM deployment](wasm-deployment.md), [Security](security.md).

---

## Install

```bash
make build-cli                    # writes target/debug/plexspaces
cargo install --path crates/cli   # or install it on your PATH
```

The `vm` commands exist only when the CLI is built with `--features firecracker` (see [Firecracker VM management](#firecracker-vm-management)). The only global flag is `--help`.

## Commands at a glance

| Command | What it does | Needs a running node? |
|---|---|---|
| `start` | Run a node in the foreground | No (it is the node) |
| `deploy` | Upload a WASM application | Yes |
| `list` | List deployed applications | Yes |
| `undeploy` | Gracefully stop an application | Yes |
| `invoke` | Send a fire-and-forget message to an actor | Yes |
| `status` | Print the node's overall health | Yes |
| `node connect` / `disconnect` / `list` | Manage links to other nodes | Yes (auth must be off, see below) |
| `generate-release-config` | Write a default release YAML | No |
| `generate-mtls` | Write a CA and a server certificate | No |
| `jwt-create` | Sign a login token with the node's ES256 key | No |
| `token create` / `list` / `revoke` | Mint, list and revoke a user's API tokens | Yes |
| `vm start` / `stop` / `list` / `status` | Firecracker VM lifecycle (feature `firecracker`) | No |

There is no command to stop a node. Stop the `plexspaces start` process.

## Talking to a node: token and TLS

Every command that calls a node (`deploy`, `list`, `undeploy`, `invoke`, `status`, `node ...`) uses the same connection rules.

| Rule | Detail |
|---|---|
| Token | If `PLEXSPACES_TOKEN` is set it is sent as `Authorization: Bearer <token>`. A node with authentication on needs it, or the call fails with `UNAUTHENTICATED`. |
| Plaintext | A token is sent over `http://` only to `localhost` or a loopback address. For any other host the CLI refuses, unless `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN=true`. |
| TLS | An `https://` address needs `PLEXSPACES_TLS_CA`, a PEM file of the CA that signed the node certificate. System roots are not used. |
| Redirects | HTTP redirects are not followed, so a token cannot be forwarded to another host. |
| Address forms | `host:port`, `http://host:port` or `https://host:port`. |

Get a token with [`jwt-create`](#generate-release-config-generate-mtls-jwt-create).

---

## start

Runs a node in the foreground.

```bash
plexspaces start [--node-id <ID>] [--listen-addr <ADDR>] [--release-config <FILE>]
```

| Flag | Default | Meaning |
|---|---|---|
| `--node-id` | `node-1` | Unique node name. It beats `node.id` in the release file and `PLEXSPACES_NODE_ID`. |
| `--listen-addr` | `0.0.0.0:8000` | One address for gRPC and HTTP. |
| `--release-config` | none | Release YAML ([keys](installation.md#release-config)). Without it the CLI builds a built-in default config. |

Good to know:
- `plexspaces start` never reads `PLEXSPACES_RELEASE_CONFIG_PATH` or a `release.yaml` in the current directory. Pass `--release-config`. (The Docker image does this for you, see [Installation](installation.md#docker).)
- The built-in default has authentication on, so it needs an ES256 key (`PLEXSPACES_JWT_PRIVATE_KEY_FILE`). For local work set `PLEXSPACES_DISABLE_AUTH=1` and listen on loopback, or use the repo's `release.yaml`.
- Logging uses `RUST_LOG` (default `warn`). There is no `--verbose` flag.
- SIGTERM or SIGINT (Ctrl+C) start a graceful shutdown limited by the release `shutdown:` block ([limits](installation.md#shutdown-limits-shutdown)). Exit code is `0` after a clean shutdown and `1` if shutdown failed or timed out, or if startup failed.

```bash
PLEXSPACES_DISABLE_AUTH=1 plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000
```

## Application commands

### Deploy application

```bash
plexspaces deploy --app-id my-app --wasm app.wasm --config app-config.toml
```

| Flag | Default | Meaning |
|---|---|---|
| `--node` | `localhost:8000` | Node address. |
| `-i`, `--app-id` | required | Application id. It is also the application's namespace. |
| `-v`, `--version` | `1.0.0` | Version. If both this flag and the config file give one, they must match. |
| `-w`, `--wasm` | none | WASM file. `--wasm-module` is an alias. |
| `-c`, `--config` | none | `app-config.toml` ([keys](wasm-deployment.md#app-configtoml-keys)). |

- `--config` is checked locally before anything is sent. An unknown key or a `tenant_id` key is an error. The tenant always comes from the token.
- Without `--config` the node builds a default spec: one permanent `worker` child named after the application.
- Size decides the route. Up to 5 MiB goes over gRPC. Above that, up to 100 MB, the CLI zips the module and config and uploads them over HTTP to `POST /api/v1/applications/deploy`. Above 100 MB it refuses; shrink the module with `wasm-opt -Oz`.
- There is no `--release-config` here. Node settings belong to `start`.

### List applications

```bash
plexspaces list [--node <ADDR>] [--json]
```

`--json` prints one JSON object shaped like `ListApplicationsResponse` (snake_case, `status` as an enum name such as `APPLICATION_STATUS_RUNNING`).

### Undeploy application

```bash
plexspaces undeploy [--node <ADDR>] --app-id <ID>      # short flags: -n, -a
```

## invoke and status

```bash
plexspaces invoke --actor <ID> --payload '<JSON>' [--node <ADDR>]   # short flags: -n, -a, -p
plexspaces status [--node <ADDR>]                                   # short flag: -n
```

- `invoke` sends the payload as fire-and-forget (`SendMessage`) and prints a confirmation. It does not wait for or print a reply. For request and reply use `POST /api/v1/actors/{app_id}/{actor}/ask` or an SDK ([example](getting-started.md#6-call-it)).
- `invoke` sends an empty namespace. A token restricted to named namespaces is refused (`PermissionDenied`); use an admin token or a `*` namespace grant. See [Security](security.md#namespace-authorization).
- `status` prints the overall health and the number of checks.

## node connect, disconnect, list

Manage links between nodes of one cluster.

```bash
plexspaces node connect --addresses node2:8000,node3:8000 [--cluster <NAME>] [--timeout-secs 5]
plexspaces node list [--cluster <NAME>] [--include-health]
plexspaces node disconnect --node-ids node2,node3 [--notify-remote]
```

| Subcommand | Flags (all also take `--node`, default `localhost:8000`) |
|---|---|
| `connect` | `-a`, `--addresses` (comma list), `--cluster` (default empty), `--timeout-secs` (default `5`, per attempt) |
| `disconnect` | `-i`, `--node-ids` (comma list), `--notify-remote` |
| `list` | `--cluster` (filter), `--include-health` |

These three are system-only gRPC calls. A node with authentication on refuses them for every user token, including an admin's (`PERMISSION_DENIED`), so they work against a node with authentication off (development, tests). An authenticated node gets its peers from `cluster_seed_nodes`.

---

## generate-release-config, generate-mtls, jwt-create

### generate-release-config

Writes a default release YAML. The file has the node, gRPC, health, security (JWT, mTLS auto-generate) and `shutdown:` sections. Compare it with `release.yaml` and `release-auth.yaml` in the repo root before using it.

| Flag | Default |
|---|---|
| `-o`, `--output` | `release.yaml` |
| `--release-name` | `plexspaces-cluster` |
| `--release-version` | `1.0.0` |
| `--node-id` | `node-1` |
| `--listen-addr` | `0.0.0.0:8000` |

### generate-mtls

Writes `ca.crt`, `ca.key`, `server.crt` and `server.key` (keys are mode 0600). A run replaces all four. The server certificate names are `plexspaces.local`, `localhost` and the common name when it is a host name. Nodes verify each other as `plexspaces.local`.

| Flag | Default |
|---|---|
| `-o`, `--output` | `./certs` |
| `--ca-common-name` | `PlexSpaces CA` |
| `--server-common-name` | `PlexSpaces Server` |
| `--validity-days` | `90` (server certificate) |

Point nodes at the files with `PLEXSPACES_MTLS_CA_CERT`, `PLEXSPACES_MTLS_SERVER_CERT` and `PLEXSPACES_MTLS_SERVER_KEY` ([TLS](security.md#certificate-management)).

### Create a JWT

Prints a signed ES256 token on stdout (info goes to stderr, so `$(...)` captures only the token).

| Flag | Default | Meaning |
|---|---|---|
| `--tenant-id` | required | Tenant the token belongs to. |
| `--sub` | `cli-user` | User id. |
| `--roles` | none | Comma list, for example `admin,user`. |
| `--groups` | none | Comma list. |
| `--namespaces` | none | Comma list of reachable namespaces, or `*` for all. Without it the token reaches no namespace (a hint is printed). |
| `--is-admin` | off | Sets the `is_admin` claim. |
| `--exp-hours` | `24` | Validity. |
| `--private-key-file` | `$PLEXSPACES_JWT_PRIVATE_KEY_FILE` | ES256 PEM. Inline `PLEXSPACES_JWT_PRIVATE_KEY` also works. |

The key must be the one the node verifies with. The file must already exist; `jwt-create` never creates one. See [Security: key management](security.md#key-management).

---

## token create, list, revoke

API tokens are long-lived and revocable, unlike `jwt-create` tokens. The commands sign a five-minute admin JWT with the node's key file and call the node's token routes, so the node's own rules apply (see [Security: API tokens](security.md#api-tokens)). The user must exist; a node without an identity provider creates its first admin from `security.bootstrap_admin` ([First admin](security.md#first-admin-without-an-identity-provider)).

```bash
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem
plexspaces token create --node localhost:8000 --tenant-id acme --user ops@example.com \
  --name ci --roles operator --namespaces staging --ttl 30d      # token on stdout, once
plexspaces token list   --node localhost:8000 --tenant-id acme --user ops@example.com
plexspaces token revoke --node localhost:8000 --tenant-id acme TOKEN_ID
```

| Option | Default | Meaning |
|---|---|---|
| `--node` | `localhost:8000` | `host:port` or URL; `https://` needs `PLEXSPACES_TLS_CA`; a remote plaintext node is refused unless `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN=true`. |
| `--tenant-id` | required | Tenant of the token owner. |
| `--user` | required for `create`, `list` | Email of the token owner. |
| `--name`, `--roles`, `--namespaces`, `--ttl` | | `create` only. `--ttl` is `30d`, `12h`, `90m` or `600s`; the node limits it to 1 second to 365 days. `admin` in `--roles` needs an admin user. |
| `--private-key-file` | `$PLEXSPACES_JWT_PRIVATE_KEY_FILE` | The key the node verifies with. |

---

## Firecracker VM management

Status: partial. These commands control a Firecracker microVM on this host. There is no PlexSpaces runtime inside the VM yet, so a started VM does not run the framework by itself.

Needs the `firecracker` cargo feature (`cargo build -p plexspaces-cli --features firecracker`), a Linux host with KVM, `/usr/bin/firecracker`, a kernel image and a root filesystem.

| Subcommand | Flags |
|---|---|
| `vm start` | `-i`, `--id` (required; letters, digits, `-`, `_`; at most 64), `-c`, `--config` (JSON, or YAML for `.yaml`/`.yml`), `-k`, `--kernel`, `-r`, `--rootfs`, `--empty`, `--app <WASM>`, `--node <ADDR>` |
| `vm stop` | `-i`, `--id` |
| `vm status` | `-i`, `--id` |
| `vm list` | none |

- `vm start` runs in the foreground until Ctrl+C or the guest powers off. Run it under `systemd` or `tmux` to keep a VM up.
- `--config` keys: `vcpu_count`, `mem_size_mib`, `kernel_image_path`, `boot_args`, `rootfs`, `network_interfaces`. Unknown keys are an error. `--kernel` and `--rootfs` override the file.
- `--app` deploys a WASM file to the node given by `--node` (required with `--app`). The application runs on that node, not in the VM. `--empty` and `--app` cannot be combined.
- VMs are found through the runtime directory `PLEXSPACES_FIRECRACKER_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/plexspaces/firecracker`, else `~/.plexspaces/run/firecracker` (mode 0700). Run `start` and `stop` as the same user.
- `vm stop` presses Ctrl+Alt+Del, waits 10 s, then kills the process and waits 10 s more.

---

## Environment variables

### Client environment variables

Client side (every command that calls a node):

| Variable | Meaning |
|---|---|
| `PLEXSPACES_TOKEN` | Bearer token sent on every request. |
| `PLEXSPACES_TLS_CA` | CA PEM for `https://` node addresses. |
| `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN` | `true` allows a token over plaintext to a non-loopback host. |

### Process and node variables

Process side:

| Variable | Meaning |
|---|---|
| `RUST_LOG` | Log filter (`warn` default). |
| `PLEXSPACES_WORKER_THREADS`, `PLEXSPACES_MAX_BLOCKING_THREADS` | Tokio sizing. Default is the CPU count and 512. A value that is not a positive number is ignored. |
| `PLEXSPACES_JWT_PRIVATE_KEY_FILE` | Signing key for `jwt-create` and for `start` when auth is on. |

The node's own variables (`PLEXSPACES_DISABLE_AUTH`, `PLEXSPACES_MTLS_*`, `PLEXSPACES_DATABASE_URL` and more) are listed once in [Installation: environment variables](installation.md#environment-variables).

## Recipes

Local node without authentication, then deploy and call:

```bash
PLEXSPACES_DISABLE_AUTH=1 plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000 &
plexspaces deploy --app-id my-app --wasm app.wasm --config app-config.toml
plexspaces list
plexspaces undeploy --app-id my-app
```

Node with authentication:

```bash
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=./certs/jwt-es256.pem
export PLEXSPACES_TOKEN="$(plexspaces jwt-create --tenant-id my-tenant --namespaces '*' --is-admin)"
plexspaces list --node localhost:8000
```

Large module to a TLS node:

```bash
export PLEXSPACES_TLS_CA=./certs/ca.crt
plexspaces deploy --node https://node1.example.com:8000 --app-id big-app --wasm big.wasm
```
