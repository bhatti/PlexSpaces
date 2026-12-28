# Using PlexSpaces as a library

Purpose: embed a PlexSpaces node inside your own Rust service, or talk to a running node without linking one. Related: [SDK](sdk.md), [metrics](metrics.md), [installation](installation.md), [security](security.md).

## Three ways to use it

```mermaid
flowchart LR
    subgraph Embedded["1. Embedded"]
        A1["Your service<br/>(API + your DB)"] --> N1["Node (library)<br/>own DB, no listener"]
    end
    subgraph Client["2. Client only"]
        A2["Your service"] -- "gRPC / WebSocket" --> N2["Running node<br/>(plexspaces start)"]
    end
    subgraph Server["3. Full server"]
        CLI["plexspaces start"] --> N3["Node + gRPC + HTTP + dashboard"]
    end
```

| Mode | Cargo | Links wasmtime? |
|---|---|---|
| Embedded | `plexspaces-sdk` (default) or `plexspaces-node` | Yes by default; `plexspaces-sdk = { default-features = false, features = ["native"] }` or `plexspaces-node = { default-features = false }` drops it (and the dashboard) |
| Client only | `plexspaces-sdk = { default-features = false, features = ["client"] }` | No, and no node, services or actor crates |
| Full server | the `plexspaces` CLI | Yes |

`make check-embed-features` keeps both slim configurations compiling and free of wasmtime.

## Embedded: a node next to your API and database

```rust
let node = NodeBuilder::new("my-node")
    .with_embedded_db("/var/lib/myapp/plexspaces.db")   // its own database
    .try_build()                                        // Result, never exits the process
    .await?;
let actor = spawn_with_options(&ctx, node.service_locator(), "counter", "ns", Counter::new(),
    SpawnOptions::new()).await?;
```

Working example: [`embed_with_own_api`](../examples/rust/embedded/embed_with_own_api/README.md).

- **Failures are values.** `try_build()` returns `NodeError`; a bad database, failed migration, invalid security config or a foreign metrics recorder is a `ServiceInitError` with a proto code (`ServiceInitErrorCode`), not a process exit or panic. `build()` is for tests and examples that want a panic.
- **No ambient configuration.** `try_build()` never reads `release.yaml` from the working directory and never derives a database path from `$HOME`. It needs `with_embedded_db(..)` or `with_in_memory_backends()`.
- **No identity provider?** Call `.with_bootstrap_admin(email, tenant_id)` so the node creates its first admin at start, then mint tokens with `plexspaces token create` ([security](security.md#first-admin-without-an-identity-provider)).
- **No listener.** `try_build()` builds the services and runs no gRPC or HTTP server. Use `try_build_started()` or `Node::start` to serve.
- **Its own database.** Keep PlexSpaces' tables out of yours. On PostgreSQL you may share one database with `.with_embedded_db_schema("plexspaces")`: tables and the `_sqlx_migrations` record live in that schema. A schema on SQLite is refused.
- **Migrations.** They run at build time. To run them in your deploy step instead, call `plexspaces_node::run_migrations(url)` (or `run_migrations_in_schema(url, schema)`) and build with `.without_auto_migrate()`.
- **Metrics.** The node installs a Prometheus recorder unless you own the recorder: `.with_external_metrics_recorder()`. See [metrics: who owns the recorder](metrics.md#embedding-who-owns-the-recorder).
- **Mailboxes.** Per-actor capacity, ordering and backpressure: [SDK: mailbox](sdk.md#mailbox-capacity-ordering-and-backpressure).

## Client only: actor IPC without a node

Enable the `client` feature and use `NodeClient` (gRPC, with `GrpcClientConfig` for TLS and bearer tokens) or `WsThinClient` (WebSocket). They are in `plexspaces_sdk::{NodeClient, GrpcClientConfig, WsThinClient}`. Nothing of the node is linked.

## Slim embedded builds

`plexspaces-node` has two default features: `wasm` (deploying WebAssembly guests) and `dashboard`. An application that only runs native actors turns both off. A node built without `wasm` answers a WASM deploy with `FAILED_PRECONDITION` ("WASM support is not compiled into this node") and logs a warning if `wasm_apps_directory` is configured.

## Embedded object store

A node with `blob.backend: embedded` starts the `rustfs` binary itself; see [detailed design: blobs](detailed-design.md#blobs). Applications that do not need blobs leave the backend unset or point `BLOB_ENDPOINT` at their own S3 server.
