# plexspaces-sdk (Rust)

Annotations, spawn helpers and clients for writing PlexSpaces actors in Rust, native or compiled to WASM. One `use plexspaces_sdk::...` re-exports what an app needs (`ActorRef`, `ActorContext`, `Message`, `NodeBuilder`, `RequestContext`, `json`, `Value`). Full guide: [docs/sdk.md](../../../docs/sdk.md). Concepts: [concepts](../../../docs/concepts.md), runtime: [actor-system](../../../docs/actor-system.md).

## First actor

```rust
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn, ActorContext, BehaviorError,
    GenServerRef, Message, NodeBuilder, RequestContext, Value,
};

#[gen_server_actor]
struct Counter { count: i64 }

#[plexspaces_handlers(gen_server)]
impl Counter {
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<Value, BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }
}

// In main:
let node = NodeBuilder::new("node-1").with_clustering_enabled(false).build_started().await;
let ctx = RequestContext::new_without_auth("acme".into(), "demo".into());
let actor_ref = spawn(&ctx, node.service_locator(), "c1", "demo", Counter { count: 0 }).await?;
let counter = GenServerRef::new(actor_ref);
let reply: Value = counter.call(&ctx, "increment", &json!({})).await?;
```

A complete runnable version (with a durable actor) is `examples/rust/embedded/bank_account`. Cargo dependencies and the `plexspaces-actor` requirement: [docs/sdk.md](../../../docs/sdk.md#installing-sdks).

## What is in the crate

| Area | Items | Notes |
|---|---|---|
| Annotations | `gen_server_actor`, `event_actor`, `fsm_actor`, `workflow_actor`, `actor`, `handler`, `plexspaces_handlers`, ... | Defined in [plexspaces-sdk-macros](../plexspaces-sdk-macros/README.md) |
| Spawn | `spawn`, `spawn_with_facets`, `spawn_with_storage`, `spawn_gen_server`, `spawn_fsm_actor`, `spawn_event_actor`, `spawn_workflow_actor`, `spawn_with_behavior_type` | All take `&RequestContext` first, then `node.service_locator()`; `spawn_with_behavior_type` takes a behavior type name and no actor |
| Messages | `call_message`, `cast_message`, typed refs (`GenServerRef`, ...) | `tell` and `ask` take `&ctx` |
| Reliable send | `tell_reliable`, `outbox_limiter`, `OutboxRelay` | Outbox with retries |
| Clients | `NodeClient`, `WsThinClient`, `ServiceHttpClient`, `ElasticPoolClient`, task client | gRPC clients use `GrpcClientConfig` (TLS, bearer token) |
| Coordination | `shard_group`, `parallel` (scatter/gather, reduce, barrier), `leader_worker` | Shard groups broadcast one query to all shards |
| WASM helpers | `simple_actor` (`kv_get_json`, `incr_counter`, `pg_first`, durability) | For `default-features = false` builds |

```mermaid
flowchart LR
    A["Your actor + macros"] --> B["spawn helpers"]
    B --> C["Node / ServiceLocator"]
    D["NodeClient, WsThinClient"] --> C
    C --> E["actor, journaling, channel crates"]
```

## Facets and spawn

`#[gen_server_actor(facets = [...])]` only declares names. `spawn` attaches `timer`, `virtual_actor` and `rbac`; `spawn_with_storage` also attaches `durability` and `reminder`; any other name is silently ignored, so build other facets yourself and use `spawn_with_facets`.

`roles = ["operator"]` (next to or instead of `facets`) says that only a verified user holding one of the roles may message the actor: it is sugar for the `rbac` facet, enforced by the node ([security](../../../docs/security.md#actor-roles-the-rbac-facet)). WASM guests in Python, Go and TypeScript declare the facet in `app-config.toml` instead.

## Features

`native` (node, tokio, journaling, channel) and `grpc` are on by default. `client` alone (`default-features = false, features = ["client"]`) gives `NodeClient`, `GrpcClientConfig` and `WsThinClient` without linking a node; see [embedding](../../../docs/embedding.md). A WASM actor uses `default-features = false` (no node, no tokio); see `examples/rust/apps/calculator/Cargo.toml`.

## Rules

- Never use `RequestContext::system_admin()` in app code; use `RequestContext::new_without_auth(tenant, namespace)`.
- Build messages with `call_message` / `cast_message`; do not construct `Message` by hand.
- `:memory:` journals are for demos; use file SQLite or PostgreSQL in production.

## Tests

`cargo test -p plexspaces-sdk`; contract tests are in `tests/`. Recipes: [write-a-genserver](../../../docs/agents/write-a-genserver.md), [test-an-actor](../../../docs/agents/test-an-actor.md).

Dependencies: `plexspaces-actor`, `-node`, `-journaling`, `-workflow`, `-channel`, `-facet`, `-common`, `-proto`. License: AGPL-3.0-or-later.
