# Recipe: write a request/reply actor (GenServer) in Rust

**Goal:** an actor that keeps a counter and answers `increment` and `get` calls, run inside one Rust binary (an "embedded" app, no server).

**Prerequisites:** Rust toolchain from `rust-toolchain.toml`. Read [rules.md](rules.md) first.

**Copied from:** `examples/rust/embedded/bank_account` (`src/main.rs`, `Cargo.toml`, `.cargo/config.toml`). Handler style is explained in [actor-system.md](../actor-system.md) section 1.

## Steps

1. Copy the project skeleton.

```bash
cp -R examples/rust/embedded/bank_account examples/rust/embedded/my_counter
cd examples/rust/embedded/my_counter
rm -f README.md Cargo.lock    # they belong to bank_account; keep my_counter local, do not commit it
```

2. In `Cargo.toml` set `name = "my_counter"` (twice: `[package]` and `[[bin]]`). Keep `[workspace]`. Remove the `plexspaces-journaling` line (only durable actors need it); keep `serde`, `serde_json` and `tokio`. Keep `.cargo/config.toml` (`target-dir = "../../../../target"`): all examples share one build directory.

3. Replace `src/main.rs`:

```rust
// SPDX-License-Identifier: AGPL-3.0-or-later
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn, ActorContext, BehaviorError,
    GenServerRef, Message, NodeBuilder, RequestContext, RequestContextExt, Value,
};
use serde::Deserialize;

#[gen_server_actor]
struct Counter {
    count: i64,
}

#[plexspaces_handlers(gen_server)]
impl Counter {
    // The string is the operation name callers send.
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &ActorContext, msg: &Message)
        -> Result<Value, BehaviorError> {
        #[derive(Deserialize)]
        struct Req { amount: Option<i64> }
        let req: Req = serde_json::from_slice(&msg.payload)
            .unwrap_or(Req { amount: None });
        self.count += req.amount.unwrap_or(1);
        Ok(json!({ "count": self.count }))
    }

    #[handler("get")]
    async fn get(&mut self, _ctx: &ActorContext, _msg: &Message)
        -> Result<Value, BehaviorError> {
        Ok(json!({ "count": self.count }))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One node, no clustering. build_started() returns Arc<Node> (no `?`).
    let node = NodeBuilder::new("counter-node")
        .with_clustering_enabled(false)
        .build_started()
        .await;
    // Tenant and namespace scope every call. Never RequestContext::system_admin() here.
    let ctx = RequestContext::new_without_auth("demo-tenant".into(), "demo".into());

    let actor_ref = spawn(&ctx, node.service_locator(), "counter-1", "demo",
                          Counter { count: 0 }).await?;
    let counter = GenServerRef::new(actor_ref);

    let _: Value = counter.call(&ctx, "increment", &json!({ "amount": 5 })).await?;
    let reply: Value = counter.call(&ctx, "get", &json!({})).await?;
    println!("count = {}", reply["count"]);
    assert_eq!(reply["count"], 5);

    node.shutdown(std::time::Duration::from_secs(5)).await?;
    Ok(())
}
```

4. Fire-and-forget instead of request/reply: mark the handler `#[handler("reset", cast)]`, return `Result<(), BehaviorError>`, and call `counter.cast(&ctx, "reset", &json!({})).await?`.

## Verify it worked

```bash
cargo run
```

Expected last lines: `count = 5`, and exit code 0 (the `assert_eq!` passes).

## Common errors

| Error | Cause | Fix |
|---|---|---|
| `NodeBuilder::new` takes 1 argument | Node id goes in `new` | `NodeBuilder::new("id")`; there is no `.with_node_id()` |
| `build_started().await?` fails to compile | It returns `Arc<Node>`, not a `Result` | Remove the `?` |
| Handler never runs, "unknown operation" | Handler name differs from the operation string | Match `#[handler("get")]` with `call(&ctx, "get", ..)` |
| Compile error about missing `serde` | Not in `Cargo.toml` | Keep `serde` and `serde_json` from the copied file |
| `Invalid actor name` | Name has a space or starts with `-` | Use letters, digits, `-`, `_`; at most 128 chars |
| Tenant or namespace error | Namespace in `spawn` differs from the context | Use the same namespace string (`"demo"`) in both |

## Next

[spawn-and-supervise.md](spawn-and-supervise.md) to restart crashed actors, [durable-actor.md](durable-actor.md) to keep state, [test-an-actor.md](test-an-actor.md).
