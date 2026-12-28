# Quick Start: Run a PlexSpaces Server

A node is one `plexspaces start` process. gRPC, REST and the dashboard all share one port (default 8000).
This page gets a node running in a minute and shows how to check it and get a login token. Production setups live in [Installation](installation.md).

## Contents

1. [Start a node](#start-a-node)
2. [Use a config file](#use-a-config-file)
3. [Check that it is healthy](#check-that-it-is-healthy)
4. [Turn authentication on and get a token](#turn-authentication-on-and-get-a-token)
5. [Flags and variables](#flags-and-variables)
6. [Troubleshooting](#troubleshooting)

## Start a node

You need the binary: `make build-cli` writes `target/debug/plexspaces` (or use the Docker image). Put it on your PATH for this shell: `export PATH="$PWD/target/debug:$PATH"`; the commands below use `plexspaces` without the path. Pick one.

```mermaid
flowchart TD
    A["Start a node"] --> B{"Local development?"}
    B -->|"Yes"| C["Auth off, listen on 127.0.0.1"]
    B -->|"No"| D["Auth on, ES256 key, TLS"]
    C --> E["Quick start (this page)"]
    D --> F["Installation guide"]
```

**Auth off, loopback only (simplest):**

```bash
PLEXSPACES_DISABLE_AUTH=1 target/debug/plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000
```

A node with auth off refuses a non-loopback address such as the default `0.0.0.0:8000`. To allow it on purpose (development only, anyone who can reach the port becomes an administrator), also set `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`.

**Docker (auth is off in the image):**

```bash
docker run -p 8000:8000 plexobject/plexspaces:latest
```

**With nothing set:** `plexspaces start` uses a built-in config with authentication on. It then needs an ES256 key (`PLEXSPACES_JWT_PRIVATE_KEY_FILE`) and writes development TLS files to `/app/certs`, which only works if you set `PLEXSPACES_MTLS_CERT_DIR=./certs`. Prefer one of the options above or a config file.

## Use a config file

A config file (the "release config") sets storage, security, limits and more. Keys are listed in [Installation](installation.md#release-config).

```bash
plexspaces generate-release-config --output my-release.yaml --node-id node1
# edit my-release.yaml, then:
plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000 --release-config my-release.yaml
```

Ready-made files in the repo root:

| File | Auth | Use it for |
|---|---|---|
| `release.yaml` | Off (and allows a public bind) | Local development |
| `release-auth.yaml` | On: ES256 JWT, OIDC, API tokens | Local multi-node tests with auth |

`plexspaces start` reads a config only from `--release-config`. It does not look for `release.yaml` in the current directory.

## Check that it is healthy

```bash
grpc_health_probe -addr=localhost:8000 -service=readiness   # exit code 0 when ready
curl -I http://localhost:8000/dashboard                      # public page, no token needed
plexspaces status --node localhost:8000                      # needs PLEXSPACES_TOKEN when auth is on
curl http://localhost:8000/metrics                           # Prometheus; with auth on it needs a token
```

The node answers the gRPC health names `startup`, `liveness` and `readiness`. There is no `/health` HTTP route.

## Turn authentication on and get a token

With authentication on, every API call needs a signed token (JWT) that names a tenant. The node holds the signing key (ES256).

```bash
# 1. Start with a key. The file is created on first start if it does not exist
#    (only on a node without cluster_seed_nodes).
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=./certs/jwt-es256.pem
export PLEXSPACES_MTLS_CERT_DIR=./certs
plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000

# 2. In another shell, sign a token with the same key.
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=./certs/jwt-es256.pem
export PLEXSPACES_TOKEN="$(plexspaces jwt-create --tenant-id dev-tenant --namespaces '*' --is-admin)"

# 3. Use it: the CLI sends PLEXSPACES_TOKEN itself; curl needs the header.
plexspaces list --node localhost:8000
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/nodes
```

A token without `--namespaces` reaches no namespace. Tokens last 24 hours (`--exp-hours`). For a long-lived token you can list and revoke (no OIDC needed), see [First admin without an identity provider](security.md#first-admin-without-an-identity-provider).

## Flags and variables

`plexspaces start`:

| Flag | Default |
|---|---|
| `--node-id` | `node-1` |
| `--listen-addr` | `0.0.0.0:8000` |
| `--release-config` | none (built-in default) |

Variables you will meet first (full table in [Installation](installation.md#environment-variables)):

| Variable | Meaning |
|---|---|
| `PLEXSPACES_DISABLE_AUTH` | `1` turns authentication off (development only). |
| `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND` | `1` allows auth off on a non-loopback address. |
| `PLEXSPACES_JWT_PRIVATE_KEY_FILE` | ES256 key file for signing and checking tokens. |
| `PLEXSPACES_DATABASE_URL` | Shared database, SQLite by default. |
| `PLEXSPACES_MTLS_CERT_DIR` | Where development certificates are written (default `/app/certs`). |
| `RUST_LOG` | Log level, for example `info` (default `warn`). |

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| "address already in use" | Another process holds the port: `lsof -i :8000`. |
| Refuses to start with auth disabled | Listen on `127.0.0.1`, or set `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`. |
| Refuses to start with auth on | No ES256 key. Set `PLEXSPACES_JWT_PRIVATE_KEY_FILE` (or `PLEXSPACES_JWT_PRIVATE_KEY`). |
| Cannot write `/app/certs` | Set `PLEXSPACES_MTLS_CERT_DIR=./certs`. |
| `UNAUTHENTICATED` or 401 from the CLI | Set `PLEXSPACES_TOKEN`. |
| Need more detail | `RUST_LOG=debug plexspaces start ...` |

Next: [Getting Started](getting-started.md) to deploy an actor, [CLI](cli.md) for every command, [Installation](installation.md) for Docker, Kubernetes and databases.
