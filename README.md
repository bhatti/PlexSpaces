# PlexSpaces

**A distributed actor framework for building fault-tolerant apps and AI automation. Write actors in Rust, Python, TypeScript or Go.**

- **What:** an *actor* is a small object with private state that handles one message at a time. PlexSpaces runs many of them across one or more *nodes* (servers) and lets them talk to each other.
- **Why:** you get supervision, durable state, workflows, coordination and multi-tenant security in one runtime, instead of stitching together a queue, a workflow engine and a cache.
- **Who:** anyone writing distributed services, durable workflows, or multi-agent systems.

[![License: AGPL v3](https://img.shields.io/badge/License-AGPL_v3-blue.svg)](https://www.gnu.org/licenses/agpl-3.0)
[![API Docs](https://img.shields.io/badge/API-Swagger-green.svg)](https://petstore.swagger.io/?url=https://raw.githubusercontent.com/bhatti/PlexSpaces/refs/heads/master/docs/openapi.json)

## How it fits together

```mermaid
flowchart TD
    Client["Client: SDK, curl, browser, CLI"] -->|"gRPC, REST, WebSocket"| Node
    subgraph Node["PlexSpaces node"]
        API["API layer: auth, tenant check"] --> Actors["Actor system: actors, supervisors, mailboxes"]
        Actors --> Facets["Facets: durability, timers, virtual actors"]
        Actors --> Wasm["WASM runtime: Python, TypeScript, Go, Rust"]
        Actors --> Services["Services: TupleSpace, channels, key-value, locks, blob, workflows"]
    end
    Services --> Storage["Storage: SQLite, PostgreSQL, Redis, DynamoDB, S3-style blobs"]
    Node <-->|"gRPC, node token"| Peer["Other nodes"]
```

An actor on one node can message an actor on another node with the same call (location transparency). See [Actor System](docs/actor-system.md) for the details.

## Capabilities

| Area | Capability | What it gives you | Learn more |
|------|-----------|-------------------|------------|
| Behaviors | GenServer | Request-reply actor (`ask`) with named handlers. | [Actor System](docs/actor-system.md), [Concepts](docs/concepts.md) |
| | GenEvent | Fire-and-forget event handling (`tell`). | [Detailed Design](docs/detailed-design.md) |
| | GenStateMachine | Actor driven by explicit states and transitions. | [Detailed Design](docs/detailed-design.md) |
| | Workflow | Durable multi-step orchestration as an actor. | [crates/workflow](crates/workflow/README.md) |
| Fault tolerance | Supervision trees | Parents restart failed children (one-for-one and similar strategies); link and monitor for failure signals. | [Actor System](docs/actor-system.md) |
| State | Virtual actors | Actors activate on first message and deactivate when idle (Orleans style). | [Detailed Design](docs/detailed-design.md) |
| | Durability, journal, checkpoints | Operations are journaled and state is rebuilt after a crash. | [Durability](docs/durability.md), [crates/journaling](crates/journaling/README.md) |
| Coordination | TupleSpace | Linda-style shared space: write, read and take tuples by pattern. | [crates/tuplespace](crates/tuplespace/README.md) |
| | Channels, mailbox, outbox, event bus | Queues and topics over in-memory, SQLite/PostgreSQL, Redis, Kafka, SQS, NATS or UDP backends. | [crates/channel](crates/channel/README.md), [Message routing](docs/message-routing.md) |
| | Key-value, blob, locks | Shared storage and distributed locks, also available as facets. | [crates/keyvalue](crates/keyvalue/README.md), [crates/blob](crates/blob/README.md) |
| | Process groups, shard groups, collectives | Group messaging, data-parallel sharding, broadcast and reduce. | [Actor System](docs/actor-system.md), [crates/actor](crates/actor/README.md) |
| Compute | Scheduler, elastic pool, background tasks | Resource-aware placement, checkout/checkin worker pools, queued tasks. | [crates/scheduler](crates/scheduler/README.md), [crates/elastic-pool](crates/elastic-pool/README.md) |
| | AI automation | Agent loops, tool calls through service links and durable agent state, built from the actors above. | [Use cases: AI agents](docs/use-cases.md#2-ai-agents-and-llm-automation), [SDK](docs/sdk.md) |
| | Facets | Add capabilities to any actor by name: timer, reminder, durability, virtual_actor, keyvalue, locks, http_client, metrics, logging and more. | [Detailed Design: facets](docs/detailed-design.md#facets), [crates/facet](crates/facet/README.md) |
| Polyglot | WASM actors and WIT | Python, TypeScript, Go and Rust actors compiled to WebAssembly share one interface. | [Polyglot](docs/polyglot.md), [WASM deployment](docs/wasm-deployment.md), [WIT design](docs/wit-design.md) |
| Access | gRPC, REST, OpenAPI | Proto-defined APIs; REST gateway with a published OpenAPI spec. | [Services](docs/services.md), [openapi.json](docs/openapi.json) |
| | WebSocket and thin nodes | Browsers and edge devices join over `/ws` with binary Protobuf frames. | [WebSocket](docs/websocket.md) |
| Security | JWT auth, multi-tenancy | ES256 JWTs (HTTP and gRPC), OIDC login, API tokens, tenant and namespace isolation. | [Security](docs/security.md) |
| Operations | Dashboard | Built-in web UI at `/dashboard`. | [crates/dashboard](crates/dashboard/README.md) |
| | CLI | `plexspaces start`, `deploy`, `invoke`, `list`, `undeploy`, `status`, `node`, `jwt-create`, `generate-mtls`, `generate-release-config`, `vm` (partial). | [CLI](docs/cli.md) |
| | Metrics | One Prometheus pipeline, scraped at `GET /metrics`, plus runtime-switchable OpenTelemetry tracing. | [Metrics](docs/metrics.md), [Architecture](docs/architecture.md) |
| Isolation | Firecracker (partial) | VM lifecycle control and the `plexspaces vm` commands exist. There is no runtime inside the VM yet. | [CLI](docs/cli.md), [crates/firecracker](crates/firecracker/README.md) |

## 5-minute quickstart

Start a node (auth is off in the image, so use it for local work only):

```bash
docker run -p 8000:8000 plexobject/plexspaces:latest
```

(Or build the image yourself with `make docker-build` and run `plexspaces:latest`.)

Or build from source (Rust 1.95 is pinned by `rust-toolchain.toml`):

```bash
git clone https://github.com/bhatti/PlexSpaces.git && cd PlexSpaces
make build-cli
PLEXSPACES_DISABLE_AUTH=1 target/debug/plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000
```

Deploy the Python calculator example and call it. In a second shell, from the repo root:

```bash
python3 -m venv ~/venv && source ~/venv/bin/activate   # needed on Pythons that refuse system-wide pip
pip install -e sdks/python --no-build-isolation && pip install "componentize-py>=0.12"
cd examples/python/apps/calculator && ./build.sh      # writes calculator_actor.wasm
zip -j calc.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -F application_id=calculator-test -F version=1.0.0 -F app_file=@calc.zip

curl -X POST "http://localhost:8000/api/v1/actors/calculator-test/calculator:default/ask" \
  -H "Content-Type: application/json" -d '{"op":"add","operands":[10,5]}'
```

The same deploy works from the CLI (after `plexspaces undeploy --app-id calculator-test` if you used curl): `plexspaces deploy --node localhost:8000 --app-id calculator-test --wasm calculator_actor.wasm --config app-config.toml`. With auth on, add a bearer token; see [Security](docs/security.md). The full walkthrough is in [Getting Started](docs/getting-started.md).

## A Rust actor

Condensed from [examples/rust/embedded/bank_account](examples/rust/embedded/bank_account/README.md). The `durability` facet journals every call, so the balance survives a restart.

```rust
use plexspaces_sdk::{
    NodeBuilder, SqliteJournalStorage, gen_server_actor, json, plexspaces_handlers, spawn_with_storage, ActorContext,
    BehaviorError, GenServerRef, JournalStorage, Message, RequestContext, RequestContextExt, Value,
};
use std::sync::Arc;

#[gen_server_actor(facets = ["durability"])]
struct BankAccount { balance: f64 }

#[plexspaces_handlers(gen_server)]
impl BankAccount {
    #[handler("deposit")]
    async fn deposit(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        let req: Value = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
        self.balance += req["amount"].as_f64().unwrap_or(0.0);
        Ok(json!({ "balance": self.balance }))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let node = NodeBuilder::new("bank-node").with_clustering_enabled(false).build_started().await;
    // Every call is scoped to a tenant and namespace.
    let ctx = RequestContext::new_without_auth("banking-tenant".into(), "accounts".into());
    let storage: Arc<dyn JournalStorage> = Arc::new(SqliteJournalStorage::new(":memory:").await?);

    let actor_ref = spawn_with_storage(
        &ctx, node.service_locator(), "account-123", "accounts",
        BankAccount { balance: 0.0 }, storage,
    ).await.map_err(|e| format!("spawn failed: {e}"))?;

    let account = GenServerRef::new(actor_ref);
    let reply: Value = account.call(&ctx, "deposit", &json!({ "amount": 100.0 })).await?;
    println!("balance = {}", reply["balance"]);
    Ok(())
}
```

(Simplified: the real example stores more state; dependencies: `plexspaces-sdk`, `plexspaces-node`, `plexspaces-actor`, `tracing`, `tokio`, `serde_json`, copy [bank_account/Cargo.toml](examples/rust/embedded/bank_account/Cargo.toml); run it with `cd examples/rust/embedded/bank_account && cargo run`.)

**Other languages.** Python, TypeScript and Go actors compile to WASM and deploy to a running node with the steps above. They use the same handler idea (`@handler("op")` in Python) and call the same host services through [WIT](docs/wit-design.md). See [Polyglot](docs/polyglot.md) and the [SDK guide](docs/sdk.md).

## Where to go next

| I want to... | Read |
|--------------|------|
| Understand actors, supervisors, facets and the dependency map | [docs/actor-system.md](docs/actor-system.md) |
| Learn the core ideas in plain language | [docs/concepts.md](docs/concepts.md) |
| See the whole system design | [docs/architecture.md](docs/architecture.md) |
| Follow a first tutorial | [docs/getting-started.md](docs/getting-started.md) |
| Use the Rust, Python, TypeScript or Go SDK | [docs/sdk.md](docs/sdk.md) |
| Write WASM actors | [docs/polyglot.md](docs/polyglot.md) |
| Make state survive crashes | [docs/durability.md](docs/durability.md) |
| Set up auth and tenants | [docs/security.md](docs/security.md) |
| Run the CLI | [docs/cli.md](docs/cli.md) |
| See what to build (AI agents, pipelines, apps) | [docs/use-cases.md](docs/use-cases.md) |
| Copy a working example | [examples/README.md](examples/README.md) |
| Find a crate | [crates/](crates/) (each has a README) |
| Read the full project context | [PROJECT_CONTEXT.md](PROJECT_CONTEXT.md) |

**For AI agents:** start with [llms.txt](llms.txt) (index of docs and code entry points) and [docs/agents/](docs/agents/) (task recipes). Repository rules for agents are in [CLAUDE.md](CLAUDE.md).

## How it compares

| Framework | Overlap | Main difference |
|-----------|---------|-----------------|
| Erlang/OTP | Supervision trees, GenServer, "let it crash" | PlexSpaces adds durable journaling, TupleSpace and WASM actors in several languages. OTP has a far more mature runtime. |
| Orleans | Virtual actors that activate on demand | PlexSpaces actors are not tied to .NET and can be written in WASM languages. |
| Temporal / Restate | Durable execution and workflows | Durability here is a facet on ordinary actors, not a separate workflow server. |
| wasmCloud | WASM components as the unit of deployment | PlexSpaces adds actor supervision, durable state and TupleSpace on top of WASM. |

## License and contributing

PlexSpaces is licensed under [AGPL-3.0-or-later](LICENSE). Contributions are welcome: read [CLAUDE.md](CLAUDE.md) for the project rules (proto first, tests first, tenant isolation, SDK patterns) and check [PROJECT_TRACKER.md](PROJECT_TRACKER.md) for current work. Use `make` targets, not ad-hoc scripts, for build and test (see [Testing](docs/testing.md)).

- Issues: <https://github.com/bhatti/PlexSpaces/issues>
- Discussions: <https://github.com/bhatti/PlexSpaces/discussions>
- Articles about the design and patterns are linked from the project author's Medium page.

PlexSpaces evolved from JavaNow, the author's late-1990s research framework built on actors, Linda memory and MPI.
