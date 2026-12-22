# Recipe: spawn actors and restart them when they crash

**Goal:** start actors, put them under a supervisor, and watch the supervisor restart one that fails.

**Prerequisites:** [write-a-genserver.md](write-a-genserver.md) (you have a working actor) and [rules.md](rules.md).

**Copied from:** `examples/rust/embedded/realtime_stream_processor/src/main.rs` (Rust supervisor, restart events) and `examples/rust/apps/calculator/app-config.toml` (declarative tree). Theory: [actor-system.md](../actor-system.md) sections 5 and 6.

## Spawn: three helpers

```rust
use plexspaces_sdk::{spawn, spawn_with_facets, spawn_with_storage};
let r = spawn(&ctx, node.service_locator(), "name", "ns", MyActor::new()).await?;                       // facets from the annotation
let r = spawn_with_facets(&ctx, node.service_locator(), "name", "ns", MyActor::new(), facets).await?;  // you pass facets
let r = spawn_with_storage(&ctx, node.service_locator(), "name", "ns", MyActor::new(), storage).await?; // durable
```

## Option A: declarative tree (works for any language)

Put this in `app-config.toml` of a deployed application. The node starts and restarts the children.

```toml
[supervisor]
strategy = "one_for_one"          # or one_for_all, rest_for_one
max_restarts = 10                 # allowed within the window below
max_restart_window_seconds = 60

[[supervisor.children]]
name = "calculator"
actor_type = "calculator_wasm"   # must equal the name your actor registers (see the language recipes)
restart = "permanent"             # permanent | transient | temporary
shutdown_timeout_seconds = 10
behavior_kind = "GenServer"
```

Strategy in one line: `one_for_one` restarts only the failed child; `one_for_all` restarts all; `rest_for_one` restarts it and the ones started after it. Past `max_restarts` the supervisor gives up and tells its parent. All keys: [wasm-deployment.md](../wasm-deployment.md#app-configtoml-keys).

## Option B: supervisor in Rust code

Add to `Cargo.toml`: `plexspaces-actor`, `plexspaces-proto`, `plexspaces-node` (path deps, same as the example).

```rust
// `Counter` is the actor from write-a-genserver.md; `node` and `ctx` as in that recipe.
use plexspaces_actor::child_spec::{ChildSpec, ProtoRestartPolicy, StartFn, StartedChild};
use plexspaces_actor::supervisor::{SupervisionStrategy, Supervisor};
use plexspaces_actor::{ActorBuilder, ActorError, ActorId, RequestContextExt, ServiceLocator as _};
use plexspaces_proto::supervision::v1::SupervisorEventType;

let locator = node.service_locator();
let node_id = locator.actor_registry().await.ok_or("no registry")?.local_node_id().to_string();
let facet_registry = locator.get_facet_registry().await.ok_or("no facets")?.inner_clone();
let registry = locator.actor_registry().await.ok_or("no registry")?;

// The supervisor id must differ from every child name.
let sup_id = ActorId::new("pool-supervisor", "supervisor", ctx.namespace(), &node_id)?;
let (supervisor, mut events) = Supervisor::new(
    sup_id,
    SupervisionStrategy::OneForOne { max_restarts: 5, within_seconds: 60 },
    registry, facet_registry,
);

// The start function builds a NEW actor each time; the supervisor calls it on every restart.
let child_id = ActorId::new("worker-1", "counter", ctx.namespace(), &node_id)?;
let (loc, c) = (locator.clone(), ctx.clone());
let (nid, name) = (node_id.clone(), "worker-1".to_string());
let start_fn: StartFn = std::sync::Arc::new(move || {
    let (loc, c, nid, name) = (loc.clone(), c.clone(), nid.clone(), name.clone());
    Box::pin(async move {
        let actor = ActorBuilder::new(Box::new(Counter { count: 0 }))
            .with_name(&name)
            .with_namespace(c.namespace().to_string())
            .with_tenant_id(c.tenant_id().to_string())
            .build(loc, &nid).await
            .map_err(|e| ActorError::InvalidState(e.to_string()))?;
        Ok(StartedChild::Worker { actor: Box::new(actor) })
    })
});
supervisor.add_child(
    ChildSpec::worker(child_id, start_fn).with_restart(ProtoRestartPolicy::RestartPolicyPermanent),
).await?;
```

Watch events and force a failure (the example does the same to demo restarts):

```rust
while let Some(e) = events.recv().await {
    if e.event_type == SupervisorEventType::SupervisorEventChildRestarted as i32 { break; }
}
```

`supervisor.handle_failure(&child_id, "simulated crash".to_string(), None).await?` simulates a crash. The `StreamProcessor` actor in the example is a `#[gen_server_actor]` like `Counter`.

## Monitor and link (optional)

Monitor = one-way "tell me when it ends" (you get `__DOWN__`). Link = both ways (`__EXIT__`, the other side stops too unless it traps exits). Details: [actor-system.md](../actor-system.md) section 6.

## Verify it worked

```bash
cd examples/rust/embedded/realtime_stream_processor && cargo run
```

Look for `Processor failed:` followed by `Processor restarted:` in the output.

## Common errors

| Error | Cause | Fix |
|---|---|---|
| Child never restarts | Policy is `temporary`, or `transient` after a normal exit | Use `permanent` |
| `MaxRestartsExceeded` | More than `max_restarts` in the window | Fix the crash cause, or raise the budget |
| Supervisor id clash | Supervisor id reused as a child name | Give it a different name |
| App deploy rejected, unknown key | `app-config.toml` is strict | Check key names in the keys table |
