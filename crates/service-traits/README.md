# plexspaces-service-traits

The traits and small shared types that several PlexSpaces crates need, kept *below*
`plexspaces-actor` so leaf crates can use them without depending on the actor crate.
This is how the workspace avoids dependency cycles.

Read first: [Actor system](../../docs/actor-system.md) (the dependency map),
[Architecture](../../docs/architecture.md).

## Why it exists

`actor` needs `journaling`, `channel` and the services; those need to call back into actors
(spawn, send, check liveness). If they depended on `actor` directly, the build graph would loop.
Instead each crate depends on a trait defined here, and `actor`/`node`/`services` implement it.

```mermaid
flowchart TD
    proto[proto + common] --> st[service-traits<br/>traits only]
    st --> journaling
    st --> channel
    st --> actor
    journaling --> actor
    channel --> actor
    actor -. implements ActorFactory,<br/>MessageSender .-> st
    actor --> services
    services --> node
    node -. implements NodeShutdown .-> st
    services -. implements NodeConnectivity,<br/>ProcessGroupService, ActorService .-> st
```

Dependencies (see `Cargo.toml`): `proto`, `common`, `facet`, `keyvalue`, `tuplespace` plus
async/error utilities. Almost no logic lives here: only `ActorId` validation and small helpers.

## What is in it

| Group | Items | Implemented by |
|---|---|---|
| Identity | `ActorId` (canonical `name//type::namespace@node`), `SpawnedActorRef` | here |
| Actors | `ActorFactory`, `MessageSender`, `ActorStateHandle`, `ActorStateChecker` | `actor` |
| Actor operations | `ActorService` | `services` (gRPC), `journaling` (channel-backed) |
| Transport | `ActorTransportClient`, `NodeTransportClient` (WebSocket first, gRPC fallback) | `actor`, `node` |
| Storage | `JournalStorage` (tenant-scoped, split into entry/checkpoint/event/reminder stores) | `journaling` |
| Storage | `IdempotencyStore` | `channel` |
| Storage | `ObjectRegistry` + `DiscoverCursor`/`DiscoverPage` | `actor` |
| Durability | `SideEffectRecorder` (behind `ctx.run`) | `journaling` |
| Node health | `HealthChecker`, `HealthReporter` | `node`, `actor` |
| Node | `NodeShutdown` | `node` |
| Node | `NodeConnectivity`, `MetricsServiceAccess`, `ServiceLinkAccess` | `services` |
| Messaging | `ProcessGroupService`, `ProcessGroupError`, `PublishOutcome` | `services` |
| Runtimes | `WasmRuntimeTrait` (module management only), `ElasticPoolService` | `wasm-runtime`, `elastic-pool` |

### Re-exports (defined elsewhere)

Defined once in the lower crate; this crate only re-exports them (no duplicate definitions):

- `ChannelService`, `ChannelServiceError`, `MessageStream` → `plexspaces-common::channel_service`
- `BlobServiceTrait`, `BlobServiceError` → `plexspaces-common::blob`
- `ElasticPoolService`, `PoolServiceError`, outbound HTTP types → `plexspaces-common`
- `TupleSpaceProvider`, `TupleSpaceFactory` → `plexspaces-tuplespace`

## Using it

Take the narrow trait you need, not the service locator:

```rust
use plexspaces_service_traits::ActorService;
use std::sync::Arc;

fn new_timer(actor_service: Arc<dyn ActorService>) { /* ... */ }
```

Add a new cross-crate trait here only when two crates would otherwise form a cycle. Anything
used by one crate stays in that crate.

## Related

- [Services](../../docs/services.md), [Durability](../../docs/durability.md)
- Implementations: [`actor`](../actor/README.md), `journaling`, `channel`, `node`
