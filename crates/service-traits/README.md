# service-traits — Cross-Crate Trait Definitions

**Purpose**: Canonical home for all cross-crate traits in PlexSpaces. Separating trait definitions from their implementations breaks circular dependencies, allows mock injection in tests, and enforces the separation between *what* (trait) and *how* (implementation).

## Overview

This crate defines the **contract layer** of PlexSpaces. Every trait here has exactly one canonical definition; implementations live in the appropriate feature crate; consumers depend only on this crate's traits, not on concrete implementations.

### Architecture Context

```text
proto (data contracts)
       |
       v
service-traits (this crate — behavior contracts)
       |
       +---> actor (ActorId, MessageSender, ActorService, ActorFactory)
       +---> journaling (JournalStorage)
       +---> node (HealthChecker, HealthReporter, NodeConnectivity)
       +---> channel (ChannelService)
       +---> blob (BlobServiceTrait)
       +---> tuplespace (TupleSpaceProvider)
       +---> wasm-runtime (WasmRuntimeTrait)
       +---> elastic-pool (ElasticPoolService)
       +---> object-registry (ObjectRegistry)
       +---> metrics (MetricsServiceAccess)
```

**Design principle**: No crate in the graph above depends on another at the same or higher level — they all point *down* to `service-traits` for contracts. This eliminates circular dependencies.

## Trait Reference

### Actor Identity & Messaging

| Trait / Type | File | Purpose |
|---|---|---|
| `ActorId` | `actor_id.rs` | Canonical actor identity (name, type, namespace, node). Wraps proto `ActorIdentity`. Use `ActorId::new()` / `ActorId::from_canonical()`. |
| `SpawnedActorRef` | `actor_ref.rs` | Lightweight reference for sending messages to an actor. Not bound to a live mailbox. |
| `MessageSender` | `message_sender.rs` | `tell()` / `ask()` abstractions over actor message delivery. |
| `ActorService` | `actor_service.rs` | Spawn actors, send messages via gRPC or local dispatch, shard-group and link/monitor operations. |
| `ActorFactory` | `actor_service.rs` | Spawn, activate and stop actors on the local node; fails with the typed `ActorFactoryError` (`ClassNotRegistered`, `LimitReached`, `ScopeViolation`, `NotFound`, `Other`). |
| `ActorStateHandle` | `actor_state_handle.rs` | Runtime handle to an actor's live state (used by facets). |
| `ActorStateChecker` | `actor_state_checker.rs` | Query liveness of an actor without sending a message. |

### Service Discovery & Lifecycle

| Trait / Type | File | Purpose |
|---|---|---|
| `ElasticPoolService` | `elastic_pool.rs` | Acquire / release actor instances from an elastic pool. Erlang-style worker pool. |
| `DiscoverQuery`, `DiscoverPage`, `InvalidDiscoverRequest` | `discover_page.rs` | The one mapping of a `DiscoverRequest` to `DiscoverOptions` (`limit = page_size + 1`) and of the rows read back to a `DiscoverResponse` (`has_more`, `next_page_token`), shared by the gRPC object-registry service and the WASM `registry` host function. |
| `DiscoverOptions` | `object_registry.rs` | Discover parameters. `namespaces: Option<Vec<String>>` restricts the query to those namespaces inside every backend (so keyset paging and counts stay exact): `None` filters nothing, `Some(empty)` matches no row and every backend answers it with an empty result without querying (fail closed by construction). |
| `DiscoverCursor`, `ObjectKey`, `InvalidCursor` | `discover_cursor.rs` | Keyset position of an object-registry discover (`DiscoverOptions::cursor`), its opaque page token and tenant-scope check; `MAX_KEY_FIELD_LEN` / `MAX_TOKEN_LEN` bound the key and token sizes. |
| `PoolServiceError` | `elastic_pool.rs` | Typed error for pool operations with `code() -> PoolServiceErrorCode`. |

### Infrastructure

| Trait / Type | File | Purpose |
|---|---|---|
| `HealthChecker` | `health.rs` | Check the health of a single component (async). |
| `HealthReporter` | `health.rs` | Register and query system-wide health status. |
| `HealthCheckContext` | `health.rs` | Context for a health check (component name, timeout, metadata). Re-exported from proto. |
| `HealthCheckError` | `health.rs` | Typed error with `code() -> HealthCheckErrorCode`. |
| `NodeConnectivity` | `node_connectivity.rs` | Connect nodes, list connected peers, disconnect. |
| `NodeShutdown` | `node_shutdown.rs` | Start the node's single-flight shutdown in the background (`SystemService.Shutdown`). A trait because `plexspaces-services` is below `plexspaces-node`; rejected: injected closure, `ServiceLocator` accessor, `ApplicationNode` method. |
| `MetricsServiceAccess` | `metrics.rs` | Expose Prometheus metrics from the actor runtime. |

### Storage & Persistence

| Trait / Type | File | Purpose |
|---|---|---|
| `JournalStorage` | `journal_storage.rs` | Append-only event journal with snapshot support (Erlang-style persistent_term). Tenant-scoped: every data method takes `&RequestContext` first; only the dispatcher's `query_due_reminders` scan is scope-less. Split into `JournalEntryStore`, `CheckpointStore`, `ScopedPurge`, `EventStore` and `ReminderStore`; `JournalStorage` is their blanket-implemented combination. Reminder leasing is part of `ReminderStore`: `claim_due_reminder` and `update_reminder_if_matches` (compare-and-set on the stored fire time in ms) next to `unregister_reminder_if_matches`. |
| `ObjectRegistry` | `object_registry.rs` | Distributed object registration and lookup (key → value, with TTL). |
| `BlobServiceTrait` | `blob_service.rs` | Tenant-scoped blobs: upload, download, delete and metadata by id or by name, paged list with filters, presigned URLs; typed `BlobServiceError`. |

### Communication

| Trait / Type | File | Purpose |
|---|---|---|
| `ChannelService` | re-export of `plexspaces_common::channel_service` | Named channels (queues/pub-sub); every call takes the caller's `RequestContext` and is scoped to its tenant/namespace; typed `ChannelServiceError`. |
| `ProcessGroupError` | `process_group_error.rs` | The error of a process group operation with its proto code (`code()`) and fixed client text (`client_message()`); `ProcessGroupService` implementations return it inside the boxed error and callers downcast to read the code (see [Error codes](../../docs/detailed-design.md#error-codes)). |
| `TupleSpaceProvider` | `tuplespace_provider.rs` | Access the TupleSpace coordination primitive. |
| `OutboundHttpClient` | `outbound_http.rs` | Make outbound HTTP calls (used by actors for external integrations). |

### Execution Environments

| Trait / Type | File | Purpose |
|---|---|---|
| `WasmRuntimeTrait` | `wasm_runtime.rs` | Module management only (load, list, evict, contains); guests are instantiated through the concrete `WasmRuntime::instantiate`. |
| `SideEffectRecorder` | `side_effect.rs` | Capability behind `ActorContext::run`. Two required steps: `claim(name)` returns the journaled outcome or a live `SideEffectStep` token, `record(step, name, type, outcome)` journals the live outcome (`StaleStep` when the token belongs to another message); the provided `run` is built on both. Two calls and an opaque token, not a closure, because a WASM guest cannot hand the host an operation. |

## Usage Patterns

### Depending on service-traits in a new crate

```toml
# Cargo.toml
[dependencies]
plexspaces-service-traits = { path = "../../crates/service-traits" }
```

### Implementing a trait (example: HealthChecker)

```rust
use plexspaces_service_traits::health::{HealthCheckContext, HealthCheckError, HealthChecker};
use async_trait::async_trait;

pub struct DatabaseHealthChecker { db_url: String }

#[async_trait]
impl HealthChecker for DatabaseHealthChecker {
    async fn check(&self, ctx: &HealthCheckContext) -> Result<(), HealthCheckError> {
        // ping database within ctx.timeout
        Ok(())
    }

    fn name(&self) -> &str { "database" }
}
```

### Accepting a trait in a function (dependency injection)

Take the narrow trait you need, not a service locator:

```rust
use plexspaces_service_traits::ActorService;
use std::sync::Arc;

fn new_timer(actor_service: Arc<dyn ActorService>) { /* ... */ }
```

## Crate Dependencies

This crate intentionally has **minimal dependencies** — the workspace crates below (types that appear in trait signatures) and standard async/error utilities:

```
plexspaces-proto     — proto-generated data types used in trait signatures
plexspaces-common    — shared value types
plexspaces-facet     — facet types
plexspaces-keyvalue  — key-value types
plexspaces-tuplespace — tuple-space types
async-trait          — #[async_trait] macro for async trait methods
thiserror            — error type derivation for HealthCheckError, PoolServiceError
```

No crate in the workspace that *implements* a trait defined here should be in this crate's dependency tree.

## References

- [Architecture](../../docs/architecture.md)
- [Detailed Design](../../docs/detailed-design.md)
- [Actor crate](../actor/README.md) — implements ActorService, ActorFactory, MessageSender
- [Node crate](../node/README.md) — implements HealthChecker, NodeConnectivity
