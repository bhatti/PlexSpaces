# plexspaces-cli

The `plexspaces` binary: start a node, deploy and manage applications, send a message to an
actor, check a node, and generate certificates, release configs and login tokens.
The full flag reference is [docs/cli.md](../../docs/cli.md); `plexspaces --help` prints the same.

```mermaid
flowchart LR
    U[plexspaces command] -->|gRPC, one 5 MiB message| N[node]
    U -->|HTTP zip upload, modules up to 100 MB| N
    U -->|start| L[runs a node in-process]
    U -->|generate-*, jwt-create| F[local files / stdout]
```

## Commands

| Command | Does | Talks to a node |
|---|---|---|
| `start` | Runs a node in the foreground (`--node-id`, `--listen-addr`, `--release-config`) | no |
| `deploy` / `list` / `undeploy` | Application lifecycle | yes |
| `invoke` | Fire-and-forget message to an actor | yes |
| `status`, `node connect/disconnect/list` | Node health and links between nodes | yes |
| `generate-mtls`, `generate-release-config`, `jwt-create` | Local certificates, config file, signed token | no |
| `token create/list/revoke` | API tokens of a user, signed for with the node key file ([first admin](../../docs/security.md#first-admin-without-an-identity-provider)) | yes |
| `vm start/stop/list/status` | Firecracker VMs, only with `--features firecracker` | no |

```bash
make build-cli                                   # target/debug/plexspaces
PLEXSPACES_DISABLE_AUTH=1 plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000
plexspaces deploy --node localhost:8000 --app-id my-app --wasm app.wasm --config app-config.toml
plexspaces list --node localhost:8000 --json
```

## Rules worth knowing

- **Token:** if `PLEXSPACES_TOKEN` is set it goes out as a bearer token. The CLI refuses to send it
  in plaintext to anything but `localhost` or a loopback address, unless
  `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN=true`.
- **TLS:** an `https://` address needs `PLEXSPACES_TLS_CA` (a PEM file). System roots are not used.
  Connecting gives up after 10 seconds.
- **Deploy** parses `--config` locally with the same strict loader the node uses. An unknown key or
  a `tenant_id` fails before any network call, because the tenant always comes from the token.
  `--version` and the file's `version` must agree when both are given.
- **Route choice:** the CLI measures the exact encoded request. One that fits a 5 MiB gRPC message
  goes over gRPC. A larger one goes as a zip over HTTP. Above 100 MB it refuses.
- **`start`** does not read `PLEXSPACES_RELEASE_CONFIG_PATH`; pass `--release-config`. The
  built-in default has authentication on and needs a signing key. On a stop signal it shuts the
  node down and exits 0 after a clean shutdown, else 1.
- **`node connect/disconnect/list`** are system-only on the gRPC API, so they work only against a
  node with authentication off ([Security](../../docs/security.md)).
- **`jwt-create --namespaces a,b`** (or `"*"`) sets the namespaces the token may reach. Without it
  the token reaches none.
- **Tokio tuning:** `PLEXSPACES_WORKER_THREADS` (default CPU count) and
  `PLEXSPACES_MAX_BLOCKING_THREADS` (default 512). Unset or non-numeric values are ignored.
  See [CLI reference](../../docs/cli.md#environment-variables).

## Source map

| File | Role |
|---|---|
| `src/main.rs` | clap definitions and runtime setup |
| `src/node.rs` | `start`: signals, readiness, bounded shutdown, exit code |
| `src/application.rs` | `deploy`, `undeploy`, `list`, route choice |
| `src/node_channel.rs` | Token and TLS rules shared by every node call |
| `src/token.rs` | `token create/list/revoke` over the node's token routes |
| `src/security.rs` | `generate-*` and `jwt-create` (also exported as the `plexspaces_cli` lib) |
| `src/firecracker.rs` | `vm` commands (feature `firecracker`) |

## Dependencies

`plexspaces-node`, `plexspaces-services`, `plexspaces-grpc-middleware`, `plexspaces-common`,
`plexspaces-proto`, optional `plexspaces-firecracker` ([README](../firecracker/README.md)),
`tonic`, `reqwest`, `clap`, `rcgen`, `zip`. It is a standalone binary; no crate depends on it.

More: [Quick start server](../../docs/quick-start-server.md),
[Installation](../../docs/installation.md), [WASM deployment](../../docs/wasm-deployment.md).
