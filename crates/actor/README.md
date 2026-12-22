# plexspaces-actor

The actor runtime: actors, mailboxes-in-use, behaviors, supervision, facets, the actor registry
and the object registry. This is the largest and most connected crate. Read
[Actor system](../../docs/actor-system.md) first; this page is only a map of the source.

## What an actor is here

An `Actor` owns a mailbox and a behavior. Messages are processed one at a time, so actor state
needs no locks. You talk to an actor through an `ActorRef` (local, routed or remote; the code is
the same). `tell` is fire-and-forget; `ask` waits for a reply matched by correlation id.
Facets add capabilities (durability, timers, metrics...) around the behavior.

```mermaid
flowchart LR
    caller -->|tell / ask| ref[ActorRef]
    ref -->|local| mb[Mailbox]
    ref -->|remote| tc[ActorTransportClient<br/>gRPC / WebSocket]
    mb --> inst[ActorInstance<br/>message loop + facets]
    inst --> beh[Behavior<br/>GenServer / GenEvent /<br/>GenStateMachine / Workflow]
    sup[Supervisor] -. restarts .-> inst
    reg[ActorRegistry] --- ref
```

## Where things live (`src/`)

| Path | What it holds |
|---|---|
| `actor_instance/` | the running actor: lifecycle, message loop, facet hooks |
| `behavior/`, `behavior_factory.rs` | GenServer, GenEvent, GenStateMachine, Workflow |
| `actor_ref/`, `typed_refs/`, `pending_asks.rs` | refs and the `ask` reply table |
| `actor_context.rs` | what a handler can do (`ActorContext`) |
| `actor_registry/` | local lookup, routing, `tell_reliable` |
| `actor_factory_impl/`, `builder/`, `child_spec.rs` | spawning and specs |
| `supervisor/` | strategies, restart intensity, child specs |
| `actor_monitor/` | links, monitors, exit signals |
| `facet_factories/` | build facets by name from config |
| `object_registry/` | cluster-wide object lookup and heartbeats |
| `virtual_actor_manager/` | activate on demand, passivate when idle |
| `process_groups/`, `parallel.rs` | groups, shard groups, collectives (pure helpers) |
| `health/`, `metrics_*`, `prometheus_text.rs` | health checks and metrics |
| `service_locator_trait.rs` | `ServiceLocator` trait (implemented in `plexspaces-services`) |

## Dependencies

Depends on `service-traits`, `proto`, `common`, `facet`, `channel`, `keyvalue`, `tuplespace`
and `journaling`. It does **not** depend on `services` or `node`; they depend on it and reach
back through `service-traits` and `ServiceLocator`. See the dependency map in
[Actor system](../../docs/actor-system.md).

Features: `sql-backend`, `ddb-backend`, `test-support` (in-memory test helpers; enable it as a
dev-dependency).

## Using it

Application code should use the SDK helpers (`spawn`, `spawn_with_facets`, `call_message`,
`cast_message`) from `plexspaces-sdk`, not this crate directly. See
[SDK](../../docs/sdk.md) and the recipes in [docs/agents](../../docs/agents/README.md).

## Gotchas

- `tell`/`ask` take `&RequestContext`; use `new_without_auth(tenant, ns)`, never a system scope.
- An `ask` creates no actor: it parks a reply slot in `PendingAsks` keyed by correlation id.
- Facets run in priority order on the way in and reverse order on the way out.

Tests: `cargo test -p plexspaces-actor --lib`.

## Related

[Concepts](../../docs/concepts.md), [Architecture](../../docs/architecture.md),
[Durability](../../docs/durability.md), [`service-traits`](../service-traits/README.md).
