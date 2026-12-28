# Getting Started with PlexSpaces

In about 15 minutes you will build PlexSpaces, run a node, write a Rust actor, deploy a Python actor as WebAssembly (WASM), and call it over HTTP.
An actor is a small program with private state and an inbox, and it handles one message at a time. A node is one running server that hosts many actors.
New words are explained in [Concepts](concepts.md); the actor internals are in [Actor System](actor-system.md).

## Contents

1. [Prerequisites](#1-prerequisites)
2. [Build](#2-build)
3. [Run a node](#3-run-a-node)
4. [Your first actor in Rust](#4-your-first-actor-in-rust)
5. [Deploy a polyglot WASM app](#5-deploy-a-polyglot-wasm-app)
6. [Call it](#6-call-it)
7. [Next steps](#7-next-steps)
8. [Troubleshooting](#8-troubleshooting)

```mermaid
flowchart LR
    A["Build the CLI"] --> B["Run a node"]
    B --> C["Rust actor in your own program"]
    B --> D["Deploy a WASM app"]
    D --> E["Call it over HTTP"]
```

Two ways to use PlexSpaces: **embedded** (step 4: the node lives inside your Rust program) and **server** (steps 5 and 6: you deploy actors to a running node, in Rust, Python, TypeScript or Go).

---

## 1. Prerequisites

| Tool | Why | Check |
|---|---|---|
| Rust 1.95 | Builds the framework. `rust-toolchain.toml` pins it and rustup installs it on the first build. | `rustc --version` |
| `zip` and `curl` | Package and upload an app | `zip -v` |
| C toolchain | Compiles native dependencies (Xcode command line tools on macOS; `build-essential cmake clang pkg-config libssl-dev` on Debian/Ubuntu) | `cc --version` |
| Python 3.11+ | Only for the Python actor in step 5 | `python3 --version` |
| Docker | Optional, to run a node without building | `docker --version` |

On macOS, cargo may fail to download crates with an SSL error. Set `SSL_CERT_FILE` to your CA bundle (for example `/opt/homebrew/etc/ca-certificates/cert.pem` after `brew install ca-certificates`).

## 2. Build

```bash
git clone https://github.com/bhatti/PlexSpaces.git && cd PlexSpaces
make build-cli          # writes target/debug/plexspaces
target/debug/plexspaces --help
export PATH="$PWD/target/debug:$PATH"   # the commands below use `plexspaces` without the path
```

`make build` builds the whole workspace and takes much longer; you do not need it here. Generated protobuf code is already in the repo, so you do not need `buf`.

## 3. Run a node

Local development: authentication off, listening on this machine only.

```bash
PLEXSPACES_DISABLE_AUTH=1 target/debug/plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000
```

No build? `docker run -p 8000:8000 plexobject/plexspaces:latest` (auth is off in the image).

Leave it running. In another shell:

```bash
curl -I http://localhost:8000/dashboard          # 200: the node is up
target/debug/plexspaces status --node localhost:8000
```

gRPC, REST and the dashboard all use this one port. More options (config file, auth on, health probes) are in [Quick Start: Server](quick-start-server.md).

## 4. Your first actor in Rust

This runs a node inside your own program (embedded mode), starts a counter actor and calls it.

Create a project next to your PlexSpaces clone, with this `Cargo.toml`. The clone's `rust-toolchain.toml` (Rust 1.95) does not apply outside it, so also add a `rust-toolchain.toml` with `[toolchain]` and `channel = "1.95.0"` (run `rustup toolchain install 1.95.0` once), or build with `cargo +1.95.0 run`:

```toml
[package]
name = "counter"
version = "0.1.0"
edition = "2021"

[workspace]

[dependencies]
plexspaces-sdk  = { path = "../PlexSpaces/sdks/rust/plexspaces-sdk", features = ["native"] }
plexspaces-node = { path = "../PlexSpaces/crates/node" }
plexspaces-actor = { path = "../PlexSpaces/crates/actor" }
tokio = { version = "1", features = ["full"] }
serde_json = "1"
tracing = "0.1"
```

The annotations expand to `plexspaces_actor::` and `tracing::` paths, so the user crate must depend on both.

And this `src/main.rs`:

```rust
use plexspaces_node::NodeBuilder;
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn, ActorContext, BehaviorError,
    GenServerRef, Message, RequestContext, RequestContextExt, Value,
};
use std::time::Duration;

// 1. Declare the actor. The annotation makes it a GenServer (request and reply).
#[gen_server_actor]
struct Counter {
    count: i64,
}

// 2. Handlers. The name in #[handler("...")] is the operation callers send.
#[plexspaces_handlers(gen_server)]
impl Counter {
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        let req: Value = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
        self.count += req["amount"].as_i64().unwrap_or(1);
        Ok(json!({ "count": self.count }))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 3. Start a node inside this process.
    let node = NodeBuilder::new("node-1").with_clustering_enabled(false).build_started().await;

    // 4. Every call carries a tenant (who) and a namespace (which app).
    let ctx = RequestContext::new_without_auth("my-tenant".into(), "demo".into());

    // 5. Spawn the actor, wrap it for typed calls, and call it.
    let actor_ref = spawn(&ctx, node.service_locator(), "counter-1", "demo", Counter { count: 0 }).await?;
    let counter = GenServerRef::new(actor_ref);
    let reply: Value = counter.call(&ctx, "increment", &json!({ "amount": 5 })).await?;
    println!("count = {}", reply["count"]);

    node.shutdown(Duration::from_secs(5)).await?;
    Ok(())
}
```

```bash
cargo run
```

It prints `count = 5`. The first build is slow because it compiles the framework.

What each piece is:

| Piece | Meaning |
|---|---|
| `#[gen_server_actor]` | Picks the behavior (request-reply). Others: `#[event_actor]`, `#[fsm_actor]`, `#[workflow_actor]`. |
| `#[handler("increment")]` | Routes the operation named `increment` to this method. Add `cast` (`#[handler("x", cast)]`) for fire-and-forget. |
| `RequestContext` | Tenant and namespace for isolation. Use `new_without_auth` in code you write; never `RequestContext::system_admin()` (node start-up only). |
| `spawn(...)` | Starts the actor and returns an `ActorRef`, a handle that works the same for local and remote actors. |
| `GenServerRef::call` | Sends a request and waits for the JSON reply. |

For a complete example with a database journal, see [examples/rust/embedded/bank_account](../examples/rust/embedded/bank_account/README.md). Add `facets = ["durability"]` and use `spawn_with_storage` to survive restarts ([Durability](durability.md)).

## 5. Deploy a polyglot WASM app

Server mode: you compile an actor to WASM, zip it with a small config, and upload it to the node from step 3.

```mermaid
sequenceDiagram
    participant Dev as You
    participant Node as Node on :8000
    participant Actor as Actor in WASM sandbox
    Dev->>Node: POST /api/v1/applications/deploy (zip)
    Node->>Actor: start from app-config.toml
    Dev->>Node: POST /api/v1/actors/.../ask
    Node->>Actor: deliver message
    Actor-->>Dev: JSON reply
```

We use the calculator example. Its Python actor is short:

```python
from plexspaces import actor, state, handler

@actor
class Calculator:
    history: list = state(default_factory=list)

    @handler("add")
    def add(self, operands: list = None) -> dict:
        return {"result": sum(operands or []), "operation": "add"}
```

(The real file is [examples/python/apps/calculator/calculator_actor.py](../examples/python/apps/calculator/calculator_actor.py).) Build and deploy it from the repo root:

```bash
python3 -m venv ~/venv && source ~/venv/bin/activate
pip install -e sdks/python --no-build-isolation && pip install "componentize-py>=0.12"

cd examples/python/apps/calculator
./build.sh                                  # writes calculator_actor.wasm (about 30-40 MB for Python)
zip -j calc.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -F application_id=calculator-test -F version=1.0.0 -F app_file=@calc.zip
```

A reply with `"success": true` means the app is running. The same deploy from the CLI (run `plexspaces undeploy --app-id calculator-test` first if you already used curl; up to 5 MiB goes over gRPC, larger files are uploaded over HTTP automatically):

```bash
plexspaces deploy --app-id calculator-test --wasm calculator_actor.wasm --config app-config.toml
```

The zip holds the `.wasm` file and an optional `app-config.toml` that says which actors to start and how to restart them ([keys](wasm-deployment.md#app-configtoml-keys)). The application id becomes the actor namespace.

Other languages use the same flow: TypeScript, Go, and Rust-to-WASM actors are built differently but deployed the same way. See [Polyglot](polyglot.md), [SDK guide](sdk.md) and the [examples](../examples/README.md).

## 6. Call it

```bash
curl -X POST "http://localhost:8000/api/v1/actors/calculator-test/calculator:default/ask" \
  -H "Content-Type: application/json" -d '{"op":"add","operands":[10,5]}'

plexspaces list --node localhost:8000          # shows calculator-test
plexspaces undeploy --app-id calculator-test   # clean up
```

The path is `/api/v1/actors/{application_id}/{name}:{actor_type}/ask`. Here the actor is named `calculator` and the type segment is `default`, as this example's `test.sh` uses. For your own app use the child's `actor_type`, for example `c1:Counter`. `POST .../ask` waits for a reply; `POST` without `/ask` is fire-and-forget. All routes are in [Services: REST gateway](services.md#rest-gateway-and-openapi).

With authentication on, add `-H "Authorization: Bearer $TOKEN"`. Make a token with `plexspaces jwt-create --tenant-id my-tenant --namespaces '*'` ([CLI](cli.md#generate-release-config-generate-mtls-jwt-create), [Security](security.md)). For a long-lived, revocable token use `plexspaces token create` ([first admin](security.md#first-admin-without-an-identity-provider)).

## 7. Next steps

| I want to... | Read |
|---|---|
| Understand actors, supervision and facets | [Actor System](actor-system.md), [Concepts](concepts.md) |
| Write actors in my language | [SDK guide](sdk.md), [Polyglot](polyglot.md) |
| Keep state across restarts and run workflows | [Durability](durability.md) |
| See more patterns and runnable apps | [Usage](usage.md), [Use cases](use-cases.md), [Examples](../examples/README.md) |
| Run it for real (Docker, Kubernetes, Postgres) | [Installation](installation.md) |
| Lock it down (tenants, JWT, TLS) | [Security](security.md) |
| Connect a browser or edge device | [WebSocket](websocket.md) |
| Write tests | [Testing](testing.md) |

Install the language SDKs from [SDK guide: installing SDKs](sdk.md#installing-sdks).

## 8. Troubleshooting

| Symptom | Fix |
|---|---|
| Node refuses to start with auth off on a non-loopback address | Listen on `127.0.0.1`, or also set `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`. |
| Node exits at start asking for a key | Auth is on. Set `PLEXSPACES_JWT_PRIVATE_KEY_FILE`, or turn auth off for local work. |
| `401` or `UNAUTHENTICATED` | Auth is on. Send a token (`PLEXSPACES_TOKEN` for the CLI, `Authorization: Bearer` for curl). |
| "actor not found" | Check the application id and actor name in the URL, and that the app deployed (`plexspaces list`). Actor ids look like `name//actor_type::namespace@node_id`; see [Actor System](actor-system.md#2-identity-actorid-tenant-namespace). |
| Build errors | `rustc --version` must be 1.95.0. Try `cargo clean`. |
| Python build cannot find the WIT directory | Run `build.sh` from the repo (it passes `--wit-dir`), or set `PLEXSPACES_WIT_DIR`. |
| Need logs | `RUST_LOG=debug` when starting the node. |
