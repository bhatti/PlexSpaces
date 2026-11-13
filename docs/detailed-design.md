# Detailed Design

This document provides detailed information about PlexSpaces abstractions, components, and implementation details.

> **📖 For comprehensive actor system documentation**, see [Actor System Guide](actor-system.md) which covers the unified actor system, supervision trees, applications, facets, behaviors, lifecycle, linking/monitoring, and observability in detail.

## Table of Contents

1. [Actors](#actors)
2. [Behaviors](#behaviors)
3. [Facets](#facets)
4. [Object Store (Blob Store)](#object-store-blob-store)
5. [TupleSpace](#tuplespace)
6. [Elastic pool](#elastic-pool)
7. [Workflows](#workflows)
8. [Object Registry Listings and Dashboard Visibility](#object-registry-listings-and-dashboard-visibility)
9. [Paging](#paging)
10. [Journaling](#journaling)
11. [Supervision](#supervision)
12. [Observability](#observability)
13. [WASM Runtime & SDKs](#wasm-runtime--sdks)
14. [Database Models and ER Diagram](#database-models-and-er-diagram)

## Actors

### Actor Model

Actors are the fundamental unit of computation in PlexSpaces:

- **Stateful**: Each actor maintains private state
- **Sequential**: Messages processed one at a time
- **Isolated**: No shared state between actors
- **Location-Transparent**: Work the same locally or remotely

### Actor Lifecycle

```mermaid
stateDiagram-v2
    [*] --> Creating: spawn_actor()
    Creating --> Inactive: Initialized (VirtualActor)
    Creating --> Active: Initialized (Regular)
    Inactive --> Active: First Message (Auto-activate)
    Active --> Inactive: Idle Timeout (VirtualActor)
    Active --> Terminated: stop()
    Active --> Failed: Panic/Error
    Failed --> Active: Restart (Supervisor)
    Terminated --> [*]
    
    style Creating fill:#fbbf24,stroke:#f59e0b,stroke-width:3px,color:#000
    style Inactive fill:#3b82f6,stroke:#60a5fa,stroke-width:3px,color:#fff
    style Active fill:#10b981,stroke:#34d399,stroke-width:3px,color:#000
    style Terminated fill:#6b7280,stroke:#9ca3af,stroke-width:3px,color:#fff
    style Failed fill:#ef4444,stroke:#f87171,stroke-width:3px,color:#fff
```

**States**:
- **Creating**: Actor is being initialized
- **Inactive**: Actor is inactive (virtual actors)
- **Active**: Actor is processing messages
- **Terminated**: Actor has stopped gracefully
- **Failed**: Actor has crashed with error

### ActorRef

Lightweight, location-transparent handle to an actor. For local actors it can also carry
framework-only lifecycle/state access used by the runtime; remote refs never expose that local
state handle.

```rust
pub struct ActorRef {
    actor_id: ActorId,
    namespace: String,      // Source of truth for namespace (from app/actor)
    location: ActorLocation,
    service_locator: Arc<ServiceLocator>,
}
```

### Actor ID Format

Actor IDs follow a standardized format for consistency and proto-first design:

**Format**: `{id}//{actor_type}::{namespace}@{node_id}`

**Components**:
- `id`: Base actor identifier (can be ULID, client-provided, or empty)
- `actor_type`: Actor type from proto (required, e.g., "read-state-tracker", "GenServer")
- `namespace`: Optional namespace for multi-tenancy
- `node_id`: Node identifier (required)

**Delimiters**:
- `//`: Separates base ID from actor_type (allows client-provided IDs with slashes)
- `::`: Separates actor_type from namespace (allows actor_type with colons)
- `@`: Separates namespace from node_id (standard format)

**Examples**:
- `user-123//read-state-tracker::orbit-read-state-ts@node-1` (full canonical format)
- `ask_01HXYZ...//temp_sender::default@node-1` (temporary sender actor)
- `counter//gen_server::default@node-1` (regular actor)

**Factory Methods**:
```rust
use plexspaces_actor::ActorId;

let actor_id = ActorId::new(
    "user-123",
    "read-state-tracker",
    "orbit-read-state-ts",
    "node-1",
)?;

let parsed = ActorId::from_canonical(actor_id.as_str())?;
assert_eq!(parsed.name(), "user-123");
assert_eq!(parsed.actor_type(), "read-state-tracker");
assert_eq!(parsed.namespace(), "orbit-read-state-ts");
assert_eq!(parsed.node_id(), "node-1");
```

**Features**:
- Cloneable and Send + Sync
- Automatic routing (local vs remote)
- Efficient gRPC client caching
- Correlation ID tracking for replies
- **Namespace storage**: Source of truth for sub-tenant isolation

**Multi-tenancy Methods**:
```rust
// Get actor's namespace
let ns = actor_ref.namespace();

// The caller's RequestContext (tenant from auth) is passed to every send; the ActorRef
// refuses a caller from another tenant, whatever the actor's visibility.
actor_ref.tell(&ctx, message).await?;
```

**Design Philosophy**:
- **Tenant-id**: NOT stored in ActorRef. Comes from auth (the verified JWT) at request time.
- **Namespace**: Stored in ActorRef. Source of truth is application (if deployed) or actor creation.

### Message Passing

#### Tell (Fire-and-Forget)

```rust
actor_ref.tell(message).await?;
```

#### Ask (Request-Reply)

```rust
let reply = actor_ref.ask(request, Duration::from_secs(5)).await?;
```

**Implementation**:
- Uses correlation IDs for reply matching
- Timeout handling
- Automatic routing via gRPC for remote actors

#### ActorRegistry as Routing Authority

All message routing logic is centralized in `ActorRegistry` (`crates/actor/src/actor_registry/`) to ensure consistency and enable parallel operations.

**Key Functions**:

- **`ActorId::new(name, actor_type, namespace, node_id)`**: Constructs validated actor IDs
- **`ActorId::from_canonical(actor_id)`**: Restores a structured ID at string boundaries
- **`ActorId::is_on_node(node_id)`**: Determines locality by comparing node_id suffix
- **`ActorRegistry::tell(ctx, actor_id, message)`**: Routes fire-and-forget; local or remote via ActorService gRPC
- **`ActorRegistry::ask(ctx, actor_id, message, timeout)`**: Request-reply with temp sender + ReplyWaiter
- **`ActorRegistry::ask_with_sender(ctx, actor_id, message, timeout, temp_sender_id, correlation_id)`**: Ask with caller-supplied temp sender for fanout
- **`ActorRegistry::tell_reliable(ctx, actor_id, message, outbox_channel)`**: Store-and-forward tell — tries direct delivery first, falls back to an outbox channel on failure. Returns `Ok(true)` for direct delivery, `Ok(false)` for outbox fallback. SDK wrapper: `plexspaces_sdk::tell_reliable()`

**Design Principles**:

1. **Single Authority**: All routing goes through `ActorRegistry`
2. **RequestContext First**: All functions take `&RequestContext` for tenant/namespace isolation
3. **Locality via ActorId**: `is_on_node()` compares node_id; registry lookup handles aliased local actors
4. **No Cyclic Dependencies**: ActorRegistry doesn't depend on ActorRef

**Parallel Operations**:

`ask_with_sender()` enables shard-group fanout with a shared temporary sender:

```rust
let temp_sender_id = ActorId::temporary_sender(&base_corr, namespace, &node_id)?;
actor_factory.create_temporary_sender(ctx, temp_sender_id.clone(), base_corr, expires_at).await?;

// Send all asks asynchronously with shared temp sender
let futures: Vec<_> = shard_ids.iter().map(|shard_id| {
    let correlation_id = Ulid::new().to_string();
    registry.ask_with_sender(ctx, shard_id, message.clone(), timeout, temp_sender_id.clone(), correlation_id)
}).collect();

// Await all replies in parallel
let results = join_all(futures).await;
```

**Observability**:

Routing is instrumented per tenant and per target namespace; the actor id is never a label:
- `plexspaces_actor_messages_routed_total` / `plexspaces_actor_message_routing_duration_seconds` - Routed messages and their delivery latency (`tenant_id`, `namespace`)
- `plexspaces_actor_messages_failed_total{reason}` - Failed deliveries by closed reason (`actor_not_found`, `mailbox_full`, `send_failed`, ...)
- `plexspaces_actor_registry_tell_total{outcome}` - Registry-level tells (`ok` / `error`)
- `plexspaces_actor_ref_ask_total{outcome}` and `plexspaces_actor_ask_errors_total{reason}` - Asks and why they failed (`dispatch`, `channel_closed`, `timeout`)
- `plexspaces_actor_tell_reliable_total{outcome}` - Store-and-forward tells (`direct`, `outbox`, `failed`)

The `namespace` label is the namespace of the target actor, and only scopes that have a registered
actor get their own series (at most 2048); traffic for any other scope is counted under
`tenant_id="__other__"`, `namespace="__other__"`. See [Metrics](metrics.md).

**Tenant and Namespace Propagation**:

All routing functions accept `RequestContext` as the first parameter, ensuring proper tenant/namespace isolation. Tenant identity comes from authenticated request context, while namespace follows the actor/application scope carried through `ActorRef` and `RequestContext`.

**Namespace grant on the `RequestContext`**:

`RequestContext` (proto `common.proto`) carries `allowed_namespaces` (field 12), the namespaces of its tenant the caller may reach, stamped by the auth layers from the verified token as the `x-allowed-namespaces` header and read once by `request_context_from_grpc_metadata`. `RequestContextExt::authorize_namespace(ns)` is the one decision: contexts with `auth_enabled == false` and the system scope are unrestricted, an admin reaches every namespace of its own tenant (including the empty one), a held `"*"` (wildcard token or a delegated node call) covers every namespace including the empty one, anyone else needs a non-empty `ns` that is listed; an absent or empty grant reaches nothing. `RequestContextExt::from_auth(skeleton, auth_enabled, default_tenant_id)` takes the identity as a proto `RequestContext` skeleton and applies the rule to the final non-empty namespace, so a client `namespace` label cannot reach what the header could not; an empty namespace builds a context and is decided by the service. `RequestContextExt::derive_in_namespace(ns)` authorizes `ns` and returns the caller's context in `ns` keeping `auth_enabled` and the grant: every context derived from a request for another namespace is built this way (a `new_without_auth` context is unrestricted by definition and must not be derived from a caller). The refusal is `RequestContextError::NamespaceNotAllowed` (proto `RequestContextErrorCode.REQUEST_CONTEXT_ERROR_NAMESPACE_NOT_ALLOWED`), which services turn into gRPC `PermissionDenied` with `plexspaces_actor::request_context_status(&error, FallbackStatus, prefix)` (the enum keeps each service's own status for the other failures; HTTP 403 on the HTTP surfaces). The ActorService and ProcessGroup service authorize through one chokepoint each (the final context namespace, so a restricted caller must name its namespace) plus `authorize`/`authorize_embedded` (`plexspaces_actor::grpc_request_context`, with `authorized_request_context` as the shared chokepoint builder) for every other namespace a request carries: body fields, canonical actor ids and link/monitor operands, member ids, and the `sender_id`/`reply_to` of user-sent messages; an id with `//`, `::` or `@` that does not parse is `InvalidArgument`; a refused spawn batch spawns nothing. Every request an auth layer processes carries the request extension `AuthLayerApplied { auth_enabled }` (inserted by the gRPC layer on all its paths and by the HTTP-to-gRPC bridge builder, removed from arriving requests first); the context readers combine it with the node's own switch and fail closed for a request without it on a node that authenticates, and the scheduler, which has no service locator, reads only the marker (see [Security](security.md#namespace-authorization)). The service-link reads (`GetServiceLink`, `ListServiceLinks`, and the dashboard through `ServiceLinkAccess::list_links`) show everyone but the system scope only an allow-listed view of a link (name, transport, `base_url` without userinfo and query, publish flag, policy template, `allowed_tenants` as at most the caller's own tenant); `base_url` is checked for secrets where a link enters the node (`plexspaces_common::validate_service_link_base_url`). The scheduler keys a request by `(tenant_id, namespace, request_id)` (a duplicate is `ALREADY_EXISTS`), `UndeployApplication` authorizes every running dependent it would stop before it stops any, and `DeployApplication` scopes the module to the application id. The grant never travels in `apply_request_context_to_grpc_metadata`: a receiving node's layer stamps `*` for a delegated node call. See [Security: namespace authorization](security.md#namespace-authorization).

**Hash-Based Sharding**:

For shard groups (data-parallel actors), routing uses hash-based partitioning:

```rust
// Hash-based routing: partition key → shard_id
fn route_to_shard(key: &str, shard_count: usize) -> usize {
    let hash = key.bytes().fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64));
    (hash % shard_count as u64) as usize
}

// Route event to shard based on user_id
let shard_id = route_to_shard(&event.user_id, shard_count);
shards[shard_id].cast("track_event", &event_data).await?;
```

**Scatter-Gather Pattern**:

Query all shards in parallel and aggregate results:

```rust
// Query all shards in parallel using GenServerRef.call()
let mut query_futures = Vec::new();
for shard in &shards {
    query_futures.push(shard.call::<_, ShardMetrics>("get_metrics", &json!({})));
}

// Collect and aggregate results
let results: Vec<Result<ShardMetrics, _>> = futures::future::join_all(query_futures).await;
let total: u64 = results.iter().map(|r| r.as_ref().map(|m| m.total).unwrap_or(0)).sum();
```

**See Also**: 
- [Message Routing Design](message-routing.md) - Comprehensive documentation of routing patterns and implementation details
- [Event Analytics Example](../examples/rust/embedded/event_analytics/) - Complete shard groups demonstration with hash-based routing

## Behaviors

**All behaviors are defined in `crates/actor/src/behavior/` (`mod.rs` re-exports them).** The base actor contract is `plexspaces_actor::Actor` (in `crates/actor`). Handler dispatching follows the Python SDK: **call** = request-reply (GET/ask), **cast** = fire-and-forget (POST/tell). **GenServer uses call by default** (routes `MessageType::Call` → `handle_request()` with reply expected).

See [crates/actor/README.md](../crates/actor/README.md) for the actor crate documentation; behavior tests live next to each behavior in `crates/actor/src/behavior/`.

### Behavior Types Summary

| BehaviorType | Trait | SDK Annotation | Use Case | Default Invocation |
|--------------|-------|----------------|----------|-------------------|
| `GenServer` | `GenServer` | `#[gen_server_actor]` | Request-reply actors | call |
| `GenEvent` | `EventHandler` | `#[event_actor]` | Fire-and-forget events | cast |
| `GenStateMachine` | `StateHandler<S,E>` | `#[fsm_actor]` | State machine workflows | call |
| `Workflow` | `Workflow` | `#[workflow_actor]` | Durable orchestrations | call |
| `Custom(name)` | `Actor` | `#[actor]` | User-defined behavior | varies |

### GenServer

Request/reply (OTP-style). Trait: `plexspaces_actor::GenServer`. Implements `handle_request(ctx, msg)`; dispatches Call → handle_request (reply expected), Cast → handle_request (optional reply).

**Location**: `crates/actor/src/behavior/genserver.rs`

**Error Reply Semantics (Erlang/Orleans model)**:

When a GenServer handler returns `Err(BehaviorError)`, the framework sends an immediate **error reply** (`message_type: "error_reply"`) to the caller rather than letting the caller time out. The actor itself survives and continues processing subsequent messages. This matches:
- **Erlang gen_server**: `handle_call` failure → caller gets `{error, Reason}`, process continues (or restarts via supervisor)
- **Orleans**: grain method throws → caller's `Task` faults immediately, grain remains active
- **Akka**: `StatusReply.error()` → caller gets immediate failure, actor survives

The error reply carries a JSON payload `{"error": "<message>", "success": false}`. On the receiving side:
- **Local calls** (`ask`): The `ReplyWaiter` resolves with the error reply message (callers check `message_type == "error_reply"`)
- **Remote calls** (gRPC): The `AskReplyResponse` returns `success: false` with `error_message` populated; the ActorService reconstructs the reply with `message_type: "error_reply"`
- **Scatter-gather**: Error replies from individual shards are classified as shard failures, contributing to partial-failure tolerance

The `send_reply` method has an idempotency guard (AtomicBool) ensuring exactly one reply per message cycle — the error reply path and normal reply path cannot both fire.

**SDK Usage**:
```rust
#[gen_server_actor]
struct MyActor { ... }

#[plexspaces_handlers]
impl MyActor {
    #[handler("operation")]  // defaults to call semantics
    async fn handle_op(&mut self, ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> { ... }
}
```

### GenEvent

Fire-and-forget event handling. `GenEventBehavior` + `EventHandler` trait. No reply.

**Location**: `crates/actor/src/behavior/genevent.rs`

**SDK Usage**:
```rust
#[event_actor]
struct AuditLogger { ... }

#[plexspaces_handlers(event)]
impl AuditLogger {
    #[handler("log", cast)]  // cast semantics (fire-and-forget)
    async fn handle_log(&mut self, ctx: &ActorContext, msg: &Message) -> Result<(), BehaviorError> { ... }
}
```

### GenStateMachine (GenFSM)

Finite state machine. `GenStateMachineBehavior<S, E>` with `transition(ctx, event)` and state handlers.

**Location**: `crates/actor/src/behavior/genfsm.rs`

**SDK Usage**:
```rust
// Declare valid states and initial state for self-documentation and startup validation.
// Generates FSM_STATES and FSM_INITIAL consts on the struct.
#[fsm_actor(states = ["idle", "processing", "done", "error"], initial = "idle")]
struct OrderWorkflow { state: OrderState }

#[plexspaces_handlers(fsm)]
impl OrderWorkflow {
    #[handler("submit")]
    async fn on_submit(&mut self, ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        // Transition state based on event
        self.state = OrderState::Processing;
        Ok(json!({ "state": "processing" }))
    }
}
```

**Python**:
```python
@fsm_actor(states=["idle", "processing", "done", "error"], initial="idle")
class OrderFSM:
    fsm_state: str = "idle"   # auto-set to initial if omitted

    @handler("submit")
    def on_submit(self, payload: dict) -> dict:
        self.fsm_state = "processing"
        return {"state": self.fsm_state}
```

**Go**:
```go
router.RouteDefinition("order_fsm", plexspaces.FSMActorDef(
    NewOrderFSM,
    plexspaces.FSMOpts{
        States:  []string{"idle", "processing", "done", "error"},
        Initial: "idle",
    },
))
```

**TypeScript**:
```typescript
@fsm_actor({ states: ["idle", "processing", "done", "error"], initial: "idle" })
class OrderFSMActor { ... }
// Or class-based without decorator:
class OrderFSMActor extends PlexSpacesActor<State> {
  static readonly FSM_STATES = ["idle", "processing", "done", "error"] as const;
  static readonly FSM_INITIAL = "idle";
}
```

**Parameters**:

| Parameter | Type | Description |
|-----------|------|-------------|
| `states` | `string[]` | Valid state names — for self-documentation, observability, and startup validation |
| `initial` | `string` | Initial state name — runtime sets `fsm_state` to this on first activation |
| `facets` | `string[]` | Optional PlexSpaces facets (e.g., `"durability"`, `"timer"`) |

All parameters are optional and backward-compatible — bare `@fsm_actor` continues to work unchanged.

### Workflow

Durable workflows (Restate/Temporal-style). `Workflow` trait with `run()`, `signal()`, `query()`.

**Location**: `crates/actor/src/behavior/workflow.rs` (`Workflow` trait); durable steps via `ActorContext::run` (`crates/actor/src/actor_context.rs`)

**SDK Usage**:
```rust
#[workflow_actor(facets = ["durability"])]
struct PaymentPipeline { ... }

#[plexspaces_handlers(workflow)]
impl PaymentPipeline {
    #[run_handler]
    async fn run(&mut self, ctx: &ActorContext, input: Message) -> Result<Message, BehaviorError> {
        // Main workflow execution (exclusive)
    }
    
    #[signal_handler("cancel")]
    async fn on_cancel(&mut self, ctx: &ActorContext, data: Message) -> Result<(), BehaviorError> {
        // Handle external signals
    }
    
    #[query_handler("status")]
    async fn get_status(&self, ctx: &ActorContext, params: Message) -> Result<Message, BehaviorError> {
        // Read-only queries (concurrent)
    }
}
```

**Durable steps** (with the `durability` facet):
- `ctx.run(name, effect_type, || async { .. })` (`ActorContext::run`) - Run a side effect once; the result is journaled when it completes and returned from the journal when the message is replayed. Steps are identified by order within the message. See [Durability](durability.md) and [SDK Guide](sdk.md#durable-side-effects-rust-ctxrun).
- Durable promises are created and resolved through `DurabilityFacet::create_promise` / `resolve_promise`

### Custom Behavior

User-defined behavior type for specialized actors.

**SDK Usage**:
```rust
#[actor(name = "my_custom_actor")]
struct CustomActor { ... }

#[plexspaces_handlers(custom)]
impl CustomActor {
    #[handler("process", cast)]
    async fn process(&mut self, ctx: &ActorContext, msg: &Message) -> Result<(), BehaviorError> { ... }
}
```

## Facets

Facets are the key extensibility mechanism in PlexSpaces, enabling runtime composition of capabilities without creating multiple actor types. They follow the "Static for core, Dynamic for extensions" principle.

### Facet Interceptor Chain

```mermaid
graph LR
    Message["Incoming Message"] --> Security["Security Facets<br/>(Priority 1000+)"]
    Security --> Logging["Logging/Tracing Facets<br/>(Priority 900-999)"]
    Logging --> Metrics["Metrics Facets<br/>(Priority 800-899)"]
    Metrics --> Domain["Domain Facets<br/>(Priority 100-500)"]
    Domain --> Actor["Actor Behavior<br/>(Process Message)"]
    Actor --> Persistence["Persistence Facets<br/>(Priority 1-99)"]
    Persistence --> Response["Response"]
    
    style Message fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style Security fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#fff
    style Logging fill:#6b7280,stroke:#9ca3af,stroke-width:2px,color:#fff
    style Metrics fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
    style Domain fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style Actor fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Persistence fill:#0891b2,stroke:#22d3ee,stroke-width:2px,color:#000
    style Response fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
```

### Built-in Facet Inventory

**Complete list of facets** available in PlexSpaces, their SDK annotation names (for `facets = [...]`), and implementation locations:

| Facet | SDK Name | Category | Implementation |
|-------|----------|----------|----------------|
| **TimerFacet** | `timer` | Scheduling | `crates/journaling/src/timer_facet.rs` |
| **ReminderFacet** | `reminder` | Scheduling | `crates/journaling/src/reminder_facet.rs` |
| **DurabilityFacet** | `durability` | Persistence | `crates/journaling/src/durability_facet/` |
| **VirtualActorFacet** | `virtual_actor` | Lifecycle | `crates/journaling/src/virtual_actor_facet.rs` |
| **EventEmitterFacet** | `event_emitter` | Messaging | `crates/facet/src/event_emitter.rs` |
| **KeyValueFacet** | `keyvalue` | Storage | `crates/facet/src/capabilities/keyvalue.rs` |
| **HttpClientFacet** | `http_client` | Integration | `crates/facet/src/capabilities/http_client.rs` |
| **LockFacet** | `locks` | Coordination | `crates/facet/src/capabilities/locks.rs` |
| **RegistryFacet** | `registry` | Discovery | `crates/facet/src/capabilities/registry.rs` |
| **ProcessGroupFacet** | `process_group` | Coordination | `crates/facet/src/capabilities/process_groups.rs` |
| **LoggingFacet** | `logging` | Observability | `crates/facet/src/logging_facet.rs` |
| **MetricsFacet** | `metrics` | Observability | `crates/facet/src/metrics_facet.rs` |
| **SchemaValidationFacet** | `schema_validation` | Safety | `crates/journaling/src/schema_validation_facet.rs` |
| **ExecutionTraceFacet** | `execution_trace` | Observability | `crates/journaling/src/execution_trace_facet.rs` |
| **MobilityFacet** | `mobility` | Distribution | (mobility crate) |
| **BlobStorageFacet** | `blob_storage` | Storage | (blob crate) |
| **SecretsFacet** | `secrets` | Security | (secrets facet) |
| **StreamingFacet** | `streaming` | Messaging | (streaming facet) |
| **TransactionFacet** | `transaction` | Persistence | (transaction facet) |
| **StatelessWorkerFacet** | `stateless_worker` | Scaling | (stateless worker facet) |

### Facet Categories

**Scheduling Facets** - Time-based operations (Orleans Model):

| Facet | Durability | Storage | Use Case |
|-------|------------|---------|----------|
| `TimerFacet` | Transient (in-memory) | None | Heartbeats, timeouts, health checks |
| `ReminderFacet` | Durable (persisted by the node) | Node `JournalStorage` | Billing, SLA, scheduled tasks |

The naming convention follows the **industry standard** (Orleans, Akka, Dapr):
- **Timer** = transient, fast, no persistence overhead, lost on crash
- **Reminder** = durable, stored by the node, survives crashes and deactivation

This is a deliberate design choice - the name itself communicates durability semantics.

**Persistence Facets** - State durability:
- `DurabilityFacet`: Journal and checkpoint based state persistence with deterministic replay

There is no event-sourcing facet: the actor runtime hands `after_method` interceptors no reply
payload, so a facet cannot derive events from handler results. Event sourcing would need an
explicit emit-event API on the actor context (future work).

**Lifecycle Facets** - Actor lifecycle management:
- `VirtualActorFacet`: Automatic activation/passivation with idle timeout

**Messaging Facets** - Communication patterns:
- `EventEmitterFacet`: Pub/sub event broadcasting
- `StreamingFacet`: Streaming message delivery

**Storage Facets** - Data access:
- `KeyValueFacet`: Key-value store operations
- `BlobStorageFacet`: Large object storage

**Coordination Facets** - Distributed coordination:
- `LockFacet`: Distributed locking
- `ProcessGroupFacet`: Actor group membership
- `RegistryFacet`: Actor discovery and registration

**Integration Facets** - External systems:
- `HttpClientFacet`: HTTP client for external APIs
- `SecretsFacet`: Secure credential access

**Safety Facets** - Method-level input validation:
- `SchemaValidationFacet`: Full JSON Schema draft-7 validation (via `jsonschema` crate) of handler input at priority 95. Schemas are method-keyed (`method_name → JSON Schema`), not tool_call-field-keyed. Invalid inputs are short-circuited before the actor sees them and before `DurabilityFacet` journals them. Supports `strict` (reject), `warn` (log + pass), and `permissive` modes; an unknown `validation_mode` is a configuration error. Schemas come only from the facet config and are compiled at construction time, so invalid schema JSON is detected at deploy time, not runtime. A rejection logs only the method and the violation count at `warn`; the violation text, which can quote the input, goes to the caller and to gated `debug` logs.

**Execution Trace Facets** - Ordered lifecycle capture:
- `ExecutionTraceFacet`: Records a `TraceStep` for every `before_method` / `after_method` pair at priority 85. An actor handles one message at a time, so the facet keeps a single pending slot that `after_method` pairs with the same method. Captures wall-clock duration, caller-supplied semantic labels via the `x-trace-label` header, and step metadata via `x-trace-*` headers. Payloads are off by default (`include_payloads = false`); when enabled each input/output is cut to `max_payload_bytes` (default 4096). On actor termination it exports the complete `ExecutionTrace` through `KvTraceExporter`: `trace:{id}` is written with a TTL (7 days) and `trace_index:{actor_id}` keeps the newest 1000 ids, updated with compare-and-swap. ExitReason maps to the outcome string ("completed"/"error"/"killed"). In-memory state is bounded by `max_steps` and `max_retained_traces`. `ExecutionTraceFacetFactory::new(kv_store)` requires the node's `KeyValueStore`. The actor runtime does not call `Facet::on_error` today, so failed handler calls are not recorded as steps; the facet records them once the runtime reports errors.

**Observability Facets** - Monitoring:
- `LoggingFacet`: Structured logging
- `MetricsFacet`: Metrics collection and export

**Flow Control** - Backpressure:
- **Bounded mailbox**: The real admission gate for sequential actors. `tell()` returns `MailboxFull` at enqueue time when the actor can't keep up — mapped to `DeliveryError::Capacity` which drives AIMD multiplicative decrease in `OutboxRelay`. Use `ConcurrencyLimiter` directly as a standalone AIMD utility for custom outbound throttling.

### Using Facets with SDK Annotations

Facets are declared using the `facets = [...]` parameter on actor type annotations:

```rust
// Single facet
#[gen_server_actor(facets = ["timer"])]
struct TimerActor { ... }

// Multiple facets
#[workflow_actor(facets = ["durability", "metrics"])]
struct DurableWorkflow { ... }

// With custom name
#[actor(name = "my_actor", facets = ["keyvalue", "locks"])]
struct CustomActor { ... }
```

The SDK generates a `FACETS` constant containing the declared facet names:

```rust
// Generated by #[gen_server_actor(facets = ["timer", "reminder"])]
impl MyActor {
    pub const FACETS: &'static [&'static str] = &["timer", "reminder"];
}
```

### Proto Definition

`BuiltInFacetType` enum (proto: `plexspaces.facets.v1`):

| BuiltInFacetType | Proto Value |
|------------------|-------------|
| Mobility | `MOBILITY` |
| EventEmitter | `EVENT_EMITTER` |
| KeyValue | `KEY_VALUE` |
| Timer | `TIMER` |
| Reminder | `REMINDER` |
| HttpClient | `HTTP_CLIENT` |
| BlobStorage | `BLOB_STORAGE` |
| Secrets | `SECRETS` |
| Streaming | `STREAMING` |
| Transaction | `TRANSACTION` |
| StatelessWorker | `STATELESS_WORKER` |
| VirtualActor | `VIRTUAL_ACTOR` |

### Facet Philosophy

**Problem**: How to support Virtual Actors, Mobile Agents, OTP GenServers, Workflows WITHOUT creating 20 different actor implementations?

**Solution**: ONE powerful Actor type + composable Facets

```mermaid
graph LR
    subgraph Base["Base Actor"]
        Actor["Actor<br/>Core: ID, State, Behavior, Mailbox"]
    end
    
    subgraph Facets["Facets (Optional)"]
        VA["VirtualActorFacet"]
        Durability["DurabilityFacet"]
        Timer["TimerFacet"]
        Metrics["MetricsFacet"]
        HTTP["HttpClientFacet"]
    end
    
    Actor --> VA
    Actor --> Durability
    Actor --> Timer
    Actor --> Metrics
    Actor --> HTTP
    
    subgraph Compositions["Actor Compositions"]
        VirtualActor["VirtualActor<br/>= Actor + VirtualActorFacet"]
        DurableActor["DurableActor<br/>= Actor + DurabilityFacet"]
        FullActor["Full Actor<br/>= Actor + All Facets"]
    end
    
    VA -.-> VirtualActor
    Durability -.-> DurableActor
    VA -.-> FullActor
    Durability -.-> FullActor
    Timer -.-> FullActor
    Metrics -.-> FullActor
    
    style Actor fill:#1e3a8a,stroke:#3b82f6,stroke-width:3px,color:#fff
    style VA fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Durability fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style Timer fill:#dc2626,stroke:#ef4444,stroke-width:2px,color:#fff
    style Metrics fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
    style HTTP fill:#0891b2,stroke:#22d3ee,stroke-width:2px,color:#000
    style VirtualActor fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style DurableActor fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style FullActor fill:#f59e0b,stroke:#fbbf24,stroke-width:2px,color:#000
```

**Compositions**:
- `VirtualActor = Actor + VirtualActorFacet`
- `MobileAgent = Actor + MobilityFacet + ItineraryFacet`
- `GenServer = Actor + OTPGenServerFacet`
- `DurableWorkflow = Actor + DurableExecutionFacet + WorkflowFacet`

### Facet Priority System

Facets execute in priority order (higher = runs first):

- **1000+**: Security/Auth facets (run first, can block execution)
- **900-999**: Logging/Tracing facets (capture all events)
- **800-899**: Metrics facets
- **100-500**: Domain logic facets
- **1-99**: Persistence facets (run last, commit after business logic)

**Recommended priority chain** (defined constants in `crates/journaling/`):

| Priority | Facet | Why this order |
|----------|-------|----------------|
| 100 | `VirtualActorFacet` | Lifecycle gate — reject if not activated |
| 95 | `SchemaValidationFacet` | Validate method input before anything is journaled |
| 90 | `DurabilityFacet` | Journal only valid, accepted messages |
| 85 | `ExecutionTraceFacet` | Capture steps after durability commits them |
| 80 | `MetricsFacet` | Count after the message is fully processed |

This ordering ensures: (1) invalid messages are never journaled (`SchemaValidationFacet` runs before `DurabilityFacet`), and (2) execution trace steps reflect real durable execution (`ExecutionTraceFacet` runs after durability).

### Infrastructure Facets

#### VirtualActorFacet

Orleans-style activation/deactivation with automatic instance creation:

**Activation Flow**:

1. **Type Registration**: During application deployment (`wasm_application.rs`):
   ```rust
   // Build ActorSpawnSpec from ChildSpec — single source of truth for spawn + reactivation.
   // role maps 1:1 from ChildSpec.role (TOML `role` field) and is the BehaviorRegistry
   // dispatch key when multiple children share the same actor_type (WASM module).
   let spawn_spec = ActorSpawnSpec {
       identity: Some(ActorIdentity {
           name: child_spec.actor_identity.name.clone(),
           actor_type: actor_type.clone(),
       }),
       role: child_spec.role.clone(),   // e.g. "worker", "leader" from app-config.toml
       namespace: namespace.to_string(),
       tenant_id: tenant_id.to_string(),
       behavior_kind: child_spec.behavior_kind.clone(),
       args: child_spec.args.clone(),
       facets: child_spec.facets.clone(),
       config: None,
       labels: std::collections::HashMap::new(),
   };
   
   // Register virtual actor definition — stores ActorSpawnSpec verbatim
   virtual_actor_manager.register_virtual_actor_definition(spawn_spec).await?;
   ```

2. **WASM Init Payload**: At activation time `wasm_init_payload(&spec, &actor_id)` builds the
   canonical JSON passed to the WASM guest's `init()` function:
   ```json
   {
     "actor_id":      "worker-0//parameter_server_wasm::my-app@node-1",
     "actor_type":    "parameter_server_wasm",
     "role":          "worker",
     "behavior_kind": "GenServer",
     "args":          { "learning_rate": "0.01" },
     "learning_rate": 0.01
   }
   ```
   - `role` (from `ActorSpawnSpec.role`, falls back to `identity.name`) is the key used by
     SDK routers (Go `ActorRouter`, TypeScript `ActorRouter`, Python `_select_class`) to
     dispatch to the correct actor class when a single WASM module hosts multiple child specs.
   - `args` is nested for structured access; scalar args are also promoted to the top level
     for non-WASM behavior factories.
   - Framework meta-fields (`actor_id`, `actor_type`, `role`, `behavior_kind`, `args`) are
     excluded from the promoted top-level scalars to prevent shadowing.

3. **Auto-Activation**: When message arrives for non-existent virtual actor:
   - `AskReply` or `SendMessage` discovers no actors match `actor_type`
   - Checks `VirtualActorManager.is_virtual_actor_type(actor_type)`
   - Performs internal activation inside `ActorServiceImpl::ask_reply()` or `ActorServiceImpl::send_message()` which:
     - Reuses suspended instance metadata when a virtual actor id is already known
     - Builds actor_id via `ActorId::new(name, actor_type, namespace, node_id)` for type-driven activation
     - Retrieves `ActorSpawnSpec` from `VirtualActorManager` (stored at registration time)
     - Calls `ActorFactory::spawn_actor(ctx, &spec, facets)` — derives WASM init bytes via `wasm_init_payload(&spec, &actor_id)` from `spec.args` (no stale `initial_state` bytes)
     - Creates runtime facet objects from `spec.facets` via `create_facets_from_config`
   - Retries lookup to discover newly created actor

3. **Facet Support**: Supports all facet types:
   - `virtual_actor`: Lifecycle management (always included)
   - `durability`: State persistence (if configured)
   - `timer`: Time-based operations (if configured)
   - `reminder`: Durable reminders (if configured)
   - Any other facets declared in application config

**Actor ID Format**: Uses standardized format `{id}//{actor_type}::{namespace}@{node_id}`:
- Type: `read-state-tracker` (registered during deployment)
- Instance: `user-123//read-state-tracker::orbit-read-state-ts@node-1`
- Auto-activation: Any message to matching pattern triggers activation

**Configuration**:
- `activation_strategy`: `lazy` (default), `eager`, or `prewarm`
- `idle_timeout`: Duration before deactivation (default: 5 minutes from `RuntimeConfig.default_virtual_actor_config`)

**Default Configuration**:
Defaults are provided via `RuntimeConfig.default_virtual_actor_config`:
- `idle_timeout`: 5 minutes (300 seconds) if not specified
- `max_pool_per_actor_type`: 100 instances per actor type (LRU eviction when exceeded)
- `activation_strategy`: `lazy` if not specified

These defaults are applied when creating `VirtualActorFacet` instances if not explicitly provided in facet configuration.

**Architecture**:
- Uses `VirtualActorLifecycleFacet` trait (defined in `plexspaces-actor`) for type-safe lifecycle management
- `VirtualActorFacet` (in `plexspaces-journaling`) implements this trait
- Eliminates `Any` types and unsafe downcasting - all lifecycle operations use trait methods
- `VirtualActorManager` stores facets as `Box<dyn VirtualActorLifecycleFacet>` for type safety

**Features**:
- Automatic activation on first message
- Deactivation after idle timeout (the `idle_timeout` of the actor's `virtual_actor` facet config, default 5 minutes): the `VirtualActorManager` decides idleness, see below
- State preservation during deactivation
- Transparent to application code
- Always addressable (actor ID never changes)
- Supports all facets (not just virtual_actor)
- LRU eviction when max pool size per actor type is exceeded

**Eviction and passivation drain the victim first.** Both stop the actor through the same graceful stop, which closes its mailbox to new messages, lets it handle the message in flight and everything already queued (up to `MESSAGE_DRAIN_TIMEOUT`, 5 s), and only then terminates it. Rationale: asks queued behind an eviction used to be dropped because the message loop's shutdown arm won over queued messages, so they failed at their own timeout although the actor was healthy; a pool at its cap evicts continuously under load, which made this a steady source of timeouts. Draining bounded by a deadline (as in Go's `http.Server.Shutdown` or a Kubernetes termination grace period) keeps the eviction latency bounded. Mail that was queued before the stop is handled in order, up to the deadline. Mail that arrives *during* the drain is refused with the message handed back (`MailboxError::Closed`, proto `MAILBOX_ERROR_CLOSED` / `ActorRefError::ActorStopping`); `ActorRegistry` dispatch does not wait for the old incarnation (the sender may be the draining handler itself): the message joins the instance's bounded FIFO successor queue (`plexspaces_actor_deferred_to_successor_total`), and one task per instance delivers it to a new incarnation, activated through the usual single-flight activation, once the old teardown is done. A full queue fails the send, and undeliverable or abandoned mail is dropped and counted (`reason` `successor_queue_full`, `successor_delivery_failed`, `successor_abandoned` on `plexspaces_actor_messages_failed_total`). In-memory mail is not guaranteed across a stop: at the deadline the actor terminates anyway, and the messages still queued in an in-memory mailbox are dropped, logged and counted in `plexspaces_actor_drain_dropped_total{tenant_id,namespace}`; a handler still running then is cancelled after a further grace period and its message is nacked (a durable mailbox redelivers it to the next incarnation; an in-memory one cannot, so it is counted as dropped too). The teardown runs in a task of its own, so a caller that times out does not cut it short, and a second stop of an actor already being torn down joins the running teardown. Idle passivation stops at most 16 idle instances at a time, pre-filters by the access stamp, and releases its activation guard before the stop (a delivery between the idleness check and the stop is harmless: the stop drains it). Crashes, EXIT-signal terminations and `BrutalKill` do not drain. During node shutdown the same drain runs inside the application's share of the grace period; the 5 s per actor never extends the node's bound ([Application shutdown](#application-shutdown)).

**Use Cases**: Stateful services with millions of instances, user sessions, game sessions

**VirtualActorManager Architecture**:
- Manages virtual actor metadata and lifecycle state
- Stores facets as `Box<dyn VirtualActorLifecycleFacet>` (type-safe, no `Any` types)
- Provides trait-based API for lifecycle operations (`get_activation_strategy()`, `should_activate()`, `mark_activated()`, etc.; idle detection is not a facet concern, see below)
- Idle passivation is decided in one place, the manager: `mark_activated` stamps the instance (eager, prewarm and lazy alike) and the actor's own message loop refreshes the stamp through an injected `AccessHandle` (one clock read and one atomic store) before and after every message it handles, so direct `ActorRef` mailbox sends, registry dispatch and remote deliveries all count (the loop is the only place that refreshes the stamp; delivery paths do no bookkeeping). `VirtualActorManager::run_passivation_pass(actor_factory)` stops every instance whose `clock.now_ms() - stamp` is at least its idle timeout (read from `get_lifecycle_state().idle_timeout` of its facet, default `DEFAULT_IDLE_TIMEOUT_SECONDS`), each in its own tenant scope, skipping instances whose activation is in flight and re-checking idleness once the activation guard is held. The subtraction saturates, so a clock that moves backwards never makes an actor idle. `Node::start` starts the pass loop (`Node::start_idle_timeout_monitor`, every `IDLE_PASSIVATION_INTERVAL` = 10 s, `MissedTickBehavior::Delay`) once the services exist; the loop holds only the service locator, looks the manager and actor factory up on every tick (a tick without them does nothing), and `Node::shutdown` stops it, waiting for a pass in flight, before the applications are stopped. Stopping an actor that is only registered (passivated or crashed virtual actor) announces no `Deactivating`/`Deactivated` lifecycle events. The time source is the `Clock` passed to `VirtualActorManager::new` (`SystemClock` in production, `ManualClock` in tests; `NodeBuilder::with_clock` injects it into a node).
- Supports both instance-level and type-level registration
- Every operation takes the caller's `RequestContext` and is scoped by tenant: instance metadata, queued messages, activation guards and LRU tracking are keyed by (tenant, actor id), type-level and named definitions by (tenant, namespace, actor type or name). A tenant cannot message or activate another tenant's virtual actor, and the same type name in two tenants has two independent specs; `unregister_namespace(tenant, namespace)` removes only that tenant's registrations
- Activation is single-flight per (tenant, actor id): the first caller holds an `ActivationGuard` (released on drop, so on every exit path), later callers wait on it with a bounded timeout and then deliver to the live actor
- Applies defaults from `RuntimeConfig.default_virtual_actor_config` when creating facets
- Each registered actor type/definition stores a single `ActorSpawnSpec` (proto message) as the unified descriptor for spawn and reactivation — eliminates the old `init_config_template`/`initial_state` duality
- `ActorSpawnSpec.role` carries the `ChildSpec.role` value from the application config; it is the BehaviorRegistry dispatch key written into the `"role"` field of the WASM init payload

**Example (SDK)**:
```rust
use plexspaces_sdk::{
    gen_server_actor, plexspaces_handlers, handler,
    spawn, spawn_with_facets, VirtualActorFacet,
    RequestContext, ActorId, json,
};

// Define virtual actor with facets annotation
#[gen_server_actor(facets = ["virtual_actor"])]
struct UserSession {
    user_id: String,
    last_activity: u64,
}

#[plexspaces_handlers]
impl UserSession {
    #[handler("activity")]
    async fn activity(&mut self, _ctx: &plexspaces_sdk::ActorContext, _msg: &plexspaces_sdk::Message) 
        -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        self.last_activity = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        Ok(json!({ "status": "ok" }))
    }
}

// Spawn using SDK - facets auto-created from annotation
let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
let actor_ref = spawn(&ctx, service_locator.clone(), "session", "default", 
    UserSession { user_id: "user-123".into(), last_activity: 0 }).await?;
```

#### DurabilityFacet

Automatic persistence and recovery (Restate-inspired):

```rust
pub struct DurabilityFacet {
    storage: Arc<dyn JournalStorage>,
    config: Result<DurabilityConfig, String>, // validated on attach
    context: Arc<ExecutionContextImpl>,      // journal sequence + ctx.run recorder
    attached: Option<Attached>,              // checkpoint manager, metrics, scope
    // replay handler, state loader and checkpoint adapter slots, promise state
}
```

**Configuration** (JSON; see [Durability](durability.md#durabilityconfig) for the full table):
- `replay_on_activation`: `true` (default) or `false`
- `checkpoint_interval`: Journal entries between checkpoints (default: 100)
- `cache_side_effects`: `true` (default) journals `ctx.run` steps for replay

**Features**:
- Event sourcing (complete audit trail)
- Periodic snapshots for fast recovery
- Automatic recovery from failures
- Deterministic replay from any point
- Exactly-once message processing
- Time-travel debugging

**Use Cases**: Workflows, sagas, critical business logic, financial transactions

**Example (SDK)**:
```rust
use plexspaces_sdk::{
    gen_server_actor, plexspaces_handlers, handler,
    spawn_with_storage, SqliteJournalStorage,
    RequestContext, json,
};
use std::sync::Arc;

// Define durable actor with facets annotation
#[gen_server_actor(facets = ["durability"])]
struct DurableCounter {
    count: i32,
}

#[plexspaces_handlers]
impl DurableCounter {
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &plexspaces_sdk::ActorContext, _msg: &plexspaces_sdk::Message) 
        -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }
}

// Spawn with storage backend
let storage = Arc::new(SqliteJournalStorage::new(":memory:").await?);
let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
let actor_ref = spawn_with_storage(&ctx, service_locator.clone(), 
    "counter", "default", DurableCounter { count: 0 }, storage).await?;
```

#### MobilityFacet

Actor migration between nodes (Voyager-inspired):

```rust
pub struct MobilityFacet {
    migration_strategy: MigrationStrategy,
    state_transfer: StateTransferMode,
}
```

**Configuration**:
- `migration_strategy`: `eager` (proactive) or `lazy` (on-demand)
- `state_transfer`: `checkpoint` (full state) or `incremental` (delta)

**Features**:
- State capture before migration
- State restoration after migration
- Pre-departure and post-arrival hooks
- Automatic resource cleanup

**Note**: WASM migration may replace this (state-only transfer, code cached)

**Use Cases**: Load balancing, node maintenance, mobile agents

### Capability Facets (I/O Operations)

Capability facets use **message interception** to provide capabilities to actors. Actors send messages with specific types, and facets intercept and handle them using real backend services from ServiceLocator.

#### LockFacet

Distributed lock coordination for task queues, resource coordination, and leader election.

**Message Types Intercepted**:
- `"acquire_lock"`: Acquire lock with lease duration
- `"release_lock"`: Release lock (requires version)
- `"renew_lock"`: Renew lock lease (heartbeat)
- `"try_acquire_lock"`: Non-blocking lock attempt
- `"get_lock"`: Get current lock state

**Backend**: Uses LockManager from ServiceLocator (configured via node-config/runtimeconfig)
- **MemoryLockManager**: in-process (a `:memory:` shared database in the runtime config selects it)
- **SqlLockManager**: SQLite (file) or PostgreSQL, from `RuntimeConfig.db`
- **DynamoDBLockManager**: DynamoDB-backed (distributed)

> **Note**: Tests that need SQL semantics use `SqlLockManager::new_sqlite("sqlite::memory:")`.
- **RedisLockManager**: Redis-backed (distributed)

**Use Cases**:
- Distributed task queues (ensure only one worker processes each job)
- Resource coordination (prevent concurrent access)
- Leader election (elect a leader node)

**Example**:
```toml
# app-config.toml
[[supervisor.children.facets]]
type = "locks"
priority = 50
config = {}
```

```rust
// Actor sends message - facet intercepts it
let msg = Message::json(&json!({
    "lock_key": "job:job-123",
    "holder_id": "worker-1",
    "lease_duration_secs": 300
}))
.with_message_type("acquire_lock");

let reply = actor_ref.ask(msg.to_proto(), Duration::from_secs(5)).await?;
// LockFacet handled the operation, actor's handle() was never called
```

**See Also**: [Task Queue Example](../examples/python/apps/task-queue/) - Complete distributed task queue implementation

#### ProcessGroupFacet

Distributed pub/sub and group messaging (Erlang pg2-style).

**Message Types Intercepted**:
- `"create_group"`: Create a new process group
- `"join_group"`: Join a process group (with optional topics)
- `"leave_group"`: Leave a process group
- `"get_members"`: Get all members (cluster-wide)
- `"get_local_members"`: Get local members only
- `"list_groups"`: List all groups
- `"publish_to_group"`: Publish message to group members

**Backend**: Uses ProcessGroupService from ServiceLocator (configured via node-config/runtimeconfig)

**Use Cases**:
- Pub/sub messaging (chat rooms, notifications)
- Actor clustering (group actors for coordination)
- Broadcast messaging (send to all group members)

**Example**:
```toml
# app-config.toml
[[supervisor.children.facets]]
type = "process_groups"
priority = 50
config = {}
```

```rust
// Actor sends message - facet intercepts it
let msg = Message::json(&json!({
    "group_name": "chat-room-1",
    "actor_id": "user-123",
    "topics": ["general", "announcements"]
}))
.with_message_type("join_group");

let reply = actor_ref.ask(msg.to_proto(), Duration::from_secs(5)).await?;
// ProcessGroupFacet handled the operation
```

#### RegistryFacet

Service discovery and object registration.

**Message Types Intercepted**:
- `"register_object"`: Register an object in the registry
- `"unregister_object"`: Unregister an object
- `"lookup_object"`: Lookup an object by ID
- `"discover_objects"`: Discover objects with filters (`offset`, then `limit`, matching the ObjectRegistry backend)

**Backend**: Uses ObjectRegistry from ServiceLocator (configured via node-config/runtimeconfig)

**Use Cases**:
- Service discovery (find services by type)
- Actor discovery (find actors by type)
- Object registration (register services, actors, tuplespaces)

**Example**:
```toml
# app-config.toml
[[supervisor.children.facets]]
type = "registry"
priority = 50
config = {}
```

```rust
// Actor sends message - facet intercepts it
let msg = Message::json(&json!({
    "object_id": "payment-service",
    "object_type": "Service",
    "grpc_address": "http://payment-service:50051"
}))
.with_message_type("register_object");

let reply = actor_ref.ask(msg.to_proto(), Duration::from_secs(5)).await?;
// RegistryFacet handled the operation
```

#### HttpClientFacet

HTTP client for outbound requests (wasmCloud-inspired):

```rust
pub struct HttpClientFacet {
    base_url: Option<String>,
    timeout: Duration,
    retry_policy: RetryPolicy,
}
```

**Configuration**:
- `base_url`: Base URL for all requests
- `timeout`: Request timeout (default: 30s)
- `retry_policy`: Retry configuration

**Features**:
- HTTP/HTTPS requests
- Automatic retries
- Request/response logging
- Circuit breaker integration

**Use Cases**: External API calls, webhooks, service integration

**Example**:
```rust
let http_facet = HttpClientFacet::new()
    .with_base_url("https://api.example.com")
    .with_timeout(Duration::from_secs(10));
actor.attach_facet(Box::new(http_facet), 200, serde_json::json!({})).await?;

// In actor code
let response = ctx.facet_service()
    .get_facet::<HttpClientFacet>("http_client")?
    .get("/users/123")
    .await?;
```

#### KeyValueFacet

Key-value store access (wasmCloud-inspired):

```rust
pub struct KeyValueFacet {
    store_type: StoreType,
    connection_string: String,
}
```

**Configuration**:
- `store_type`: `memory`, `redis`, `dynamodb`, `sqlite`, `blob`
- `connection_string`: Backend connection string

**Features**:
- Get, set, delete operations
- TTL support
- Atomic operations
- Multi-tenant isolation

**Backend Support**:
- **SQLite**: Use `:memory:` for testing, file path for persistent storage
- **PostgreSQL**: Production-grade persistent SQL storage
- **Redis**: Distributed with native TTL
- **DynamoDB**: AWS-native distributed storage

> **Note**: In-memory testing uses `SqlKVStore::new_sqlite("sqlite::memory:")` which provides fast, isolated storage without persistence.
- **Blob**: Object storage (embedded object store/S3/GCP/Azure) using object_store directly

**Use Cases**: Caching, session storage, configuration, feature flags

**Example**:
```rust
// In-memory store; use KeyValueFacet::with_store(Arc<dyn KeyValueStore>, config, priority)? for a durable one.
// Config errors are returned, never silently defaulted.
let kv_facet = KeyValueFacet::new(serde_json::json!({}), KEYVALUE_FACET_DEFAULT_PRIORITY)?;
// Capability facets (keyvalue, locks, registry, process_group) require the actor's non-empty
// `_tenant_id` (and a `_namespace`) in the attach config; the actor injects them.
actor.attach_facet(Box::new(kv_facet)).await?;

// In actor code
ctx.facet_service()
    .get_facet::<KeyValueFacet>("keyvalue")?
    .set("key", "value", Some(Duration::from_secs(3600)))
    .await?;
```

#### BlobStorageFacet

Blob storage access (wasmCloud-inspired):

```rust
pub struct BlobStorageFacet {
    backend: BlobBackend,
    bucket: String,
}
```

**Configuration**:
- `backend`: `s3`, `gcs`, `azure`, `embedded`
- `bucket`: Storage bucket name
- `connection_string`: Backend connection

**Features**:
- Upload, download, delete blobs
- Streaming support
- Metadata management
- Multi-part uploads

**Use Cases**: File storage, media assets, large data objects

### Timer and Reminder Facets

#### TimerFacet

Scheduled tasks (Orleans-inspired):

```rust
// One tokio task per registered timer; fired timers deliver a TimerFired message
// through the injected ActorService, in the tenant/namespace the facet was attached with.
pub struct TimerFacet { /* timers, actor_service, tenant scope */ }

TimerFacet::new(config: Value, priority: i32, actor_service: Arc<dyn ActorService>)
```

**Configuration** (facet config): `priority` (integer in `i32` range, default 50).

**Features**:
- One-shot timers: `register_once(name, delay)` fires once after `delay`, then removes itself so the name can be registered again
- Periodic timers: `register_periodic(name, interval)` first fires after one `interval`, then every `interval`
- Full control: `register_timer(TimerRegistration { due_time, interval, periodic, callback_data, .. })`
- Cancellation: `unregister_timer(name)`; all timers are cancelled on detach and on EXIT
- Transient: timers are never persisted. Use `ReminderFacet` for durable scheduling

**Use Cases**: Periodic tasks, cleanup jobs, heartbeats

**Example (SDK)**:
```rust
use plexspaces_sdk::{
    actor, plexspaces_handlers, handler,
    spawn_with_facets, TimerFacet,
    RequestContext, ActorId, json,
};

// Define actor with timer facet annotation
#[actor(facets = ["timer"])]
struct CleanupActor {
    last_cleanup: u64,
}

#[plexspaces_handlers(custom)]
impl CleanupActor {
    // Timer fires send "timer_fired" messages
    #[handler("timer_fired", cast)]
    async fn on_timer(&mut self, _ctx: &plexspaces_sdk::ActorContext, _msg: &plexspaces_sdk::Message) 
        -> Result<(), plexspaces_sdk::BehaviorError> {
        self.last_cleanup = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        // ... cleanup logic ...
        Ok(())
    }
}

// Spawn with timer facet
let actor_service = service_locator.get_actor_service().await?;
let timer_facet = TimerFacet::new(json!({}), 75, actor_service);
let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
let actor_ref = spawn_with_facets(&ctx, service_locator.clone(), 
    "cleanup", "default", CleanupActor { last_cleanup: 0 }, 
    vec![Box::new(timer_facet)]).await?;
```

#### ReminderFacet

Durable scheduled reminders (Orleans-inspired). The facet is a thin, tenant-scoped front end to
`JournalStorage`; delivery belongs to the node-level `ReminderService`
(`crates/journaling/src/reminder_service.rs`).

```rust
pub struct ReminderFacet {
    scope: TenantScope,                // tenant and namespace from the attach config
    storage: Arc<dyn JournalStorage>,  // the node's journal storage
    wake: Arc<Notify>,                 // the dispatcher's wake-up handle
    // ...
}
```

**Methods**: `register_reminder(ReminderRegistration)`, `unregister_reminder(name)`,
`list_reminders()` (read from storage). Registration forces the owner: an empty `actor_id`,
`tenant_id` or `namespace` is filled from the attached actor, a different one is rejected with
`InvalidRegistration`. `interval` is required, greater than zero and at most the proto `Duration`
maximum (315,576,000,000 s); `max_occurrences` is not negative; the name must be unused for the
actor. A successful registration wakes the dispatcher.

**Reminder service** (one per node, started last in `service_initialization.rs`, stopped by the
node's shutdown sequence through `ServiceLocatorImpl::shutdown_reminder_service`):

- Polls `query_due_reminders(now, 1000)` every second and whenever a reminder is registered;
  a full batch, or work deferred by the per-tenant cap, is followed by an immediate poll.
  Deliveries of a pass run concurrently, at most 64 at a time (a tenant gets at most 64 per
  pass, and each pass starts at a random offset into the batch), and a panic in one delivery is
  contained. Activation and the send are each cut off after 5 s and counted as `failed`.
- **Lease**: before sending it claims the reminder with
  `claim_due_reminder(ctx, actor, name, expected_next_fire_ms, now + 30 s)`, a compare-and-set
  (SQL `UPDATE ... WHERE next_fire = expected`, DynamoDB conditional put) of which exactly one
  claimer wins. It sends `ReminderFired` under the reminder's own tenant and namespace,
  activating a deactivated virtual actor first, then advances with
  `update_reminder_if_matches` (next fire `now + interval`, checked) or deletes it with
  `unregister_reminder_if_matches` when it was one-shot, reached `max_occurrences` or its next
  fire time is not representable.
- **At least once**: a failed send keeps the lease, so the reminder is due again after 30 s and
  is never lost; a handler slower than the lease, or a crash between send and advance, can cause
  a duplicate. Retry is bounded: the claim counts an attempt (`delivery_attempts`, reset to 0 by
  a successful advance), the lease of attempt `n` is `min(30 s * 2^n, 1 h)`, and after 10
  consecutive failed attempts the reminder is deleted (`retired`); an actor id that is not
  canonical retires it at once.
  The lease is computed from the clock read when the delivery starts (after it won a permit),
  and nodes must keep NTP skew far below the 30 s lease (see Durability).
- Reminders outlive the facet and the actor: detach and EXIT do not pause them. Cancel with
  `unregister_reminder`. Fire times have millisecond resolution.
- Metric: `plexspaces_journaling_reminders_total{tenant_id,namespace,outcome}`
  (`delivered`, `failed`, `claim_lost`, `retired`).

**Use Cases**: Scheduled notifications, periodic reports, recurring tasks, billing

**Example**:
```rust
// Build the facet from the node's registry (journal storage and dispatcher wired in).
let registry = service_locator.get_facet_registry().await?.inner_clone();
let reminder_facet = registry.create_facet("reminder", serde_json::json!({})).await?;
let actor_ref = spawn_with_facets(&ctx, service_locator.clone(), "billing-1", "default",
    BillingActor::new(), vec![reminder_facet]).await?;

// Register through the attached facet; a ReminderFired message reaches the actor.
reminder.register_reminder(ReminderRegistration {
    reminder_name: "daily-report".into(),
    interval: Some(Duration { seconds: 86_400, nanos: 0 }),
    ..Default::default()
}).await?;
```

### Observability Facets

#### MetricsFacet

Prometheus metrics collection. Node-level export and the gRPC `MetricsService` share the unified pipeline in [Metrics and Prometheus export](metrics.md) (`metrics` crate + `metrics-exporter-prometheus`).

```rust
pub struct MetricsFacet {
    namespace: String,
    push_interval: Duration,
}
```

**Configuration**:
- `namespace`: Metric namespace (default: `plexspaces`)
- `push_interval`: Push interval for metrics (default: 10s)
- `export_format`: `prometheus` (default) or `json`

**Features**:
- Counter, gauge, histogram metrics
- Automatic actor metrics (message count, latency)
- Custom metric registration
- Prometheus endpoint

**Use Cases**: Monitoring, alerting, capacity planning

**Example**:
```rust
let metrics_facet = MetricsFacet::new()
    .with_namespace("myapp")
    .with_push_interval(Duration::from_secs(5));
actor.attach_facet(Box::new(metrics_facet), 800, serde_json::json!({})).await?;
```

#### TracingFacet

Distributed tracing (OpenTelemetry):

```rust
pub struct TracingFacet {
    sampler: Sampler,
    exporter: Exporter,
}
```

**Configuration**:
- `sampler`: `always`, `never`, `ratio` (default: `always`)
- `exporter`: `jaeger`, `zipkin`, `otlp`, `console`
- `service_name`: Service name for traces

**Features**:
- Distributed tracing across actors
- Request correlation IDs
- Span tracking for workflows
- Integration with OpenTelemetry

**Use Cases**: Performance debugging, request flow analysis, distributed system observability

**Example**:
```rust
let tracing_facet = TracingFacet::new()
    .with_exporter(Exporter::Jaeger("http://localhost:14268"))
    .with_sampler(Sampler::Always);
actor.attach_facet(Box::new(tracing_facet), 900, serde_json::json!({})).await?;
```

#### LoggingFacet

Structured logging:

```rust
pub struct LoggingFacet {
    level: LogLevel,
    format: LogFormat,
}
```

**Configuration**:
- `level`: `debug`, `info`, `warn`, `error` (default: `info`)
- `format`: `json` (default) or `text`
- `output`: `stdout`, `file`, `syslog`

**Features**:
- Structured logging with context
- Log levels and filtering
- JSON and text formats
- Integration with actor context

**Use Cases**: Debugging, audit trails, compliance

### Security Facets

#### AuthenticationFacet

Identity verification:

```rust
pub struct AuthenticationFacet {
    provider: AuthProvider,
    issuer: String,
}
```

**Configuration**:
- `provider`: `oauth2`, `jwt`, `mtls`
- `issuer`: Authentication issuer URL
- `audience`: Expected audience

**Features**:
- Token validation
- Identity extraction
- Principal injection
- Multi-provider support

**Use Cases**: API security, multi-tenant isolation

#### AuthorizationFacet

Permission checking:

```rust
pub struct AuthorizationFacet {
    policy: PolicyType,
    roles: Vec<String>,
}
```

**Configuration**:
- `policy`: `rbac`, `abac`, `custom`
- `roles`: Allowed roles
- `permissions`: Required permissions

**Features**:
- Role-based access control (RBAC)
- Attribute-based access control (ABAC)
- Custom policy evaluation
- Permission caching

**Use Cases**: Access control, multi-tenant security

### Event Facets

#### EventEmitterFacet

Event-driven communication:

```rust
pub struct EventEmitterFacet {
    listeners: HashMap<String, Vec<Box<dyn EventListener>>>,
}
```

**Features**:
- Event emission
- Event subscriptions
- Event filtering
- Pub/sub patterns

**Use Cases**: Event-driven architectures, reactive systems

**Example**:
```rust
let event_facet = EventEmitterFacet::new();
actor.attach_facet(Box::new(event_facet), 400, serde_json::json!({})).await?;

// Subscribe to events
ctx.facet_service()
    .get_facet::<EventEmitterFacet>("event_emitter")?
    .on("order.created", |event| async {
        handle_order_created(event).await
    })
    .await?;

// Emit event
ctx.facet_service()
    .get_facet::<EventEmitterFacet>("event_emitter")?
    .emit("order.created", order_data)
    .await?;
```

### Facet Lifecycle

#### Attaching Facets (SDK)

```rust
use plexspaces_sdk::{
    gen_server_actor, plexspaces_handlers, handler,
    spawn, spawn_with_storage, SqliteJournalStorage,
    RequestContext, ActorId, json,
};
use std::sync::Arc;

// Define actor with multiple facets via annotation
#[gen_server_actor(facets = ["virtual_actor", "durability"])]
struct MyActor {
    data: String,
}

#[plexspaces_handlers]
impl MyActor {
    #[handler("get")]
    async fn get(&mut self, _ctx: &plexspaces_sdk::ActorContext, _msg: &plexspaces_sdk::Message) 
        -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        Ok(json!({ "data": self.data }))
    }
}

// Spawn with storage backend (for durability facet)
let storage = Arc::new(SqliteJournalStorage::new(":memory:").await?);
let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
let actor_ref = spawn_with_storage(&ctx, service_locator.clone(), 
    "myactor", "default", MyActor { data: "test".into() }, storage).await?;
```

#### Detaching Facets

```rust
actor.detach_facet("metrics").await?;
```

#### Listing Facets

```rust
let facets = actor.list_facets().await?;
for facet in facets {
    println!("Facet: {} (priority: {})", facet.type, facet.priority);
}
```

### Custom Facets

Users can create custom facets for domain-specific capabilities:

```rust
pub struct FraudDetectionFacet {
    ml_model: Arc<dyn MLModel>,
    threshold: f64,
}

#[async_trait]
impl Facet for FraudDetectionFacet {
    fn name(&self) -> &str { "fraud_detection" }
    
    async fn on_attach(&mut self, actor_id: &str) -> Result<(), FacetError> {
        // Initialize ML model
        Ok(())
    }
    
    async fn on_message(&mut self, msg: &Message) -> Result<(), FacetError> {
        // Check for fraud before processing
        let score = self.ml_model.predict(&msg.payload()).await?;
        if score > self.threshold {
            return Err(FacetError::FraudDetected);
        }
        Ok(())
    }
}
```

### Facet Registry

Facets can be registered globally for discovery:

```rust
// Register facet type
facet_registry.register(
    "fraud_detection",
    FacetDescriptor {
        description: "Real-time fraud scoring".to_string(),
        category: "domain".to_string(),
        config_options: vec![
            ConfigOption { key: "ml_model", required: true },
            ConfigOption { key: "threshold", default: "0.8" },
        ],
    }
).await?;

// Later, attach to actor
actor.attach_facet_by_type(
    "fraud_detection",
    200,
    serde_json::json!({
        "ml_model": "fraud-v2.onnx",
        "threshold": "0.95"
    })
).await?;
```

## Object Store (Blob Store)

PlexSpaces provides a comprehensive blob storage service for storing and managing binary data objects. The service supports multiple backends (embedded object store, S3, GCP, Azure) and provides both direct API access and presigned URLs for efficient client-to-storage communication.

### Architecture

```mermaid
graph TB
    subgraph Client["Client Applications"]
        HTTP["HTTP Client"]
        GRPC["gRPC Client"]
        Direct["Direct Storage Access"]
    end
    
    subgraph PlexSpaces["PlexSpaces Node"]
        HTTPAPI["HTTP API<br/>(Port 9100)"]
        GRPCAPI["gRPC-Gateway<br/>(Port 9000)"]
        BlobService["BlobService"]
        MetadataDB["Metadata DB<br/>(SQLite/PostgreSQL)"]
    end
    
    subgraph Storage["Object Storage Backend"]
        S3["AWS S3"]
        Embedded["Embedded (rustfs)"]
        GCP["GCP Cloud Storage"]
        Azure["Azure Blob Storage"]
    end
    
    HTTP -->|"Upload/Download<br/>(multipart)"| HTTPAPI
    GRPC -->|"Metadata/List/Delete<br/>(JSON)"| GRPCAPI
    Direct -->|"Presigned URLs<br/>(Direct Access)"| Storage
    
    HTTPAPI --> BlobService
    GRPCAPI --> BlobService
    
    BlobService -->|"Store Binary Data"| Storage
    BlobService -->|"Store Metadata"| MetadataDB
    
    style HTTPAPI fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style GRPCAPI fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style BlobService fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style MetadataDB fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
    style Storage fill:#0891b2,stroke:#22d3ee,stroke-width:2px,color:#000
```

### Core Concepts

#### Blob Storage vs Metadata Storage

- **Blob Storage**: Actual binary data stored in S3-compatible backend (embedded object store, AWS S3, GCP, Azure)
- **Metadata Storage**: BlobMetadata stored in SQL database (SQLite/PostgreSQL) for querying and management
- **Path Structure**: `/plexspaces/{tenant_id}/{namespace}/{blob_id}`

#### Multi-Tenancy

- **Tenant Isolation**: All blobs are scoped by `tenant_id`
- **Namespace Isolation**: Further scoping via `namespace` within tenant
- **Query Support**: List and filter blobs by tenant, namespace, blob_group, kind, etc.

### Backend Support

#### Supported Backends

- **Embedded (rustfs)**: S3-compatible object storage auto-started by the node (default; configurable via `EMBEDDED_OBJECT_STORE_BIN`)
- **AWS S3**: Amazon Simple Storage Service
- **GCP Cloud Storage**: Google Cloud Platform storage
- **Azure Blob Storage**: Microsoft Azure storage

#### Configuration

```rust
pub struct BlobConfig {
    backend: String,              // "embedded", "s3", "gcp", "azure"
    bucket: String,               // Storage bucket name
    endpoint: String,             // Endpoint URL (optional; embedded store auto-started)
    region: String,               // Region (for S3/GCP/Azure)
    access_key_id: String,        // Access credentials (optional for embedded)
    secret_access_key: String,    // Secret credentials (optional for embedded)
    prefix: String,               // Path prefix (default: "/plexspaces")
}
```

**Environment Variables**:
- `BLOB_BACKEND`: Backend type (default: "embedded")
- `BLOB_BUCKET`: Bucket name (default: "plexspaces")
- `BLOB_ENDPOINT`: Endpoint URL (optional; when unset and backend is "embedded", the node auto-starts `rustfs`)
- `EMBEDDED_OBJECT_STORE_BIN`: Path to the embedded store binary (default: "rustfs")
- `BLOB_REGION`: Region (required for S3)
- `BLOB_ACCESS_KEY_ID` or `AWS_ACCESS_KEY_ID`: Access key (optional for embedded)
- `BLOB_SECRET_ACCESS_KEY` or `AWS_SECRET_ACCESS_KEY`: Secret key (optional for embedded)
- `BLOB_PREFIX`: Path prefix (default: "/plexspaces")

### API Endpoints

#### HTTP API (Port 9100)

**Upload Blob**:
```bash
POST /api/v1/blobs/upload
Content-Type: multipart/form-data

file: <binary data>
tenant_id: "tenant-1"
namespace: "ns-1"
content_type: "text/plain"
blob_group: "documents"
kind: "report"
```

**Download Blob (Raw)**:
```bash
GET /api/v1/blobs/{blob_id}/download/raw
```

#### gRPC-Gateway API (Port 9000)

**Get Blob Metadata**:
```bash
GET /api/v1/blobs/{blob_id}
```

**List Blobs**:
```bash
GET /api/v1/blobs?tenant_id={tenant_id}&namespace={namespace}&blob_group={group}
```

**Delete Blob**:
```bash
DELETE /api/v1/blobs/{blob_id}
```

**Generate Presigned URL**:
```bash
POST /api/v1/blobs/{blob_id}/presigned-url
Content-Type: application/json

{
  "blob_id": "01HZ...",
  "operation": "GET",  # or "PUT"
  "expires_after": {
    "seconds": 3600
  }
}
```

### Presigned URLs

Presigned URLs provide temporary, direct access to blobs stored in S3-compatible storage without requiring requests to go through the PlexSpaces server. This enables efficient client-to-storage communication for large file transfers.

#### Architecture

```mermaid
sequenceDiagram
    participant Client
    participant PlexSpaces
    participant Storage
    
    Client->>PlexSpaces: Request presigned URL
    PlexSpaces->>PlexSpaces: Generate signed URL<br/>(AWS SDK)
    PlexSpaces-->>Client: Return presigned URL
    Client->>Storage: Use presigned URL directly
    Storage-->>Client: Download/Upload blob
```

#### Features

- **GET Operations**: Generate presigned URLs for downloading blobs
- **PUT Operations**: Generate presigned URLs for uploading/updating blobs
- **Configurable Expiration**: Set expiration from 1 second to 7 days (AWS S3 limit)
- **Embedded Store Support**: Works with the embedded object store (rustfs) and any custom S3-compatible endpoint
- **AWS S3 Support**: Full compatibility with AWS S3

#### Usage

**Rust API**:
```rust
use chrono::Duration;

// Generate presigned URL for GET (download)
let download_url = blob_service
    .generate_presigned_url(
        &blob_id,
        "GET",
        Duration::hours(1)  // Expires in 1 hour
    )
    .await?;

// Generate presigned URL for PUT (upload)
let upload_url = blob_service
    .generate_presigned_url(
        &blob_id,
        "PUT",
        Duration::minutes(30)  // Expires in 30 minutes
    )
    .await?;
```

**HTTP API**:
```bash
# Generate presigned URL
curl -X POST http://localhost:9000/api/v1/blobs/{blob_id}/presigned-url \
  -H "Content-Type: application/json" \
  -d '{
    "blob_id": "01HZ...",
    "operation": "GET",
    "expires_after": {"seconds": 3600}
  }'

# Use presigned URL directly
curl -X GET "{presigned_url}" -o downloaded-file.zip
```

#### Security Considerations

- **URL Expiration**: URLs automatically expire after the specified duration
- **Cryptographic Signing**: Presigned URLs are cryptographically signed and cannot be tampered with
- **Access Control**: URLs inherit the permissions of the credentials used to generate them
- **Best Practices**: Use HTTPS in production, set appropriate expiration times, rotate credentials regularly

#### When to Use Presigned URLs

**Use presigned URLs when**:
- ✅ Transferring large files (>10MB)
- ✅ Serving files via CDN
- ✅ Reducing server load
- ✅ Enabling direct client-to-storage communication

**Use regular API when**:
- ❌ Small files (<1MB)
- ❌ Need server-side processing
- ❌ Require access logging/auditing
- ❌ Need dynamic access control

### Blob Metadata

Blob metadata is stored in SQL database for efficient querying:

```rust
pub struct BlobMetadata {
    blob_id: String,              // ULID-based unique identifier
    tenant_id: String,            // Tenant isolation
    namespace: String,            // Namespace within tenant
    name: String,                 // Original filename
    content_type: String,         // MIME type
    content_length: i64,          // Size in bytes
    sha256: String,               // SHA256 hash (for deduplication)
    etag: String,                 // Storage ETag
    blob_group: String,           // Grouping for organization
    kind: String,                 // Blob type/category
    metadata: HashMap<String, String>,  // Custom metadata
    tags: HashMap<String, String>,      // Tags for filtering
    expires_at: Option<Timestamp>,      // Optional expiration
    created_at: Timestamp,
    updated_at: Timestamp,
}
```

### Deduplication

The blob service supports SHA256-based deduplication:

- **Automatic Detection**: If a blob with the same SHA256 hash already exists, the existing blob is reused
- **Storage Efficiency**: Multiple references to the same content share a single storage object
- **Metadata Tracking**: Each upload creates new metadata, but points to the same storage object

### Operations

#### Upload

```rust
let metadata = blob_service.upload_blob(
    "tenant-1",
    "namespace-1",
    "my-file.txt",
    data,
    Some("text/plain".to_string()),
    Some("documents".to_string()),  // blob_group
    Some("report".to_string()),     // kind
    HashMap::new(),                 // custom metadata
    HashMap::new(),                 // tags
    None,                           // expires_after
).await?;
```

#### Download

```rust
let data = blob_service.download_blob(&blob_id).await?;
```

#### List

```rust
let filters = ListFilters {
    name_prefix: Some("report".to_string()),
    blob_group: Some("documents".to_string()),
    kind: Some("pdf".to_string()),
    sha256: None,
};

let (blobs, total_count) = blob_service
    .list_blobs("tenant-1", "namespace-1", &filters, 10, 1)
    .await?;
```

#### Delete

```rust
blob_service.delete_blob(&blob_id).await?;
```

### Integration with Actors

Actors can access blob storage via the `BlobStorageFacet`:

```rust
let blob_facet = BlobStorageFacet::new()
    .with_backend(BlobBackend::Embedded, "http://localhost:9000")
    .with_bucket("plexspaces");

actor.attach_facet(Box::new(blob_facet), 200, serde_json::json!({})).await?;

// In actor code
let metadata = ctx.facet_service()
    .get_facet::<BlobStorageFacet>("blob_storage")?
    .upload("tenant-1", "ns-1", "file.txt", data)
    .await?;
```

### Testing

#### Integration Tests

Integration tests require the embedded object store (or any S3-compatible endpoint) running on port 9001 or 9000. When no external endpoint is configured, the node auto-starts `rustfs`.

```bash
# Run integration tests
cargo test --package plexspaces-blob \
    --features "sql-backend,s3-backend" \
    --test all_tests integration_tests
```

### Error codes

Error enums that cross a service boundary carry a proto code (`BlobErrorCode`, `ProcessGroupErrorCode`; the channel crate does the same with `ChannelErrorCode`). `code()` is an exhaustive match, so a new variant must be given a code, and a service derives its gRPC status from the code, never from the wording of a message. There are no `From` impls from the error to the code.

- **Blob** (`BlobError::code()`): `NotFound` 404 / `NOT_FOUND`, `InvalidInput` 400 / `INVALID_ARGUMENT`, `PayloadTooLarge` 413 / `RESOURCE_EXHAUSTED`, `Unauthenticated` 401 / `UNAUTHENTICATED`, `PermissionDenied` 403 / `PERMISSION_DENIED`, `Internal` 500 / `INTERNAL`. The one table in the blob crate (`BlobError::transport`) serves both the gRPC and the REST surface. Every backend failure (configuration, storage, repository, SQL, object store, IO, serialization) is `Internal`: the detail is logged at error level and the caller gets "Internal error". Rejected alternatives: the shared gateway table `http_status_of_code` (it maps `RESOURCE_EXHAUSTED` to 429, but an oversized payload is a 413) and one code per backend (it would expose the backend structure to callers).
- **Process groups** (`ProcessGroupError::code()`, defined in `plexspaces-service-traits`, re-exported by `plexspaces-actor`; `validate_group_name` stays in the actor crate): `GroupNotFound` and `ActorNotInGroup` `NOT_FOUND`, `GroupAlreadyExists` `ALREADY_EXISTS`, `Storage` and `Serialization` `INTERNAL` (detail logged only), `PermissionDenied` `PERMISSION_DENIED`, `InvalidGroupName` `INVALID_ARGUMENT`, `ShuttingDown` `UNAVAILABLE`. `error_to_status` in the process group gRPC service matches on the code once; HTTP follows the shared `http_status_of_code` table (404, 409, 500, 403, 400, 503). See [Security](security.md#http-status-of-a-failed-grpc-call). The `ProcessGroupService` trait keeps its boxed error (`Box<dyn Error + Send + Sync>`) and the service returns a `ProcessGroupError` in it, so a caller that holds only the trait reads the code by downcasting: the channel backend treats `create_group` as idempotent only when `downcast_ref::<ProcessGroupError>()` gives `ProcessGroupErrorGroupAlreadyExists`. An untyped error, or a typed error of another code whose text happens to say "already exists", is a failure. Decision: the type moved to the lowest crate both the channel and the actor crates reach, with no new dependency. Rejected alternatives: matching the message text (a storage error can carry the same words), and a typed trait error (all eight methods return it, about 15 files; tracked as a follow-up).

## TupleSpace

PlexSpaces TupleSpace is inspired by Linda memory model. WASM actors using the actor-world WIT call **`ts-write`** / **`ts-read`** / **`ts-take`** / **`ts-read-all`** with protobuf wire bytes using the shared `plexspaces.tuplespace.v1.WriteRequest` and `ReadRequest` models. The runtime decodes those bytes once at the host boundary and delegates to the same TupleSpace backend used by native code. See [WASM Deployment: TupleSpace (ts_write)](wasm-deployment.md#tuplespace-ts_write-for-wasm).

For a comprehensive showcase of TupleSpace as a multi-agent coordination backbone (blackboard, task delegation, voting, veto protocol, barrier, and capability discovery), see the [multi_agent_coordination examples](../examples/typescript/apps/multi_agent_coordination/README.md) (TypeScript and Python).

### Linda Operations

#### Write

```rust
tuplespace.write(Tuple::new(vec!["order", order_id, "pending"])).await?;
```

#### Read (Non-Destructive)

```rust
let tuple = tuplespace.read_if_exists(pattern).await?;
```

#### Take (Destructive)

```rust
let tuple = tuplespace.take(pattern).await?;
```

### Pattern Matching

```rust
// Exact match
let pattern = Pattern::new(vec![
    TupleField::String("order".to_string()),
    TupleField::String(order_id.clone()),
    TupleField::String("pending".to_string()),
]);

// Wildcard match
let pattern = Pattern::new(vec![
    TupleField::String("order".to_string()),
    TupleField::Wildcard,
    TupleField::String("pending".to_string()),
]);
```

### Tenant Isolation and Backends

A `TupleSpaceFactory` (built from `RuntimeConfig.tuplespace_provider`) hands out one space per
`(tenant, namespace)`. Every backend scopes its data the same way, so spaces sharing a backend
never see each other's tuples. gRPC, `ActorContext::get_tuplespace()` and WASM actors all resolve
their space from the caller's tenant and namespace. `take` is atomic: concurrent takers never
receive the same tuple.

| Provider | Notes |
|----------|-------|
| In-memory (unset) | Default; lost on restart |
| SQLite / PostgreSQL | Uses `RuntimeConfig.db`; `tuples` table scoped by `tenant_id` and `namespace` |
| Redis | Multi-node; per-scope keys and a scoped pub/sub channel for watch events |
| DynamoDB | Partition key is the scope; table is created on first use |

```yaml
runtime:
  tuplespace_provider:
    provider_type: sqlite   # sqlite | postgres | redis | dynamodb
```

See the [tuplespace README](../crates/tuplespace/README.md) for layouts and feature flags.
- **Blob**: Object storage (embedded object store/S3/GCP/Azure) - uses object_store directly, no SQL database needed

## Elastic pool

Single unified implementation for actor pools with checkout/checkin semantics and optional auto-scaling.

- **Trait**: `ElasticPoolService` in `plexspaces-actor` defines the interface (create_pool, checkout, checkin, get_metrics, scale_to, scale_by, pause_scaling, resume_scaling, drain, delete_pool). Errors use `PoolServiceError`.
- **Implementation**: `crates/elastic-pool` — `ElasticPool` holds workers and implements the pool logic; `PoolRegistry` implements `ElasticPoolService` and holds named `ElasticPool` instances for use via ServiceLocator.
- **Scaling behavior**: `current_load = min(1.0, (busy + waiting) / total)` is a `0.0..=1.0` ratio, the same unit as `scaling_threshold` (default 0.8, scale up when strictly above) and `scale_down_threshold` (default 0.3, scale down when strictly below). Scaling is clamped to `min_size..=max_size` and to `ScalingPolicy` step bounds (`max_scale_step == 0` means 10). `ScalingPolicy.cooldown` (default 30s) gates repeated scaling in the same direction; `scaling_check_interval` (default 10s, minimum 10ms) and cooldown are converted from seconds plus nanos and negative values are rejected. `ElasticPool` is a clonable handle; the auto-scaler stops when the last handle drops or `delete` is awaited. `drain` waits on a signal (no polling) until all workers are checked in.
- **ServiceLocator**: `get_elastic_pool_service` / `register_elastic_pool_service` (implemented in `plexspaces-services`). The node does not construct a `PoolRegistry` or register it, so `get_elastic_pool_service` returns `None` on a running node.
- **SDK**: `ElasticPoolClient::from_service_locator(service_locator)` in the Rust SDK delegates to the registered service; no duplicate business logic.
- **Proto**: `proto/plexspaces/v1/pool/pool.proto` defines PoolConfig, PoolMetrics, ActorHandle, and ElasticPoolError. PoolService gRPC can be added later for remote access.
- **WASM host**: The actor-world WIT (`wit/plexspaces-actor/world.wit`) exposes `pool-checkout`, `pool-checkin`, and `pool-get-metrics`. SDKs wrap these with generated protobuf models such as `plexspaces.pool.v1.ActorHandle` and `PoolMetrics`. When the pool is not configured, checkout returns a typed actor error and apps can fall back to process group broadcast. See [Parameter sweep (migrating_merlin)](../examples/python/apps/migrating_merlin/README.md) and [WASM Deployment: Elastic pool](wasm-deployment.md#elastic-pool-wasm-host).

## Leader-Worker and ShardGroup Placement

Leader-worker patterns use **existing building blocks** only; no dedicated session service. Session state (round, progress, aggregation) is the leader’s responsibility (in-memory or TupleSpace/KV). Distribute/collect/rounds are **client logic** using tell/ask, ScatterGather, TupleSpace, or process groups.

**Unified placement**:

- **ShardGroup**: Placement is defined in `DataParallelConfig.placement` (type `NodePlacement`). Labels, affinity, and resource requirements live in `NodePlacement` (e.g. `required_labels`, `resource_requirements`, `avoid_node_ids`). The scheduler (`crates/scheduler`) matches nodes using `ActorResourceRequirements.placement` (same single `NodePlacement`).
- **CreateShardGroupRequest**: Takes `config: DataParallelConfig`; there is no separate `labels` field—labels are in `config.placement.required_labels`.
- **Scatter-gather / MapShardGroup**: Unchanged; they operate on the ShardGroup’s `shard_actor_ids`. Multi-node placement is achieved by creating the group with `config.placement` (e.g. `from_registry` or explicit `node_ids`), so shards are spread across nodes; ScatterGather and MapShardGroup then fan out to those actors.

**Building blocks** (see [Purdue CS525 leader-worker design](https://www.cs.purdue.edu/homes/ayg/CS525_SPR17/chap3_slides.pdf): centralized dynamic mapping, chunk scheduling):

- **Obtain workers**: (A) CreateShardGroup with `NodePlacement` (from_registry or node_ids), then ScatterGather/MapShardGroup; (B) virtual actors via `list_worker_node_ids` + tell/ask to canonical actor IDs; (D) elastic pool + TupleSpace (e.g. migrating_merlin).
- **Distribute work**: Short payload → messages (ScatterGather or ask); large payload → TupleSpace write/take/read_all.
- **Collect and iterate**: Leader aggregates in application code; session state in leader or TupleSpace/KV.

**Consistency**: Scatter-gather, elastic-pool, and parallel abstractions all use the same placement model: `NodePlacement` for node selection (labels, resources, preferred/avoid nodes). Elastic pool uses `PoolConfig` for pool sizing/scaling; worker placement on nodes, when needed, follows the same NodeRegistry/placement patterns.

**Cohesive design (single model)**:

| Layer | Concept | Where used |
|-------|--------|------------|
| Placement contract | `NodePlacement` | Proto `actor_runtime.proto`; labels, affinity, resource_requirements, preferred/avoid node_ids. |
| Scheduling | `ActorResourceRequirements { placement }` | `crates/scheduler`: NodeSelector filters/scores nodes; used by ScheduleActor and when CreateShardGroup passes placement to spawn. |
| ShardGroup / scatter-gather | `DataParallelConfig.placement` | CreateShardGroupRequest and ShardGroup; ScatterGather/MapShardGroup/SendToShard use `shard_actor_ids`. |
| Elastic pool | `PoolConfig` | Pool sizing/scaling; worker placement can use same NodeRegistry/placement. |

Data flow: CreateShardGroup `config.placement` → `shard_config.resource_requirements.placement` → scheduler (when used) → ScatterGather/MapShardGroup use `shard_actor_ids`.

**Multi-node spawn**: When `placement.node_ids` lists multiple nodes (or `from_registry` returns multiple), `create_shard_group_internal` spawns each shard on the corresponding node: local shards via `ActorFactory::spawn_actor(ctx, &spec, facets)` (3-param, spec carries identity/namespace/config/labels), remote shards via `get_actor_service_client(node_id)` and gRPC `SpawnActor`. Integration test: `test_create_shard_group_multi_node_scatter_gather` (in-process two nodes, node2 on a local gRPC server, node1’s ObjectRegistry updated so node2 is discoverable) validates that CreateShardGroup with `node_ids: [node1, node2]` yields two shard actor IDs (one per node).

## Collective / Parallel Shard-Group APIs

Five MPI-style collective operations extend shard groups for data-parallel applications. All are handled by `ActorService` (thin gRPC/service controller) delegating pure computation to `crates/actor/src/parallel.rs`.

### Typed SDK API (all four languages)

All SDKs expose shard group operations through **typed request structs** — no raw dicts/maps. See `PROJECT_CONTEXT.md §8 ShardGroup SDK Typed API` for the full cross-language reference.

```python
# Python
from plexspaces import CreateShardGroupRequest, ScatterGatherRequest, NodePlacement
group = host.create_shard_group(CreateShardGroupRequest(
    group_id=group_id, actor_type="WorkerActor", shard_count=8,
    placement=NodePlacement(strategy="from_registry")
))
result = host.scatter_gather(ScatterGatherRequest(
    group_id=group.group_id, query={"op": "process", "data": batch}
))
for resp in result.shard_responses: ...  # shard_responses NOT responses
```

```go
// Go
group, _ := host.CreateShardGroup(plexspaces.CreateShardGroupRequest{
    GroupID: id, ActorType: "WorkerActor", ShardCount: 8,
    Placement: plexspaces.NodePlacement{Strategy: "from_registry"},
})
result, _ := host.ScatterGather(plexspaces.ScatterGatherRequest{
    GroupID: group.GroupID, Query: payload, TimeoutMs: 30000,
})
for _, resp := range result.ShardResponses { ... }
```

```typescript
// TypeScript
const group = host.createShardGroup({ groupId, actorType: 'Worker', shardCount: 8,
    placement: { strategy: 'from_registry' } });
const result = host.scatterGather({ groupId: group.groupId, query: {...}, timeoutMs: 30000 });
for (const resp of result.shardResponses) { const payload = resp.payload; }
```

### Operations

| Operation | Proto RPC | Semantics |
|-----------|-----------|-----------|
| `BroadcastShardGroup` | `BroadcastShardGroupRequest/Response` | Fan-out message to all shards; workers respond with per-shard acks |
| `ReduceShardGroup` | `ReduceShardGroupRequest/Response` | Query all shards, extract `target` field from each response, apply built-in `reduction`; result available at caller only |
| `AllReduceShardGroup` | `AllReduceShardGroupRequest/Response` | Same as Reduce, then framework broadcasts final result back to all workers as `message_type="event"` |
| `BarrierShardGroup` | `BarrierShardGroupRequest/Response` | Framework-owned barrier (see [Barrier semantics](#barrier-semantics)): each shard's actor runtime acknowledges the barrier message itself, in mailbox order, so an ack proves every earlier message to that shard was processed (no user handler). `min_acks` = 0 means every shard; the call returns as soon as `min_acks` shards have acked and reports the rest in `missing_shard_ids`. The response carries `round`, `arrived_shards` and `missing_shard_ids` |
| `SpawnActors` | `SpawnActorsRequest/Response` | Batch actor creation; `instances_count > 1` creates N replicas with `{actor_id}-0`, `{actor_id}-1`, ... naming |

#### Barrier semantics

- **A per-coordinator drain, not a rendezvous.** A barrier waits for the shards of one group to
  drain the messages sent to them before the barrier. Concurrent coordinators each run their own
  drain; none waits for another, and the barrier does not make coordinators meet.
- **Scope.** Shard groups are keyed by tenant, namespace and group id. A group of another tenant
  or namespace is reported as `NOT_FOUND` by every shard-group RPC, never as a permission error.
- **Quorum.** The call returns once `min_acks` shards have acked (every shard when 0); the
  remaining asks are cancelled and those shards are listed in `missing_shard_ids`. `min_acks`
  above the shard count is `INVALID_ARGUMENT`; fewer acks than required within `timeout` is
  `FAILED_PRECONDITION` naming the missing shards.
- **Rounds.** Rounds are sequential per `barrier_id` (`ShardGroup.barrier_rounds` holds the
  highest completed round). `round` 0 means "the next round"; the next round or a repeat of the
  last completed one (an idempotent retry) is accepted; anything else is `FAILED_PRECONDITION`.
  The round is resolved against the group state on arrival and recorded, never lowered, only when
  the barrier succeeds, so a failed barrier can be retried with the same round. Coordinators
  passing the same explicit round (or 0 while that round is still the next one) run the same
  round and all succeed; a coordinator sending 0 after another's round completed gets the next.
- **Empty `barrier_id`** is `INVALID_ARGUMENT`; a group without shards is `FAILED_PRECONDITION`.
- **Bypasses facets.** Barrier messages are answered by the actor runtime before facet
  interception and are never journaled: they are control-plane markers, not state transitions.
  The ack is still counted in the actor's processed-message and latency metrics.

### Built-in Reductions (`CollectiveReduction` enum)

| String value | Proto enum | Semantics |
|---|---|---|
| `"sum"` | `SUM` | Σ of all numeric values |
| `"min"` | `MIN` | Minimum numeric value |
| `"max"` | `MAX` | Maximum numeric value |
| `"product"` | `PRODUCT` | ∏ of all numeric values |
| `"concat"` | `CONCAT` | Concatenate arrays (scalars become single-element arrays) |
| `"bool_and"` | `BOOL_AND` | Logical AND of boolean values |
| `"bool_or"` | `BOOL_OR` | Logical OR of boolean values |

### `parallel.rs` — Pure Collective Helpers

**Location**: `crates/actor/src/parallel.rs`

All stateless collective logic lives here, not in the service layer. The actor-service imports and delegates; the service itself only orchestrates (shard group lookup, parallel fan-out, temp sender lifecycle).

**Public API**:
- `reduce_values(values, reduction)` — Apply `CollectiveReduction` to a slice of `serde_json::Value`
- `select_collective_value(response, target)` — Extract value from message payload via dot-path
- `build_collective_message(message_type, payload, headers)` — Construct a proto `Message` for collective ops
- `scatter_stats_from_results(shard_count, results)` — Compute `ScatterGatherStats` from parallel results
- `shard_query_responses_from_results(results)` — Convert raw result tuples to `ShardQueryResponse` vec
- `shard_group_config(group)` — Extract `DataParallelConfig` from `ShardGroup`
- `resolve_timeout(timeout_ms)` — Convert optional `u64` milliseconds to `Duration` (defaults to `DEFAULT_SHARD_TIMEOUT_SECS`)
- `default_shard_timeout()` — Returns `Duration::from_secs(DEFAULT_SHARD_TIMEOUT_SECS)` (30 s)

**Type alias**:
```rust
pub type ParallelResult = (u32, String, Duration, bool, String, Option<Message>);
// (shard_id, actor_id, latency, success, error, response)
```

**Design constraint**: No new dependencies added to the actor crate; functions are stateless and unit-tested in `parallel.rs` itself. Integration tests remain in `crates/services/tests/`.

### MPI → PlexSpaces Conceptual Mapping

| MPI Concept | PlexSpaces API |
|-------------|---------------|
| `MPI_Bcast` | `BroadcastShardGroup` |
| `MPI_Reduce` | `ReduceShardGroup` |
| `MPI_Allreduce` | `AllReduceShardGroup` |
| `MPI_Barrier` | `BarrierShardGroup` |
| `MPI_Scatter` + `MPI_Gather` | `ScatterGather` (existing) |
| `MPI_Comm_spawn` | `SpawnActors` |
| `MPI_Map` | `MapShardGroup` (existing) |

**See Also**: [Go mpi_collectives example](../examples/go/apps/mpi_collectives/README.md), [SDK: Collective APIs](sdk.md#collective--parallel-shard-group-apis)

## Scaling Benchmarks and Parallel Efficiency

When evaluating how well a ShardGroup scales, two complementary modes expose different properties of the system.

### Strong Scaling

**Definition**: Fixed total work is divided among an increasing number of shards. Each additional shard receives a smaller slice of the problem.

- `batch_size = total_logical_actors / shard_count` (shrinks as shards grow)
- One scatter-gather round-trip per benchmark round, regardless of shard count
- Expected behaviour: throughput rises initially as parallelism increases, then falls as coordination overhead dominates (Amdahl's law)
- Use case: finding the optimal shard count for a given workload

### Weak Scaling

**Definition**: Each shard always processes the same amount of work; total problem size grows proportionally with shard count.

- `batch_size = actors_per_shard` (constant at every shard count)
- Expected behaviour: throughput stays flat and `Eff% ≈ 100` if the system scales without coordination penalty
- Use case: verifying that adding capacity handles proportionally larger problems

**Key distinction**: Strong scaling measures coordination overhead for the same problem. Weak scaling measures whether the system handles a proportionally larger problem without slowdown.

### Benchmark Metrics

| Metric | Formula | Goal |
|--------|---------|------|
| `Req/s` | `total_requests / wall_time_s` | Higher is better |
| `Wall ms` | End-to-end elapsed time | Lower is better |
| `p50/p95/p99` | Per-request latency percentiles | Lower tail = more predictable |
| `Compute ms` | Time spent in worker computation | Represents useful work |
| `Coord ms` | Wall time − compute time | Represents framework overhead (gRPC RTTs, scheduling) |
| `Comp%` | `compute / (compute + coord) × 100` | Higher = less coordination waste |
| `Gran` | `compute / coord` (granularity ratio) | >1.0: compute dominates; <1.0: coordination dominates |
| `Eff%` | `actual_rps / ideal_linear_rps × 100` | 100% = perfect linear scaling; baseline = smallest shard count |

**Granularity ratio** (`Gran`): The most important single diagnostic. A ratio below 1.0 means each scatter-gather RTT spends more time in framework overhead than in the actor work itself — increase `batch_size` (more logical actors per shard per round-trip) or increase compute intensity.

**Batching to improve Gran**: Because each ScatterGather call is one gRPC RTT shared across all shards, processing `N` logical work items in a single call amortises the coordination cost by a factor of `N`. In the parallel AI inference examples the benchmark sends `batch_size` logical actor IDs per shard message; the worker runs one model pass and reports `batch_size` items processed. This models real batched inference where multiple inputs are fused into a single forward pass.

### WASM Benchmark Ops (parallel_ai_inference)

The `parallel_ai_inference` WASM application (Rust and Python) exposes a `benchmark` actor with these ops:

| Op | Description |
|----|-------------|
| `run_shard_benchmark` | Quick sanity benchmark over small shard counts |
| `run_scaling_benchmark` | **Strong scaling**: fixed total `logical_actor_count` divided among `shard_counts`; `batch_size` shrinks per shard |
| `run_weak_scaling_benchmark` | **Weak scaling**: fixed `logical_actor_count` per shard; `batch_size` constant; total problem grows |
| `run_collective_benchmark` | Exercises MPI-style collectives (broadcast, barrier, reduce, allreduce) |
| `get_results` | Returns all stored benchmark results |

**run_scaling_benchmark request fields**:

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `shard_counts` | `[int]` | `[2,4,8,16,32]` | Shard counts to benchmark |
| `requests_per_shard` | `int` | `4` | Rounds (scatter-gather RTTs) per shard count |
| `warmup_requests` | `int` | `2` | Warmup rounds (excluded from stats) |
| `logical_actor_count` | `int` | `200` | Total logical work items (divided by shard_count for strong scaling) |
| `payload_size_bytes` | `int` | `262144` | Bytes per request (simulates model input size) |
| `model_type` | `string` | `"large"` | Computation intensity: `"small"`, `"medium"`, `"large"` |
| `work_multiplier` | `int` | `10` | Scales compute iterations |

**run_weak_scaling_benchmark** uses the same fields; `logical_actor_count` is interpreted as actors *per shard* so the total problem grows with `shard_count`.

**See Also**: [Python parallel AI inference](../examples/python/apps/parallel_ai_inference/README.md), [Rust parallel AI inference](../examples/rust/apps/parallel_ai_inference/README.md)

## Workflows

### Workflow Definition

```rust
struct OrderWorkflow {
    order_id: String,
    steps: Vec<WorkflowStep>,
}
```

### Workflow Steps

```rust
enum WorkflowStep {
    ActorTask {
        actor_id: ActorId,
        method: String,
        params: serde_json::Value,
    },
    Parallel {
        branches: Vec<Vec<WorkflowStep>>,
    },
    Choice {
        conditions: Vec<ChoiceCondition>,
    },
    Wait {
        duration: Duration,
    },
}
```

### Execution Model

```mermaid
sequenceDiagram
    participant Client
    participant Executor
    participant Storage
    participant Step1
    participant Step2
    participant Step3

    Client->>Executor: Start execution
    Executor->>Storage: Create execution (PENDING), then RUNNING
    Executor->>Storage: Record step 1 attempt
    Executor->>Step1: Execute step 1
    Step1-->>Executor: Result
    Executor->>Storage: Complete step 1 attempt

    Executor->>Storage: Record step 2 attempt 1
    Executor->>Step2: Execute step 2
    Step2-->>Executor: Error
    Executor->>Storage: Fail step 2 attempt 1
    Note over Executor: Retry policy backoff
    Executor->>Storage: Record step 2 attempt 2
    Executor->>Step2: Execute step 2
    Step2-->>Executor: Result
    Executor->>Storage: Complete step 2 attempt 2

    Executor->>Step3: Execute step 3
    Step3-->>Executor: Result
    Executor->>Storage: Complete step 3, write output, mark COMPLETED
    Executor-->>Client: Execution id
```

**Features**:
- **Recorded**: every status change, step attempt and signal is written to the workflow storage
  as it happens, so an execution can be queried and taken over after its owner stops
  heartbeating; `execute_from_state` RESUMES it: the walk is replayed from the first step and
  steps with a COMPLETED row in the history are skipped (the step that was in flight runs
  again, so its side effects must be idempotent; see "Resume after a crash" below)
- **Retry**: a task step is retried after the retry policy's backoff (exponential with jitter,
  `plexspaces_common::compute_backoff`), one step record per attempt
- **Concurrency**: parallel branches and map items run inside the execution's own future (a
  `FuturesUnordered`); dropping the execution future drops them. A parallel step may have at
  most `MAX_STEP_WIDTH` (1,000) branches and a map step that many items; a definition above the
  limit is `InvalidDefinition` at save and when an execution starts or resumes, on SQL and
  DynamoDB alike. A map without `max_concurrency` runs `DEFAULT_MAP_CONCURRENCY` (64) items at
  once, not all of them
- Task steps are run by a built-in simulator driven by the step's `action` config; invoking
  actors from a task step and compensation (`on_error`) are not implemented

### Workflow Storage, Tenancy and Recovery

`WorkflowStorage` is the single storage contract (20 required methods plus 4 provided
convenience wrappers; `async_trait`). The executor, `WorkflowActor`, the `WorkflowService`, the
dashboard and crash recovery hold an `Arc<dyn WorkflowStorage>`; SQLite/PostgreSQL
(`SqlWorkflowStorage`) and DynamoDB (`DynamoDBWorkflowStorage`) are its two implementations.
Details are in the [workflow crate README](../crates/workflow/README.md).

**Choosing the backend**: `RuntimeConfig.workflow_provider` (proto field
21, `StorageProviderConfig`) selects `sqlite`, `postgres` or `dynamodb`; unset means the shared
`runtime.db`. `create_workflow_storage_from_runtime` resolves it (the dashboard service's
`open_workflow_storage` calls it). A SQL provider that carries its own database is migrated at
open; the shared `db` is migrated by the node. `dynamodb` needs a build with the `ddb-backend`
feature (`plexspaces-services/ddb-backend`, forwarded by `plexspaces-node/ddb-backend` and the
root package) and is otherwise a configuration error at startup, as is `redis` (no Redis
workflow backend): a silent fallback would store workflows somewhere the operator did not ask
for. Each storage opens its own pool on the configured database, like the key-value and lock
stores.

**One behaviour on both backends** (checked by the shared conformance suite
`crates/workflow/tests/suite/storage_scenarios.rs`, run on SQLite always and on DynamoDB Local
with `--include-ignored`): the tenant scope and the definition keys are validated by one shared
helper (`#` or empty tenant/namespace: `PermissionDenied`; `#` or empty definition id/version:
`InvalidDefinition`); deleting a referenced definition is `InvalidDefinition`; labels are stored
and returned; listings have one order; the name prefix is literal and case-sensitive; the stale
scan returns only PENDING and RUNNING; ids that are ordered are monotonic ULIDs per storage
instance. Rejected alternatives: validating only in DynamoDB (data written under SQL could not
move to DynamoDB), and `LIKE ... ESCAPE` for the prefix (SQLite's `LIKE` ignores ASCII case).

A node that shuts down gracefully calls `release_ownership` for its tenant scopes: the RUNNING
executions it owns lose their owner and their heartbeat is reset to the epoch, so they count as
stale at once and another node can claim them immediately instead of after the heartbeat
threshold.

**Pre-release schema**: the migrations (`010`/`011`), the in-memory schema and the DynamoDB table
layouts are edited in place, with no compatibility with earlier builds. Databases and DynamoDB
tables created by an earlier build must be recreated; on already-migrated databases sqlx also
rejects the edited migrations by checksum, and rows written before the `Struct` to `Value`
change of the proto are not readable.

- **Tenant scope**: every call takes the caller's `RequestContext`. An empty tenant or namespace is
  refused with `WorkflowError::PermissionDenied` (gRPC `PERMISSION_DENIED`), never read as "any".
  Definitions are keyed by `(tenant_id, namespace, id, version)`.
- **JSON values**: step configs, inputs, outputs and signal payloads are `google.protobuf.Value`;
  JSON integers beyond +/-2^53 are rejected on write with `WorkflowError::Serialization`.
- **Recovery**: the only cross-tenant read is `list_stale_executions`, which takes a
  `RecoveryScope` (built from the system scope by the node's recovery code; a documented
  call-site proof, not a barrier against hostile in-process code). A stale execution is
  taken over with the atomic `claim_stale_execution`; a node that lost an execution learns it from
  `update_heartbeat` returning `ConcurrentUpdate`.
- **Poison executions** (an execution whose resume never succeeds) are bounded by two columns of
  the execution row, `resume_attempts` and `not_before` (proto `WorkflowExecution` fields 16 and
  17, output only), the model of a queue's maximum receive count plus visibility timeout.
  `claim_stale_execution` takes a `ClaimDecision`: `Resume { expected_attempts, retry_delay_secs }`
  or `Exhausted { expected_attempts, reason }`, and returns the attempt count after the write.
  One conditional write checks in flight, stale, NOT backed off (`not_before` unset or reached)
  and `resume_attempts = expected_attempts`, then, for a resume, increments the counter and sets
  `not_before = now + delay`, or, for an exhaustion, makes the execution FAILED with the reason
  as `error` (final) and CLEARS the owner (`node_id` NULL on SQL; on DynamoDB the same update
  removes `node_id`, `recovery_shard` and `node_owner`), so the node that last ran it fails its
  next heartbeat with `ConcurrentUpdate` and stops; the reason already says why (rejected: keeping
  the owner as "who ran it", a zombie's heartbeat would still match). The reason has no NUL byte
  and at most 2,048 bytes (`InvalidDefinition` otherwise, on both backends). A resume's retry
  delay must be 1 to 31,536,000 seconds, one year (`InvalidDefinition` otherwise, on both
  backends): zero is refused because the first heartbeat in the same second would reset the
  attempt count the claim just earned, and the cap keeps `now + delay` far from overflow. The
  runner builds the exhaustion reason so that it is always accepted: it truncates it to 2,048
  bytes (on a character boundary) and replaces a NUL byte with U+FFFD. Of several claimers
  exactly one wins; the loser gets `ConcurrentUpdate`.
  `list_stale_executions` does not list a backed-off row (the filter is in the SQL `WHERE`, on
  the database's clock, the same clock as the staleness test; on DynamoDB a `FilterExpression` on
  the recovery index query, which projects `not_before`; that scan's time is the client clock,
  and the table read that follows (`confirmed_stale`) drops a candidate whose item carries a
  `not_before` in the future, because the index may lag the table), so poison rows cannot fill
  the pages of a scan ahead of healthy ones. A heartbeat that arrives after `not_before` (the run
  outlived the backoff) and `release_ownership` reset the counter and clear `not_before` (SQL:
  CASE in the heartbeat UPDATE; DynamoDB: a second conditional update after the beat, one
  extra write per heartbeat). The CLAIMER counts, so a panic, an error return and a kill are
  counted alike. The runner owns the formula (`resume_backoff_initial * 2^attempts`, capped,
  20 % jitter via `compute_backoff`) and passes the delay, so the storage stays deterministic.
  Rejected: a per-process failure map (lost on restart, not shared between nodes, and the poison
  rows stayed at the head of every scan), a counter without an owner or a not-before time, and
  a `now` argument on the scan (a caller clock would disagree with the claim's). Existing
  databases and DynamoDB tables must be recreated.
- **DynamoDB indexes**: `scope_index` on the definitions table serves `list_definitions`;
  `status_index` and `node_index` (per tenant and namespace) serve the execution listings;
  `recovery_index` is sparse and sharded and projects its keys and `not_before` (partition
  `recovery_shard` =
  `{status}#{0..8}`, a stable hash of the execution id; sort `last_heartbeat`): the shard
  attribute exists only while an execution is PENDING or RUNNING and every other status removes
  it, so the stale scan queries eight shards per status and reads only in-flight executions
  whose heartbeat is old (the same sparse, sharded pattern as the journaling reminders index).
  Indexes are eventually consistent, so none is used on a read-your-write path: base-table
  reads (definition, execution, step, history, the versions of a definition and
  `delete_definition` without a version, which query the definition's own partition) are
  strongly consistent, and only `list_definitions` may lag. The stale scan only nominates
  candidates: each is read from the table and re-checked, and `claim_stale_execution` checks
  status and staleness again with a conditional write. Definition ids and versions must not
  contain `#`, the key delimiter. The keys-only, non-sparse `definition_index` (partition
  `definition_ref` = `{tenant}#{namespace}#{definition_id}#{definition_version}`, sort `pk`;
  written at creation, never changed) lets `delete_definition` refuse a definition version that
  executions of the caller's scope still reference, with `InvalidDefinition` naming the id and
  version, as the SQL foreign key does (an empty version refuses if any version is referenced and
  deletes nothing). It is a check followed by a delete over an eventually consistent index, not
  an atomic step: an execution created in that window can reference a deleted definition and
  fails later with `NotFound` for the definition; a per-definition reference marker was rejected.
  Shard hashing for `recovery_index` and the journaling reminders indexes is the one FNV-1a
  `plexspaces_common::stable_bucket`, stable across processes, platforms and releases; changing
  it re-shards existing data.
- **Recovery semantics**: a taken-over execution is resumed (next subsection).
  `list_stale_executions` takes an optional `(tenant, namespace)` filter next to the
  `RecoveryScope`, so a per-tenant recovery service never loads other tenants' rows.
- **Resume after a crash** (code `crates/workflow/src/resume.rs`,
  `heartbeat.rs`, `executor.rs`):
  - *Replay and skip.* `execute_from_state` and the actor's `Resume` message read the step
    history ONCE with the execution's own `RequestContext` (never the `RecoveryScope`, which
    stays out of the executor), replay the walk from step 0 and skip every step that has a
    COMPLETED row, feeding its recorded output to the next step. A skipped choice step supplies
    its recorded `choice_taken`, so the path is re-derived, not stored. One rule in the task
    runner serves top-level tasks, parallel branches and map items (`{step}-item-{i}`); a
    COMPLETED parent skips all its branches or items, an unfinished parent reuses the COMPLETED
    ones. Rejected: a persisted cursor (it could disagree with the history) and re-running
    everything.
  - *Replay guard.* A recorded step is reused only if its recorded input equals the recomputed
    input (numbers compared by value); otherwise it runs again and a warning is logged. A
    definition changed under the same version is caught only by this guard.
  - *In-flight steps.* A row left RUNNING by the crashed attempt is closed as CANCELLED with
    "interrupted; superseded by attempt N" (no new trait method: `complete_step_execution`
    takes a status and an error) and the step runs as attempt N, the highest recorded attempt
    plus one. The interrupted attempt counts against `max_attempts`, but the resumed step always
    gets at least one attempt (otherwise a step without a retry policy could never be resumed).
    Delivery is therefore at-least-once for the step that was in flight: its side effects must
    be idempotent.
  - *Heartbeat.* `execute_from_state_with_heartbeat` and `start_execution_with_heartbeat` take
    an `ExecutionHeartbeat` (node id, `Clock`, interval: default 30 s, clamped to 100 ms..1 h).
    The beat is a future polled in the same `select!` as the walk, not a task, so it cannot
    outlive the execution and dropping or aborting the execution ends it. The interval is a tokio
    timer (a `Clock` cannot sleep); the `Clock` stamps the last good beat for the warning. A failed
    beat is logged at warn (tenant, namespace, execution, node, `silent_ms`) and retried;
    `ConcurrentUpdate` (another node owns the execution) drops the walk, which aborts the
    tasks of a parallel or map step, and returns `WorkflowError::ConcurrentUpdate`; `NotFound`
    and `PermissionDenied` also end the run. Choosing the interval: about a third of the stale
    threshold.
  - *Graceful shutdown.* `release_ownership(ctx, node_id)` (per scope) makes the node's
    executions claimable at once. The owner of the node id and the scopes is the node's
    `WorkflowRunner` (next subsection), which calls it once per scope after its runs have ended.
    Executions a shutdown aborts keep their RUNNING rows, the same state as a crash, which the
    resume handles.
  - *Known failure modes.* A signal consumed by a step RUNNING at the crash is lost (the
    storage keeps no consumed signals); a RUNNING wait restarts its full duration; step, branch
    and item ids must be unique (refused at save and at start, below); an unreadable
    history fails the resume with a `Storage` error and never restarts from step 0; a step with
    only FAILED rows runs again as the next attempt.
- **Write fencing and resume safety**:
  - *Compare-and-set, no new trait method.* `complete_step_execution` applies only while the
    step is RUNNING (SQL `AND status = 'RUNNING'`; DynamoDB condition on the status), and the
    status and output writes of an execution apply only while it is not final (COMPLETED,
    FAILED, CANCELLED, TIMED_OUT; SQL `status NOT IN (...)`, DynamoDB `NOT (#status IN (...))`).
    A refused write is `ConcurrentUpdate`, so a zombie executor cannot overwrite the CANCELLED
    row a resume closed or turn a CANCELLED execution into COMPLETED. This makes moot the
    difference in how a close treats the output column (SQL clears it, DynamoDB keeps it): a
    closed row is never rewritten. Rejected: a guarded final-write trait method (the trait stays
    at 20 required methods) and a read-then-write in the executor (not atomic). Behaviour change,
    both backends: a finished execution can no longer be cancelled or given an output
    afterwards (gRPC `CancelExecution`: `FAILED_PRECONDITION`).
  - *The loser stops.* An executor whose write is refused aborts its parallel/map tasks and
    returns `ConcurrentUpdate` without marking the execution FAILED; for
    `start_execution_with_heartbeat` the message names the execution id. A refused close in
    `supersede_interrupted` means the row completed meanwhile: it is left as it is and the step
    runs as the next attempt.
  - *Plain vs heartbeat resume.* `execute_from_state` is single-caller and claim-only: it refuses
    a final execution (`WorkflowError::Execution`) and is not safe next to another resume of the
    same execution. `execute_from_state_with_heartbeat` beats once before it reads the history
    (ownership proof) and then every interval; it is the multi-node-safe one.
  - *Limits.* Zombie window of up to one interval plus a database call (the new owner's resume
    closes the zombie's rows; its side effects are not fenced); the interval must be well below
    the stale threshold (the example checks threshold / 3); SQLite heartbeats have whole-second
    resolution and `claim_stale_execution` compares with a strict `>`; the heartbeat shares the
    walk's task, so a blocking step also stops the beats (the node-level runner does not change
    that; a spawned heartbeat task is the remedy, not done); `release_ownership` only after the
    owner's runs have stopped, RUNNING rows only. A lost claim is expected, not a failure.
  - *Definition validation.* Step ids, branch ids and map item ids (`{step}-item-{i}`) share one
    namespace; one helper (`validate_definition`) refuses repeats with `InvalidDefinition`, called
    from `save_definition` on both backends and when an execution starts or resumes.
  - *History is all or nothing.* `get_step_execution_history` fails with a `Storage` error naming
    the row when any row is unreadable (SQL and DynamoDB), now per page; `ResumeLog::load` reads
    every page and fails the whole load if one page fails (see [Paging](#paging)).
  - *Verification status.* The conformance suite has run on SQLite only; DynamoDB (`#[ignore]`)
    and PostgreSQL parity is unverified until those suites have been run.
- **Signals**: `check_signal` consumes one signal atomically (SQL `DELETE ... RETURNING`,
  DynamoDB conditional delete returning the old item), oldest first, so concurrent consumers
  receive distinct signals; a stored payload that is not valid JSON is consumed and skipped
  with a warning.

### The node-level workflow runner

`WorkflowRunner` (`crates/workflow/src/runner.rs`, `runner/{config,metrics,supervisor}.rs`) owns
the executions ONE node runs. It is node-agnostic (storage, node id, `Clock`, `RunnerConfig`);
the node holds one instance in a field next to its other stoppable tasks
(`crates/node/src/node/workflow_runner.rs`), there is no `ServiceLocator` member. Design:

- **One start path.** The executor's `start` is `create_new` (validate the definition, create
  the execution, owned by the node) followed by `run_new`; the runner calls the halves apart so
  that `start` returns the id at once and the run is detached; `start_execution*` call both.
- **Live runs** are a map keyed by `(tenant, namespace, execution id)`; the scope is part of the
  key, so tenant A cannot cancel tenant B's run. Each run's task holds a guard whose `Drop`
  removes the entry and records the outcome, also when the task is aborted or panics. Two
  semaphores bound concurrency: `max_concurrent_runs` (started here) and `max_concurrent_resumes`
  (taken over), so recovery cannot starve starts or the other way round. A start at the limit is
  `RunnerError::AtCapacity`, after `close()` `RunnerError::ShuttingDown` (typed errors of the
  runner; rejected: a new `WorkflowError` kind, which needs a proto enum value).
- **Heartbeat** is the executor's (`execute_from_state_with_heartbeat`); the runner never beats
  separately.
- **Supervisor** (stale scan): every `scan_interval` (a sleep after each scan, jittered down by up
  to 20 %, first scan at once) it builds the `RecoveryScope` (the one place a system-admin
  context is made; never on a request path) and pages `list_stale_executions` for RUNNING and
  PENDING with `limit = min(free resume capacity, MAX_PAGE_SIZE)`. Per row: skip if live here,
  claim with the context the row came back with (`claim_stale_execution`: a resume with the
  attempt count the row carried and the next backoff, or an exhaustion when the count has reached
  `max_resume_attempts`, which fails the execution and counts
  `workflow_claims_total{result="exhausted"}` and `workflow_executions_exhausted_total`), resume
  detached. Only as many rows as free permits are claimed, so unclaimed rows stay stale for other
  nodes (load spreading). No cursor is kept between scans (claimed rows leave the stale set); the
  cursor is followed within one scan while capacity remains, at most 100 pages. A lost claim
  (`ConcurrentUpdate`) is expected and only counted. A storage error backs the next scan off
  (1 s doubling to 8 scan intervals, jittered, reset on success).
- **One task per run, plus a heartbeat task.** The branches of a parallel step and the items
  of a map step are polled INSIDE the run's own future (`WorkflowExecutor::run_tasks`, a
  `futures::stream::FuturesUnordered`, which polls only the branches that were woken; a map
  still runs its items in batches of `max_concurrency`). Aborting or dropping the run drops
  every branch synchronously, so joining the run task proves that no branch can still write for
  the execution, which is what "never release while something can write" needs. Rejected:
  spawned `JoinSet` tasks (they end later and independently of the run's task) and a
  hand-written poll loop (O(n) per wake-up). Trade-offs: the branches of one run share its task
  (I/O-bound steps interleave; a CPU-bound step does not use several threads), a branch that
  blocks stalls the whole run, and a branch that panics panics the run (reported `failed`; a
  resume recovers it) instead of failing one branch.
  The heartbeat is NOT part of that future: it is a task of its own (`HeartbeatTask`), owned by
  the run, so a branch that computes or blocks inside one poll cannot make a peer claim a live
  run. The run aborts and awaits the task when it ends, and a dropped run aborts it. The runner
  gives the heartbeat a lease (`RunLease`) that keeps the run in the live map until the
  heartbeat task has really ended, so the join of a stop covers the heartbeat too and nothing
  writes for the execution after the release. A claim the heartbeat task finds lost is sent over
  a channel the run selects on: the run drops its branches and returns `ConcurrentUpdate`.
  Rejected: polling the heartbeat in the run's `select!` (starved by a blocking branch).
- **Step width.** A parallel step may have at most 1,000 branches and a map step 1,000 items
  (`MAX_STEP_WIDTH`), enforced by the shared definition validation at save and at start (and
  resume); a map without `max_concurrency` runs 64 items at once (`DEFAULT_MAP_CONCURRENCY`).
  Reason: the executor holds a future per branch and starts a storage write for each, so an
  unbounded step is an unbounded memory and connection demand taken from a definition author.
- **Cancel** aborts the live task FIRST, waits until the task has ended and the guard removed
  the map entry (the entry stays in the map meanwhile, so `wait_until_idle`, the drain and a
  concurrent `stop_and_release` still see the run), then writes CANCELLED (compare-and-set, so a
  finished execution is refused with `ConcurrentUpdate`). The abort comes before the write's
  validation: an unknown or final execution is refused only after the run is stopped. If the
  caller drops the `cancel` future between the abort and the write the execution stays RUNNING
  with a dying heartbeat and the supervisor may resume it after the stale threshold. An
  execution that runs on another node is only marked CANCELLED; that node's run stops at its
  next version-checked write or heartbeat (not exercised against two real nodes).
- **Resume** (`WorkflowRunner::resume`, used by `WorkflowActor`'s `Resume`; an execution owned by
  another node is claimed first and counted like the scan's claim, one this node already owns is
  resumed without a claim and NOT counted against `max_resume_attempts`, a known limit: the
  unattended path, the stale scan, is bounded): refused when the
  runner is closed, at `max_concurrent_resumes`, or when this node already runs the execution;
  an execution owned by another node is claimed first (works only once that owner's heartbeat is
  stale), then run detached under the heartbeat like a takeover by the supervisor, in the live
  map, joined at shutdown. `Resumed` means "resume started". A fresh execution nobody owns is
  not stale and is not resumable this way (use `Start`).
- **`scan_once(&RecoveryScope)`** is public for one-shot recovery by tools and tests, but needs
  the cross-tenant proof as an argument (the same call-site proof as the storage API); the
  supervisor builds its own. It claims nothing once the runner is closed. A claim won but not
  resumed because the runner closed in between is logged and recovered after the stale
  threshold (no unclaim: `release_ownership` is per node and scope, too broad). A tool recovers
  completely by looping `scan_once` + `wait_until_idle` until a scan claims nothing (one scan
  claims at most `max_concurrent_resumes`).
- **No per-tenant quota (HARD PREREQUISITE of mounting `WorkflowService`).** `max_concurrent_runs`
  is node-wide, so one tenant can exhaust it for all. A per-tenant limit is not built.
- **Orphan PENDING row.** If a caller drops `start` after the execution was created and before
  the run was spawned, the PENDING row stays owned by this node and is run by the scan once its
  heartbeat is stale.
- **Stop policy** (`close()` in the shutdown's prepare step, `stop_and_release(deadline)` first in
  the applications stage): refuse starts and stop the supervisor, optionally drain
  (`drain_seconds`, bounded by the deadline), abort every live run, JOIN every run task, THEN
  `release_ownership` once per distinct scope of the runs that were live. Never before every task
  has ended. If the deadline passes mid-release the remaining scopes stay owned (peers take them
  after the stale threshold, like after a crash); they are logged, returned in `StopReport` and
  counted as a timeout of the `applications` stage (no new stage label).
- **Metrics** through the `RunnerMetrics` trait (the workflow crate has no metrics dependency;
  the node implements it), tenant/namespace labels bounded by `BoundedScopes`; see
  [Metrics](metrics.md#workflow-runner). **Health**: a non-critical readiness check.
- **Delegation.** `WorkflowActor` start/cancel go through the runner (its `active_executions`
  field, never filled, is gone; `WorkflowActor::new` takes a runner); `WorkflowServiceImpl`
  `StartExecution`/`CancelExecution` too ([services](services.md#workflow-service)): a start
  returns the id with the execution RUNNING instead of blocking until it ended.
- **Known limits.** *Poison executions* are bounded by the stored resume-attempt counter (see
  "Workflow Storage, Tenancy and Recovery" above); a claim won but never resumed because the
  runner closed still counts. *Cross-node cancel* only writes CANCELLED. *A blocking branch* stalls its
  run (not its heartbeat, which runs on a task of its own; the beats stop only if every worker
  thread is blocked). *The outcome metric of a finished run costs
  one read.* The scan is cluster-wide: every node with a runner scans every tenant.

## Object Registry Listings and Dashboard Visibility

**Indexes edited in place; existing databases must be recreated.** The object-registry indexes were edited in place in `db/migrations` 002 and in the repository schema (DynamoDB `node_index` now also projects the object type and category so a discover that names a node is served by a query plus a batch get instead of a filtered scan), with no follow-up migrations: existing databases and tables must be recreated. See the [actor README](../crates/actor/README.md#object-registry).

**Namespace-filtered discovery.** `DiscoverOptions.namespaces` (and the repository's `DiscoverFilter.namespaces`) restricts a discover to the rows of the listed namespaces, in the storage query of every backend (SQLite `namespace IN (...)`, PostgreSQL `namespace = ANY($n)`, DynamoDB `#ns IN (...)` on the scan and node-index paths; the type index already pins one namespace and is left for a restriction that contains it). Decision: filter in the query, not after the read, so keyset paging, the `limit + 1` `has_more` probe and counts stay exact; rejected: re-fetching until a page fills, which makes pages approximate and a page boundary depend on other namespaces' rows. The field is `Option<Vec<String>>`: `None` filters nothing and `Some(empty)` matches no row, so every backend answers `discover` and `count` with an empty result without building a query (`DiscoverFilter::matches_no_namespace`, crate-private; the cursor is validated first, so a bad one is refused whatever the scope). The clause builders of the SQL backends and the scan plans of DynamoDB still translate the empty set to a condition no row satisfies (`1 = 0`, `= ANY(empty array)`, `attribute_not_exists(pk)`), so a path that skipped the early return fails closed instead of dropping the restriction; direct tests of those builders cover it. The DynamoDB tenant-wide restricted `Discover` is a filtered table scan; a per-namespace query on the type index would scale better and belongs with the backend work. A caller allowed no namespace therefore fails closed by construction and the gRPC service has no "read nothing" branch of its own; rejected: an empty `Vec` meaning "no filter", where one call site that forgot the special case would show a caller with an empty grant every namespace. The gRPC `Discover` and `ListObjectTypes` set it from the caller's grant when the request names no namespace, through `listable_namespaces(caller)` (one function returning the `DiscoverOptions.namespaces` shape; the set comes from `plexspaces_common::namespaces_grant_lists`, derived from the one grant rule; see [Security](security.md#namespace-authorization)). A page token carries only a key position, so one reused under another grant continues in that grant's own filtered view. The registry's point operations authorize only an object id that parses as a canonical actor id (`authorize_if_canonical`): registry ids are arbitrary strings such as `worker@host` and the registry keys by the context's namespace. The dashboard's application and object lists set it the same way (`GetApplications` and `GetObjects` pass `listable_namespaces(caller)`), and filter the other tenant-wide views in memory with `RequestContextExt::can_see_namespace` (the point rule as a boolean); see "Dashboard namespace visibility" below.

**Dashboard namespace visibility.** The dashboard service builds ONE caller context per request (`DashboardServiceImpl::dashboard_caller`, from the request metadata and the layer's `AuthLayerApplied` marker, so gRPC and the HTTP routes behave the same; the HTTP handlers that read a store directly call the same function) and derives everything from it. Decisions:

- **Lists filter, point reads authorize.** Tenant-wide views (applications, objects, actors, summaries) show the rows of the namespaces the caller's grant lists; a view of one `(tenant, namespace)` (key/value, tuple space, blobs, workflows) derives a context with `point_ctx` (the namespace the request body names, else the header's, authorized against the CALLER before the derived context exists), so a restricted token that names no namespace is refused. A namespace a list request names (the `namespace` field or query parameter) is authorized first and is `PermissionDenied`, never an empty list. `GetObjects` works in the caller's current namespace (`x-namespace`) when the request names none, while `GetApplications` and `GetActors` list every namespace the grant covers.
- **A node without authentication serves everything.** Lists and metrics use the system scope; the point views (and the dashboard actor stop) act in the no-auth tenant `default`, because the stores are keyed by an exact tenant. The blob list, the presigned link and the HTTP download share one scope function, `blob_scope`.
- **Registered namespace, not application name.** An application row is filtered and labelled by the namespace of its registry registration (`ApplicationInfo.namespace`, proto field 8; the application service registers every application under its own name and reports that name there), and its figures sum the series labelled with its tenant and that namespace. The summary and node dashboard count applications without reading live status.
- **Service links** are for tenant administrators only (a node without authentication gives every caller that role); members get `PermissionDenied`.
- **Metrics.** `MetricsVisibility` has three shapes (`All`, `Tenant`, `Namespaces { tenant, allowed }`), built by `of_caller` or `of_grant` from the one grant rule; `restrict` pins the tenant label, `filter_metrics`/`filter_text` apply the namespace set. `Namespaces` shows the tenant's user series (`plexspaces_user_`, no namespace label; the prefix is reserved for them) and hides any other namespace-less series of the tenant. A caller the layer did not authenticate sees everything (`All`). `GetMetrics`, the dashboard metric views and `/metrics` share it. Rejected alternative: each reader filtering on its own.
- **Peers.** A read forwarded to another node is a delegated call (wildcard grant): point reads are authorized before forwarding; tenant-wide metric rows are filtered again by the forwarding node; the object listing asks the peer for one namespace at a time (at most 64, the grant cap) and merges the answers in registry order, so pages are exact (`remote_objects_page`). A peer failure reaches the caller as a fixed message, the detail goes to the log. Rejected alternative: forwarding the caller's grant.
- **No unrestricted contexts for caller work.** The remaining `new_without_auth` calls in the dashboard service carry a `// system-scope:` reason (node topology keyed by tenant only; status lookups for rows already admitted; call metadata for a peer).

## Paging

Every list is keyset-paged; offset paging is not offered because it skips or repeats rows that
change before the offset. The contract lives once in `plexspaces_common::paging`
([crate README](../crates/common/README.md)); each storage defines only its own typed key
(ordering columns plus tenant, namespace and id) and encodes it for the shared token codec.

- **Request**: `page_size` and `page_token`; **response**: `next_page_token`. The empty token is
  the first page.
- **Sizes**: `MAX_PAGE_SIZE` 1000, `DEFAULT_PAGE_SIZE` 100. A service clamps what a client sends
  (0 or unset is the default, above the maximum is the maximum, negative is `INVALID_ARGUMENT`);
  a storage rejects a limit of 0 or above the maximum instead of correcting it, because a
  correcting storage hides a caller that forgot to bound its read. An HTTP query parameter or an
  optional field takes the same rule through `requested_page_size(Option<i32>)` (unset is 0);
  the blob list (`PageRequest.limit`), the dashboard `limit` query parameter, the tenant list,
  the `/api/v1/nodes` and the auth list routes answer a negative or non-integer value with 400
  (`INVALID_ARGUMENT` on gRPC). Not yet on this rule: the dashboard service `page_window`, the
  user service `page_bounds` and the journal `PageWindow` (default 50), which still treat a
  negative limit as unset.
- **Over-fetch**: a storage reads `limit + 1` rows; `Page::from_overfetch` keeps `limit` and
  sets `next` from the last kept row, so "is there more" costs no count query.
- **Short page rule**: a page with fewer rows than the limit does not mean the end (a backend
  such as DynamoDB filters after reading); only an absent `next_page_token` does.
- **Tokens**: `v1.` and the hex of the key, unsigned and scope-bound; see
  [security](security.md#page-tokens). The object registry (`DiscoverCursor`) and the five
  workflow storage lists (below) use it.
- **Offset/limit responses** (`PageRequest` / `PageResponse`, the dashboard listings and a few
  gRPC lists): `total_size` is the real total only when `total_size_known` is true. A listing
  that pages with a look-ahead instead of counting (the object registry, the blob store, the
  event history) reports `total_size_known = false` and `total_size = 0`, and `has_next` stays
  exact; a client shows "N+ shown" from `offset` and the page. Rejected alternative: a sentinel
  total of -1 (a client that ignores the convention shows a negative count). A `PageRequest`
  without a `limit` uses the default of 100 (maximum 1000), the same as `DEFAULT_PAGE_SIZE`.

### Workflow storage lists

`list_definition_versions`, `list_definitions`, `get_step_execution_history`,
`list_executions_by_status` and `list_stale_executions` take a
`PageRequest { limit, after }` (`crates/workflow/src/storage/paging.rs`) and return a
`Page<T>`. The contract is on the trait (`workflow_storage.rs`) and the same for both backends.

- **Orders, identical on both backends**, proven by the
  same conformance scenarios: versions by version in byte order; definitions by (id, version) in
  byte order (`COLLATE "C"` on PostgreSQL, in `ORDER BY` and in the comparison); steps by step
  execution id (ULID; SQL switched from (start time, id) so the backends agree, and the resume
  picks the reusable row by the HIGHEST ATTEMPT NUMBER, never by position, so a skewed clock
  cannot make an older attempt win); executions by (creation time, execution id) in ONE merged
  order across all statuses, also with a node or definition filter; stale executions by (last
  seen in whole seconds, tenant, namespace, execution id). A SQL page is
  `WHERE (a, b) > (?, ?) ORDER BY a, b LIMIT limit + 1`; labels are read for the page only.
- **Filters are in the query.** `list_executions_by_status` takes `definition_id:
  Option<&str>` next to the node filter (SQL `WHERE`; DynamoDB `FilterExpression`), and the
  services pass the request's `definition_id` down, so every page but the last is full and a
  token never accompanies an empty page that the filter caused (on DynamoDB except when the
  per-call read cap is hit: the page is then short but carries a cursor).
- **Node filter = in-flight executions only (identical on both backends).** A
  node-filtered listing holds the executions the node currently owns in a NON-FINAL status. On
  DynamoDB the status write that makes an execution final also removes `node_owner` (same
  conditional `UpdateItem`), so the node index holds in-flight work only and `release_ownership`
  and the listing do not read the node's history; SQL adds `status NOT IN (final statuses)` to
  the node filter. A node id is at most 1536 bytes (`MAX_NODE_ID_LEN`; the GSI partition key
  limit is 2048 bytes) on every backend.
- **Definition id character set.** An id or version holds no byte
  below `#` (0x23: control characters, space, `!`, `"`), no `#`, is not empty and at most 255
  bytes (`MIN_DEFINITION_BYTE`, `require_definition_part`), on every call and in every token id
  or version field. The DynamoDB sort key `{id}#{version}` then orders like the SQL
  `(id, version)` BY CONSTRUCTION, with no declared exception. A control
  character in ANY token field (tenant and namespace included) is a malformed token, checked in
  the workflow storage decode (not in the shared `plexspaces_common::paging` codec, whose
  object-registry wire format keeps its NUL handling).
- **DynamoDB layout** (compile-checked only, never run against DynamoDB Local; tables must be
  recreated): `status_index` is partitioned by `status_scope` (`{tenant}#{ns}#{STATUS}`,
  rewritten by each status write) and sorted by the immutable `created_key` (`{created_at, 20
  digits}#{execution id}`); `node_index` is partitioned by `node_owner`
  (`{tenant}#{ns}#{node}`, sparse: removed on release and on a final status) with the same sort
  key; `scope_index` is sorted by
  `definition_order` (`{id}#{version}`). Rejected: a status prefix in the sort key
  (`status_created`), because an `UpdateItem` cannot build a sort key from stored attributes
  without reading the item. Every continuation is a RANGE condition on an immutable sort key
  (`created_key > :after`), never an `ExclusiveStartKey`, so a cursor does not need the item it
  names to exist (a status change or delete between pages cannot break it) and a heartbeat
  cannot move a row in the status or node index. The streams of several statuses are merged
  by `storage/merge.rs` (a k-way merge in which a stream cut short has a horizon past which
  nothing may be emitted) into the SQL order; the token is one position
  `[tenant, namespace, creation time, id]`, the same shape as SQL's.
- **DynamoDB filtered reads are capped.** A `Query` with a `FilterExpression` is repeated from
  its `LastEvaluatedKey` until the page is full, but at most `MAX_QUERY_ROUNDS` (10) times per
  call (each request evaluates at most the missing items, about 10,000 for the largest page);
  then the page is short and carries its cursor, so one call never scans a whole partition. The
  stale scan's scope filter has the same cap.
- **Stale scan token (DynamoDB).** One cursor per shard query (up to 16: 8 shards times
  PENDING and RUNNING): the key of the last entry of that shard that was returned, or the
  `LastEvaluatedKey` DynamoDB gave a shard that was cut short with nothing to return. The shards
  are merged by (heartbeat, tenant, namespace, id); a finished shard has no cursor. Decision:
  one cursor per shard, not ONE merged position (which depended on a seek to a
  key that may not exist and on the order of index entries with equal keys): the token is
  larger (about 2 KB typical, `MAX_STALE_TOKEN_LEN` worst case; the stale scan is not exposed
  to clients, so the proto bound does not apply). Caveat, accepted for the claim loop: a
  heartbeat or claim between pages moves the row (seen again or missed by that sweep), and a
  page may hold fewer than `limit` items while `next` is present. `release_ownership` pages the
  node index 100 at a time by `LastEvaluatedKey`.
- **Token validation.** Every token is checked against its query: shape, scope (tenant and
  namespace, also for a cursor of a scoped stale scan), the key parts (a stale cursor's shard
  must be a wanted shard and the id must hash to it, a step id must belong to the execution, a
  version token must name the listed definition, a creation time must be a number, a
  PostgreSQL timestamp must be a year PostgreSQL has). A token is bound to its SCOPE only, not
  to the list it came from. Anything else is the shared malformed-token error.
- **Errors.** A limit of 0 or above `MAX_PAGE_SIZE`, a malformed, too long or unknown-version
  token, and a token of another tenant or namespace are all
  `WorkflowError::InvalidDefinition` ("invalid page token: ..."), which the services map to
  `INVALID_ARGUMENT`. Decision: the closest existing kind of "invalid argument"; rejected: a new
  error variant (it would change the proto error enum) and `PermissionDenied` for a foreign
  token (it would reveal that a token exists in another scope).
- **Key encoding and size.** A key is `[tenant, namespace, sort values..., id]`, each field
  escaped (`%` as `%25`, NUL as `%00`) and joined by NUL (a field that decodes to a control
  character is a malformed token); the worst-case token is 9193 characters, the `max_len` of every workflow and
  dashboard `page_token` / `next_page_token` (a unit test pins the number). The bound counts
  BYTES: tenant, namespace, definition id and version are refused above
  `MAX_KEY_FIELD_LEN` (255) bytes at every call that takes them (`PermissionDenied` /
  `InvalidDefinition`), so a token for any stored key fits.
- **SQL indexes** (in the creating schema files, `db/migrations/{sqlite,postgres}` and the
  in-memory schema; existing databases must be recreated): executions `(tenant_id, namespace,
  status | node_id | definition_id, created_at, execution_id)`, steps `(execution_id,
  step_execution_id)`, and on PostgreSQL definitions `(tenant_id, namespace, id, version)` with
  `COLLATE "C"` on the text columns that are ordered (the primary key has the default collation
  and cannot serve a `COLLATE "C"` ORDER BY); the default listing (every status, no filter) is
  served by `(tenant_id, namespace, created_at, execution_id)` (`COLLATE "C"` on PostgreSQL).
  The stale scan orders by a computed expression; an expression index is not possible on
  PostgreSQL (`EXTRACT(EPOCH FROM timestamptz)` is STABLE, not IMMUTABLE). The partial
  heartbeat index is NOT what serves it: the query's status list is a bound parameter and the
  planner cannot prove the index predicate for a generic plan (never checked with EXPLAIN).
  What serves it is the scope/status index (scoped scan) or the status index (cross-tenant
  scan): every in-flight row is read, tested for staleness and sorted per page, so the cost of
  a page is proportional to the in-flight rows, accepted because that set is small.
- **Time.** PostgreSQL `created_at` defaults to `now()`, the start time of the transaction: a
  long transaction stamps its executions with the time it began, which can sort them before
  executions committed meanwhile (the order stays total and stable). A zombie writer (a node
  that lost its execution) can still create a step row; its id carries its own clock and can
  sort before the new owner's rows: the attempt number is the reliable order.
- **Callers.** `ResumeLog::load` reads the history 500 rows at a time and fails the resume with
  a `Storage` error naming the execution past 100,000 rows; any failing page fails the whole
  load (no partial log). The services take `page_size` / `page_token`, clamp with
  `PageRequest::from_client` and return `next_page_token`. The latest version of
  a definition is found by reading every page of its versions and keeping the best (no dedicated
  storage method).

### Known unbounded paths

These paths do not follow the contract above; each would need a trait signature, a cursor and a
conformance scenario on every backend:

- Node registry persistence reads with a `limit: 1000` literal and no cursor
  (`crates/services/src/node_registry/persistence.rs`), and filters in memory in `lookup.rs`.
- Dashboard lists other than workflows (nodes, applications, actors, objects, blobs, key-value
  tuples) still use the offset helper `apply_pagination` / `page_window`
  (`dashboard_service/paging.rs`) over the full list.
- Label count, size and key bounds are not checked at the gRPC boundary (DynamoDB items are
  limited to 400 KB).
- `fetch_all` sites in the scheduler state store, key-value, blob repository, journaling SQL,
  user-service repositories and process-group service have not been audited for unbounded reads.

## Journaling

> **Comprehensive Documentation**: For detailed information on durability, journaling, recovery scenarios, channel-based mailboxes, and DLQ patterns, see [Durability Documentation](durability.md).

### Event Sourcing

All actor state changes are recorded as events:

```rust
pub struct JournalEntry {
    sequence_number: u64,
    timestamp: u64,
    event_type: String,
    event_data: Vec<u8>,
}
```

### Snapshots

Periodic snapshots for fast recovery:

```rust
pub struct Snapshot {
    sequence_number: u64,
    timestamp: u64,
    state: Vec<u8>,
}
```

### Replay

Deterministic replay from any point:

```rust
journal.replay_from(&ctx, actor_id, sequence_number).await?;
```

### Storage Backends and Sequences

`JournalStorage` has SQLite, PostgreSQL and DynamoDB implementations with one contract (`crates/journaling/tests/suite/storage_contract.rs` runs against all three):

- **Sequence assignment**: a `sequence` of 0 asks the storage to assign the next one for the actor; the call returns it, and replay reports it. The SQL backends compute `MAX(sequence) + 1` inside the `INSERT ... SELECT` and retry a lost race on the `UNIQUE(tenant_id, namespace, actor_id, sequence)` index; DynamoDB reads the actor's last sort key and writes with `attribute_not_exists(pk)`, retrying with jitter. No process-local counter exists, so any number of nodes can append to one actor.
- **Append-only**: an explicit sequence that already exists is `JournalError::SequenceConflict`, never an overwrite. Batches are all-or-none (SQL transaction; one DynamoDB `TransactWriteItems`, hence at most 100 rows).
- **Checkpoints**: the latest is the highest sequence. SQL keeps every checkpoint until `prune_checkpoints`; DynamoDB keeps one row per actor and ignores a save whose sequence is lower than the stored one.
- **DynamoDB limits**: items are at most 400 KB (larger records are `JournalError::Unsupported`), scope-wide statistics are unsupported, and a namespace purge reads the keys-only `scope_index` GSI (eight shards per table, eventually consistent) rather than scanning. Partition keys are `{tenant len}.{tenant}/{namespace len}.{namespace}/{actor id}`. Sort keys are `ENTRY#{sequence:020}` / `EVENT#{sequence:020}`; the reminders GSI is sparse and sharded into eight buckets by actor id. Full key design: `crates/journaling/src/storage/ddb/mod.rs`.
- **Schema**: SQLite applies `db/migrations/sqlite` itself when the store connects; PostgreSQL expects the node to have applied `db/migrations/postgres`; DynamoDB creates its tables on first use.
- **Tenant isolation**: every method takes the caller's `RequestContext` first; tenant and namespace scope all data (SQL: leading `tenant_id, namespace` columns in every key and index; DynamoDB: scoped partition key). An empty tenant is rejected. `query_due_reminders` is the only scope-less call (the node-wide dispatcher scan); returned registrations carry `tenant_id`/`namespace`. The reminder dispatcher leases a due reminder with `claim_due_reminder` and advances it with `update_reminder_if_matches` / `unregister_reminder_if_matches`, all compare-and-set on the stored fire time in milliseconds (see ReminderFacet).
- **Purge**: `purge_actor(ctx, id)` removes all four kinds of state for one actor; `purge_namespace(ctx)` removes exactly the context's tenant and namespace by equality.

### Journaling and Replay Flow

```mermaid
sequenceDiagram
    participant A as Actor
    participant DurabilityFacet
    participant Journal
    participant Snapshot
    
    rect rgb(240, 240, 240)
        Note right of A: Normal Execution
        A->>DurabilityFacet: Process Message
        DurabilityFacet->>Journal: Append Entry
        Journal-->>DurabilityFacet: Entry Stored
        DurabilityFacet->>A: Continue Processing
    end
    
    rect rgb(240, 240, 240)
        Note right of A: Periodic Checkpoint
        DurabilityFacet->>A: Request Snapshot
        A-->>DurabilityFacet: State Snapshot
        DurabilityFacet->>Snapshot: Save Checkpoint
        DurabilityFacet->>Journal: Mark Checkpoint
    end
    
    rect rgb(240, 240, 240)
        Note right of A: Recovery After Crash
        A->>DurabilityFacet: Initialize
        DurabilityFacet->>Snapshot: Load Latest Checkpoint
        Snapshot-->>DurabilityFacet: State
        DurabilityFacet->>Journal: Replay from Checkpoint
        Journal-->>DurabilityFacet: Entries
        DurabilityFacet->>A: Replay Messages
        A->>A: Reconstruct State
    end
```

## Supervision

### Supervision Strategies

```mermaid
graph TD
    subgraph OneForOne["OneForOne Strategy"]
        S1["Supervisor"] --> W1["Worker 1"]
        S1 --> W2["Worker 2"]
        S1 --> W3["Worker 3"]
        W2 -.->|"Crashes"| S1
        S1 -.->|"Restart Only W2"| W2
    end
    
    subgraph OneForAll["OneForAll Strategy"]
        S2["Supervisor"] --> W4["Worker 4"]
        S2 --> W5["Worker 5"]
        S2 --> W6["Worker 6"]
        W5 -.->|"Crashes"| S2
        S2 -.->|"Restart All"| W4
        S2 -.->|"Restart All"| W5
        S2 -.->|"Restart All"| W6
    end
    
    subgraph RestForOne["RestForOne Strategy"]
        S3["Supervisor"] --> W7["Worker 7"]
        S3 --> W8["Worker 8"]
        S3 --> W9["Worker 9"]
        W8 -.->|"Crashes"| S3
        S3 -.->|"Restart W8 & W9"| W8
        S3 -.->|"Restart W8 & W9"| W9
    end
    
    style S1 fill:#1e3a8a,stroke:#3b82f6,stroke-width:2px,color:#fff
    style S2 fill:#1e3a8a,stroke:#3b82f6,stroke-width:2px,color:#fff
    style S3 fill:#1e3a8a,stroke:#3b82f6,stroke-width:2px,color:#fff
    style W1 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style W2 fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#fff
    style W3 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style W4 fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#fff
    style W5 fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#fff
    style W6 fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#fff
    style W7 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style W8 fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#fff
    style W9 fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#fff
```

- **OneForOne**: Restart only failed child
- **OneForAll**: Restart all children
- **RestForOne**: Restart failed child and all after it

### Restart Policies

```rust
pub struct RestartPolicy {
    max_restarts: u32,
    within_duration: Duration,
    backoff: BackoffStrategy,
}
```

### Supervision Tree

```mermaid
graph TD
    RootSupervisor["Root Supervisor<br/>(OneForAll)"] --> Worker1["Worker1<br/>(Always Restart)"]
    RootSupervisor --> Worker2["Worker2<br/>(Transient)"]
    RootSupervisor --> Supervisor2["Supervisor2<br/>(OneForOne)"]
    
    Supervisor2 --> Worker3["Worker3<br/>(Always Restart)"]
    Supervisor2 --> Worker4["Worker4<br/>(Temporary)"]
    
    Worker1 -.->|"Crashes"| RootSupervisor
    Worker2 -.->|"Crashes"| RootSupervisor
    Worker3 -.->|"Crashes"| Supervisor2
    Worker4 -.->|"Crashes"| Supervisor2
    
    RootSupervisor -.->|"Restarts All"| Worker1
    RootSupervisor -.->|"Restarts All"| Worker2
    Supervisor2 -.->|"Restarts Only Worker3"| Worker3
    
    style RootSupervisor fill:#1e3a8a,stroke:#3b82f6,stroke-width:3px,color:#fff
    style Supervisor2 fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style Worker1 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Worker2 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Worker3 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Worker4 fill:#6b7280,stroke:#9ca3af,stroke-width:2px,color:#fff
```

### Application tenant

**Decision: `ApplicationManager::register(ctx, app)` binds a native application to the tenant of the caller's `RequestContext`.** `SpecApplication::bind_tenant` (called from `prepare_registration`) stamps the verified tenant when the spec names none, accepts a spec that names the same tenant and refuses another one with `ApplicationError::ConfigError` (both tenants named, nothing registered). The application's actor spawns, its shutdown context and the spawn specs use `SpecApplication::tenant_id()` (the bound tenant, else the spec's); the spec itself is not rewritten. Rejected: overriding a mismatching spec silently (hides the mismatch), trusting the spec (a caller could deploy into a tenant it is not), a new `as_any_mut` trait method (interior `OnceLock` instead, like `WasmApplication`'s tenant). The WASM path (`set_tenant_namespace`) is unchanged. The binding happens AFTER the duplicate-registration check, so a registration that fails because the name is taken leaves the application instance unbound (a refused tenant mismatch in the spec leaves it unbound too). Rejected: binding first and documenting that a refused instance stays bound. See [Security](security.md#tenant-rules).

### Application shutdown

**Decision: every stop drains, and there is no per-application shutdown strategy.** Stopping an application (undeploy, node shutdown) stops its supervision tree, and each actor first closes its mailbox, handles what is already queued (up to 5 s, see [Eviction and passivation drain the victim first](#actors)) and only then terminates. `ApplicationSpec` has no `shutdown_strategy` and the node has no `ShutdownStrategy` enum or YAML key `shutdown_strategy`: a field that selected "immediate" would not be honoured, and a mode that skipped the drain would contradict the guarantee that a graceful stop never drops queued mail. Dropping work on purpose is still available per child through the supervisor's `ShutdownSpec::BrutalKill`. A release YAML that still carries `shutdown_strategy` fails to load with an "unknown field" error.

#### Shutdown time budget

**Decision: three nested limits, one deadline.** `Node::shutdown` (a SIGTERM/SIGINT or a programmatic call) runs one sequence under one `ShutdownBudget` (`crates/node/src/node/shutdown_budget.rs`) fixed when it starts. Every stage runs under `timeout_at` of a deadline derived from it and capped by the global one, so the stages never add up past the bound and a stage that finishes early leaves its time to the next.

| Setting | Where | Default | Effect |
|---------|-------|---------|--------|
| `shutdown.global_timeout_seconds` (`ShutdownConfig`) | release YAML | 30 | Hard bound of the whole shutdown. |
| `shutdown.grace_period_seconds` | release YAML | 25 | One budget for stopping the applications, counted from the start of that stage and capped by the global bound. |
| `shutdown.grpc_drain_timeout_seconds` | release YAML | 10 | Cap on waiting for in-flight requests after NOT_SERVING; ends as soon as none are in flight (see [In-flight requests](#in-flight-requests-and-the-drain)). |
| `shutdown_timeout_seconds` (`ApplicationSpec.shutdown_timeout`) | application entry in the release YAML (`app-config.toml` for WASM applications) | unset | Own limit of that application. Unset or 0 means no own limit: it gets what is left of the grace period. A larger value than the grace period is capped by it. |

A missing `shutdown:` block, a missing key and a literal 0 all mean the default. The release loader rejects `grace_period_seconds` or `grpc_drain_timeout_seconds` above `global_timeout_seconds` and any value above 3600, naming the key. Lowering `global_timeout_seconds` below the default grace (25) therefore needs `grace_period_seconds` lowered with it. The defaults overlap on purpose (10 + 25 > 30): a drain that finds nothing in flight ends at once. A deliberate `drain + grace > global` and a grace period or application limit below 10 s are legal and logged as warnings at startup. `Node::shutdown(timeout)` uses `timeout` instead of `global_timeout_seconds` and lowers grace and drain to it.

| Stage | `stage` label | Work | Deadline |
|-------|---------------|------|----------|
| 0 | `prepare` | refuse new applications, stop the idle monitor and the stale-registration scan, close the workflow runner (no new executions, no recovery scan), take the initial counts | global |
| 1 | `quiesce` | NOT_SERVING (the node's shutdown flag; no waiting), stop the health evaluator, stop the listener (it stops accepting; open connections run on), stop reminders and the scheduler | global |
| 2 | `drain` | wait for the requests counted in flight | `drain`, capped by global minus the teardown reserve |
| 3 | `applications` | FIRST abort, join and release the node's workflow runs (`WorkflowRunner::stop_and_release`, inside the grace budget; scopes left unreleased count as a stage timeout), THEN stop the release's applications in reverse order, then every other running application (named from the manager's running keys), dependents before the applications they depend on ([Application dependencies](#application-dependencies)) | `grace`, capped by global minus the teardown reserve |
| 4 | `teardown` | unregister this node, close channels, log the final state | global |

**Decision: the last 2 s of the global bound are reserved for the teardown.** `TEARDOWN_RESERVE` (`shutdown_budget.rs`) is `min(2 s, global / 4)`: stages 2 and 3 end that much before the bound, so an application that hangs until its limit cannot take the time that unregistering the node and closing the channels need (before, a hung application used the whole bound, the node stayed registered and peers read it as crashed until the heartbeat timeout). A small bound keeps most of its time for the applications and a zero bound has no reserve. Stages 0 and 1 keep the global deadline: they run before any slow work and cannot be cut short, so a hang there abandons the sequence (`result="forced"`, the node stays registered). Rejected: a fixed teardown timeout added on top of the bound (`Node::shutdown(timeout)` would exceed its caller's bound). A grace period above `global - reserve` is legal and warned about at startup.

**Decision: an explicit zero bound is zero, a huge bound is clamped.** `Node::shutdown(Duration::ZERO)` allows nothing to wait (every stage is cut, applications are named as not stopped, `forced`), while a configured `0` means the default (a YAML file that leaves a key out does not ask for no time). A bound that `tokio::time::Instant` cannot add (`Duration::MAX`) is clamped to one year (`MAX_GLOBAL_BOUND`) instead of panicking.

**Decision: quiesce stops the listener with axum's graceful shutdown, after NOT_SERVING.** `signal_server_shutdown` completes the future given to `axum::serve(..).with_graceful_shutdown(..)` (and to `serve_tls`), so the port stops accepting once health says NOT_SERVING; connections already open, and the requests in them, run on while the drain stage waits for them through the in-flight counter. The serve future itself is dropped when the whole sequence ends, which bounds axum's wait for connections that never close (streams) by the global bound; the process exit takes those connections with it. A signal does not close the listener by itself: it starts the sequence and quiesce does the rest. Rejected: closing the listener on the signal (the port closes before NOT_SERVING is published) and never closing it before the end (a draining node keeps accepting connections it will abort). The per-connection cost of axum's graceful mode is one watch registration; nothing is added per request.

Applications are stopped one after another. Each gets the smaller of its own limit and what is left of the grace period; an application that finishes early returns its time. One that exceeds its limit is abandoned and marked `Failed`, the next still stops. Applications reached after the grace period ended are not stopped; they are logged by name and returned as failures in the error (`name: not stopped, the grace period ended`). If the global bound passes (in `prepare`, `quiesce` or `teardown`, or at once for a zero bound), the node logs **one** summary (`stage`, `budget_ms`, `unfinished_applications`), skips the remaining stages (the node is not unregistered; peers drop it by heartbeat timeout like a crashed node) and returns an error that lists the unfinished applications. Whatever is still running is abandoned: there is no force-kill. Applications that the release config does not list are planned like the listed ones: after them, newest registered first, each in the tenant that registered it (`ApplicationManagerImpl::running_application_keys`, a read-only list of `(tenant, name)`), each with no limit of its own (the rest of the grace period), and each named in the failure when the grace period ends before it is reached. Rejected alternatives: a fixed timeout per application, which let N slow applications run N times as long as the node's bound; and one `stop_running` call for the unlisted applications, which gave each the same duration and could report a cut-off pass only as a whole.

**Decision: `Node::shutdown` runs once, in a task the node owns.** A signal and a programmatic call both end in `shutdown_once`: the first starts the sequence in a spawned task (a second task supervises it, so a panic is stored as an error for every caller), and every caller, the first included, only waits on a `watch` channel (`ShutdownState`: not started, running, done) for the stored result. Cancelling a caller (a dropped gRPC handler, the CLI's timeout) therefore never cancels, repeats or skips a stage. Rejected: running the sequence as the initializer of a `OnceCell` (the first caller's cancellation dropped the sequence in the middle of a stage and the next caller re-ran it from stage 0) and a mutex around it (callers queue behind it, a panic poisons it). Cost: one watch-channel send and one task per node lifetime, nothing per request. Metrics: `plexspaces_node_shutdown_stage_duration_seconds{stage}`, `plexspaces_node_shutdown_stage_timeouts_total{stage}` (the stage was cut off by its deadline, the drain reached its cap with requests still in flight, or an application used its limit or was not reached; a stage that only finished at its deadline is not counted) and `plexspaces_node_shutdown_total{result}` (`completed`: all stages ran, even when an application failed; `forced`: the global bound ended it); see [Metrics](metrics.md). Read-only accessors for a process that hosts the node: `Node::configured_shutdown_timeout()` (the normalized global bound) and `Node::shutdown_result()` (`None` until the shutdown finished).

#### Node readiness

**Decision: `Node::wait_ready()` is a deterministic signal the node sets itself.** The node owns a `tokio::sync::watch` channel of its own (`startup_state` in `crates/node/src/node/readiness.rs`: `Starting`, `Ready`, `Ended(reason)`). `Node::start` flips it to `Ready` right before the serve future is awaited, i.e. when the single-port gRPC/HTTP listener and the optional blob HTTP listener are bound (the kernel queues connections from then on), every gRPC service is registered and startup is complete. `wait_ready()` resolves on `Ready` and returns `NodeError::NotReady(reason)` when startup fails (`startup failed: ...`), when `start` ends or is cancelled before serving (a drop guard sets `Ended`, so an aborted or panicked start task releases the waiters too), or when a shutdown began before the node was ready. It never waits for a node that will not become ready, any number of callers may wait, a late caller gets the stored answer, and a node that became ready stays ready for later callers (readiness is a fact; a later shutdown does not undo it). Cost: one watch-channel send per node lifetime, nothing per request.

Rejected alternatives: (1) a fixed 200 ms pause after spawning `start` (the previous CLI behaviour: a guess that printed "started" for a node that had failed and was too short on a slow machine); (2) polling the port or the health probe (a timing loop; an accepting port says nothing about a failed start); (3) a variant of `shutdown_state` (startup and shutdown are two lifecycles that overlap, so one state machine needs combined states and each rule twice; `wait_ready` waits on both channels instead).

**Decision: a shutdown requested while the node is starting cancels the startup.** `Node::start` races the startup phase against "a shutdown has begun" (biased towards the shutdown); when the shutdown wins, the startup future is dropped at its next `.await`, `start` waits for the shutdown to finish and returns `Ok(())` without serving, and `wait_ready` reports `NotReady`. No new API is involved: the existing single-flight shutdown state is the request. Residual risk, accepted: the startup step running at that moment completes first (it is not interrupted in the middle of a poll), and a background task spawned by that step can start just after the shutdown stopped that kind of task; the process exit removes it, and an embedder that keeps the process alive after a shutdown during startup should not reuse the node. Rejected: finishing the startup before honouring the shutdown (the node initialized until it served and then stopped), and a rollback for every startup step (a second teardown path next to the shutdown stages).

**CLI.** `plexspaces start` logs "Node started successfully" when `wait_ready()` resolves; the wait runs next to the node task and the stop signals and never gates them. A signal before the node is ready still makes the CLI call the single-flight `Node::shutdown` once (see [CLI](cli.md)), and with the cancellation above the node now stops without serving, so the exit is clean.

#### In-flight requests and the drain

**Decision: one atomic counter, fed by one layer on the final router, counting handlers.** `PlexSpacesHealthReporter::in_flight_requests()` is an `InFlightRequests` (`crates/actor/src/health/service/in_flight.rs`): an atomic count with a guard (`begin()`), woken to waiters when it reaches zero. `Node::start` wraps the final axum router with `count_in_flight_requests` (`crates/node/src/node/in_flight_layer.rs`). That router already carries the gRPC services (behind the authentication guard), the HTTP routes and CORS on the single port, so one outermost layer sees every request, and it costs two atomic operations per request and no lock (axum's `from_fn` boxes one future per request, as the authentication layer does). The same count is the queue depth readiness input (`total_queue_depth`, `queue_depth_threshold`) that no code drove before. Ordering: `begin()` is a `Relaxed` add (the count publishes no data), the guard's drop is one `Release` subtraction and the drain reads with `Acquire`; `notify_waiters` takes no lock while nobody waits, so a request costs two atomics and an `Arc` clone and nothing else. Rejected: reporting the count to the reporter per request (a write lock and a possible publish per request, plus a second counter to keep equal; that API, `update_in_flight_requests`, and `InFlightRequests::replace` were removed as dead).

**What counts: a request is in flight while its handler runs, not while its response body is sent.** The guard lives in the future that produces the response, and a cancelled or failed request drops it. Long-lived streams therefore never hold the drain, and no method list has to be kept in step: a server-streaming or bidirectional gRPC handler returns its response stream as soon as it is set up (`Health/Watch`, `ActorService/StreamMessages`, `NodeService/StreamConnectedNodes`, `BlobService/DownloadBlob`, the other `returns (stream ...)` methods), a WebSocket upgrade (`ws_routes`) answers `101` before its socket task starts, there is no SSE route, and no proto method is client-streaming. The source of truth is therefore the shape of the handlers, not a table; a new client-streaming method would count while it reads its input. The cost: a large unary response still being written when the drain ends is not waited for. The authentication layer keeps its own list of streaming methods for a different purpose (ending a stream at its token's expiry, `grpc_auth.rs`). Rejected: counting until the body ends with an exclusion list of streaming methods (a body wrapper per request, and an unlisted new streaming method would hold every shutdown for the full drain cap).

**Decision: `SystemService.Shutdown` starts the full node shutdown in the background and answers "accepted"; `BeginShutdown` stays drain-only.** `Shutdown` calls `NodeShutdown::shutdown_in_background`, which joins the single-flight `Node::shutdown` (`Node::start_shutdown`, the same entry a signal uses, with the limits of the release config), and returns at once with `ShutdownResponse { accepted: true, message: "Shutdown accepted; ..." }`. The message says whether this call started the sequence or one was already in progress or finished; a second call is accepted too and starts nothing. `accepted` says nothing about the outcome: callers follow `GetShutdownStatus` or the health status (NOT_SERVING). `ShutdownRequest` carries only `request_id` and `reason`: a per-call timeout would be a hidden way around the operator's budget, so the release config's `shutdown` budget (global / grace / drain) is the single source of limits. Rejected: honouring the fields (a caller could lengthen the bound past the pod's `terminationGracePeriodSeconds` or shorten it below the grace the applications need) and keeping them as ignored "records". The counter `plexspaces_node_shutdown_requests_total` has no `graceful` label. `BeginShutdown` only publishes NOT_SERVING and drains requests through the health reporter and never calls the node. The SystemOnly policy row of `Shutdown` is unchanged, so a tenant admin gets PERMISSION_DENIED before the handler runs. Why not wait in the handler: the sequence closes the listener and the connection the request arrived on, so a waiting handler could not report the outcome and the shutdown would depend on the caller's connection; fire-and-forget is also what Envoy's `/quitquitquit` and Consul's `leave` do. Cost: one lock round trip of the shutdown watch channel per call and, for the first call only, one spawned task; nothing on the request hot path.

**Decision: the service reaches the node through the trait `NodeShutdown` (`plexspaces-service-traits`, `fn shutdown_in_background(&self) -> bool`).** `plexspaces-services` is below `plexspaces-node`, so it cannot name `Node`; both depend on `plexspaces-service-traits`, so the trait adds no cycle (dependency inversion) and gives the service one capability instead of the node. `Node` implements it (`node/traits.rs`) and is passed to `SystemServiceImpl::new` at `create_grpc_services`; the node does not own the gRPC services, so the clone forms no reference cycle. The `bool` is "this call started the sequence". Rejected: an injected `Arc<dyn Fn()>` (same wiring, but the capability is unnamed and undocumented), a `ServiceLocator` accessor (every locator implementation and mock grows it), a method on `ApplicationNode` (ties application lifecycle to node shutdown and touches every mock), and the health reporter's shutdown hook (it fires on `BeginShutdown` too, which must stay drain-only).

**Wire contract.** `ShutdownRequest` carries `request_id` (1) and `reason` (2); it has no `graceful` or `timeout` field, because the sequence is always the graceful one and its limits come from the `shutdown` section of the node's release configuration. `ShutdownResponse` carries `request_id` (1), `accepted` (2: the sequence was started by this call or was already running or done) and `message` (3). The generated Python, TypeScript and Go models and `docs/openapi.json` follow the proto; no SDK has a hand-written codec for these messages.

**Exception: `SystemService.BeginShutdown` is not counted.** It calls the reporter's drain itself; counted, it would wait for its own request until the timeout. `Shutdown` does not wait, so it is counted like any request.

**Quiesce and drain are separate calls.** Stage 1 only flips the status (`enter_shutdown`: NOT_SERVING once, the shutdown hook once); stage 2 only waits (`drain_requests`), so the drain is logged once with its real wait and a zero-length drain is never logged as a timeout. `begin_shutdown` (the `SystemService` RPCs, tests) is `enter_shutdown` followed by `drain_requests`. The drain returns as soon as the count is zero; a request that never completes holds it until `min(grpc_drain_timeout_seconds, what is left of the global bound)`, the `drain` stage then counts a timeout and the later stages still run. Publishing a queue depth threshold crossing is left to the next evaluator run (about every 5 s) because the guard drops synchronously; the probes read the live count.

#### Application dependencies

`ApplicationSpec.dependencies` names applications of the same tenant that must run before the application. `ApplicationManagerImpl` (`crates/application/src/application_manager/dependencies.rs`, ordering in `dependency_graph.rs`) honours them for every start and stop, so deploys through the service, the node's release auto-start and shutdown obey one rule. Applications are keyed by `(tenant, name)` and a dependency name is resolved inside the dependent's tenant: another tenant's application of that name never satisfies it, is never started for it and is never stopped by its cascade.

- **Start.** `start(ctx, name)` and the batch call `start_many(targets)` walk the dependencies depth first from the requested applications and get a start order, dependencies first, ties in declaration order. The requested applications are split into dependency groups (see "Dependency groups" below) and every group is validated before it starts: a dependency cycle is `ApplicationError::DependencyCycle(path)` (the path names the cycle, for example `b -> c -> b`), a name that is not registered for the tenant is `MissingDependency { application, dependency }`; the group with the problem starts nothing and the healthy groups start. Dependencies that already run are left alone; dependencies that are registered but not running (`Created`, `Stopped` or `Failed`) are started. A start may begin from `Created` and `Stopped`, and from `Failed` only after a start that failed with a successful cleanup (see "Why an application is Failed"); it is refused from `Running`, `Starting` and `Stopping` (`InvalidState`) and from any other `Failed` (`NotRestartable { cause }`). So a rollback is a real rollback and a cascade-stopped dependent or an undeployed dependency can start again. The applications start one at a time; a dependent starts only after each of its dependencies is `Running` (its `start()` returned `Ok`, within the application's start timeout). The claim that moves an application to `Starting` re-checks its dependencies under the table lock, so a dependency stopped by a concurrent call after planning fails the dependent with `DependencyFailed` naming the dependency and its state.
- **`start_many` versus `start`.** `start_many` returns a `StartReport` with one typed outcome per application (`Started`, `SkippedRunning`, `Failed(cause)`, `RolledBack`, `RollbackFailed(reason)`, `NotAttempted(InvalidGroup | GroupFailed | ShuttingDown)`), grouped by dependency group; it skips a target that is already `Running` (it counts as satisfied) and waits, like for a dependency, for a target another batch is starting. A single `start` keeps returning its own error (`StartReport::into_single_result`) and refuses a running application (`InvalidState`).
- **Start timeout.** `ApplicationSpec.start_timeout` (release YAML `start_timeout_seconds`) limits one start; unset or 0 means `DEFAULT_START_TIMEOUT` (60 s); a negative value or one above `MAX_START_TIMEOUT` (3600 s) is a `ConfigError` when the application is registered. It applies to every start, plain starts included. When a start fails or times out the manager calls a best-effort `stop()` of that application (at most 10 s, its result only logged) so nothing the half-finished start created leaks, then marks it `Failed`; applications must accept `stop()` after a failed `start()`. The WASM `app-config.toml` reads `start_timeout_seconds` too (it reads no `shutdown_timeout`).
- **Batches are owned by the manager.** `start`, `start_many` and `stop` run their whole batch (plan, dependencies, rollback or cascade) in a task spawned by the manager; the caller awaits the result. A caller that is dropped or times out neither leaves a half-started batch nor skips the rollback or the cascade, and a panic in the task (an application panicking in `start()`) is returned as an error and leaves the application `Failed`. The same pattern as `Node::shutdown`.
- **Concurrent starts sharing a dependency.** A non-root plan entry that is already `Running` is success (and is not rolled back by the batch that did not start it); one that is `Starting` is awaited, bounded by its start timeout, through a change counter bumped when a start or stop settles (no polling); one that ends `Failed` or `Stopped` fails the waiting batch with `DependencyFailed`.
- **Rollback.** If an application fails, times out (`StartTimeout`) or is cancelled by shutdown, the applications this call started IN ITS DEPENDENCY GROUP are stopped again, last started first (30 s each, 60 s in all); other groups and other tenants are untouched. The failed one is cleaned up and `Failed`, those of its group not reached are `NotAttempted`, and a single `start` returns `StartAborted { application, cause, rolled_back, rollback_failed }` naming the failing application. `rollback_failed` lists started applications whose rollback stop failed, timed out, was refused because another batch's dependent is up, or was not attempted because the 60 s budget was used up: they may still be running. A start that covers one application returns its own error unchanged.
- **Stop.** `stop(ctx, name, timeout)` cascades: the running (or starting) applications that depend on the application, directly or through others, are stopped first, each before the applications it depends on, then the application itself. It returns the names it stopped, in order, so the caller sees the cascade (`UndeployApplicationResponse.stopped_applications` carries it; the dependents stay registered and `Stopped`). If one of them fails or times out, the cascade stops there with `StopAborted { application, cause, stopped }`: nothing is stopped under a dependent that is still up. A stop that covers one application returns its own error. The `timeout` applies to each application. The claim that moves an application to `Stopping` fails with `DependencyFailed` if a dependent is `Starting`, `Running` or `Stopping`, the mirror of the start check: a dependent that started after the cascade was planned keeps its dependency running, and a rollback never pulls a dependency out from under another batch.
- **Node shutdown** uses the same `stop`. The node builds its plan as before (the release in reverse, then the other running applications newest first, each with its own limit) and calls `ApplicationManagerImpl::order_for_stop`, which moves every application behind the applications that depend on it and keeps the rest of the order; every running application is in the plan, so each dependent is normally its own step with its own limit and is named if the grace period ends before it; the manager's cascade is the safety net for a dependent that started after the plan was built, which is then stopped under the limit of the step it triggered, and a timeout of such a dependent still counts as a stage timeout and is named. `stop_all`, `stop_running` and `running_application_keys` use the same order. Applications the release does not list stay planned by name.
- **Release auto-start** passes the enabled, registered `auto_start` applications of the release to one `start_many`. All-or-nothing applies to each dependency group, not to the batch: a dependency cycle, a missing dependency or a failing application affects only its group (the group starts nothing or is rolled back), and every other group starts. Each failure is logged with the failing application and its cause; the node keeps booting. An application that is already running counts as satisfied. A registered dependency that is not `auto_start` is started because something needs it. Rejected alternative: starting the applications one by one in release order and logging each failure (it ignores dependencies and lets an application run against one that failed). The `release_spec` read guard is held only while the batch is collected, not while it starts.
- **Apps-directory loader (WASM).** `deploy_all_from_directory` works in two phases: it registers every application found (`ApplicationServiceImpl::register_wasm_deployment`, same validation and registration as the deploy RPC but no start), then starts all of them in one `start_many` (`start_registered`), the path release auto-start uses. The order of the directory does not matter. An application that fails to register takes only its dependency group out of the start set (`NotAttempted`, with the registration failure as the reason); a cycle or missing dependency does the same for its group; every other group starts. The run returns a per-application `LoaderReport` (no dropped list), counts each outcome in `plexspaces_node_wasm_apps_loader_apps_total{tenant_id,namespace,outcome}` and, when applications are not running, makes the node report degraded health (see "Loader partial failure"). A second run is idempotent: an application that is already registered is a start candidate (a running one is `SkippedRunning`), not skipped silently and not registered twice. `app-config.toml` reads `dependencies = [...]`, and the file saved for API deployments keeps them.

**Decision: ordering lives in the manager, not in the node's release loop.** Applications deployed through the API, auto-started from a release and stopped at shutdown then share one rule and one implementation. Rejected: ordering in the node only (a deploy through the service would bypass it) and the former name-keyed dependency controller (never wired, ignored tenants; its logic and tests were ported to manager calls in `application_manager/tests/dependencies.rs`).

**Decision: one depth-first walk, iterative, generic over the item type** (`post_order`): along "depends on" it gives the start order and finds cycles, along "is depended on by" the stop order. It visits roots and edges in the order given, so the result is deterministic and follows the caller's preference, touches only the applications reachable from the request (Kahn's algorithm over the whole table would touch every tenant's applications and gives an arbitrary order among independent ones), and uses no recursion, so a long chain cannot exhaust the stack. A cycle among running applications cannot occur (a start refuses it); should the stop walk meet one, it logs it and stops in the given order, because shutdown must always make progress.

**Decision: independent applications start sequentially.** Starting independent branches concurrently would save boot time, but the rollback order and which application "failed first" would depend on scheduling. A start is a boot or deploy path, not a request path. Rejected for now; it can be added behind the same plan.

**Decision: a stop cascades instead of refusing.** Stopping a database application stops the services using it rather than leaving them running against a dead dependency, and `undeploy` needs no second round trip. Rejected: refusing with an error that names the dependents. `UndeployApplicationResponse.stopped_applications` lists the cascaded applications, so a client sees what an undeploy took down.

**Decision: the start limit is per application, with a named default** (`ApplicationSpec.start_timeout`, field 16, same `Duration` convention as `shutdown_timeout`; default `DEFAULT_START_TIMEOUT`, maximum `MAX_START_TIMEOUT`, validated at registration). A start that never returns would hold every dependent and the node's boot forever, and a fast service and a large WASM module need different limits. It applies to every start, including a plain start. Rejected: one global constant (it cannot fit both).

**Decision: a start may begin from `Created`, `Stopped`, and `Failed` only after a start that cleaned up.** Otherwise a rollback would leave applications that can never start again, and a cascade or an undeploy of a dependency would permanently disable its dependents. A `Failed` application that failed in any other way may still hold resources, so it is not started again by itself ("Why an application is Failed"). Rejected: restarting every `Failed` application (it would start a second instance next to a half-stopped first) and a restart only through unregister and register.

**Decision: a failed or timed-out start is followed by a bounded best-effort `stop()`.** The half-finished start may have spawned actors or registrations; leaving them until an explicit undeploy leaks them. Rejected: marking `Failed` only. The stop is idempotent by contract and its failure is only logged, so it never hides the start's error.

**Decision: the manager owns the batch.** See "Batches are owned by the manager". Rejected: running the batch in the caller's future with drop guards (a drop cannot roll back, because rolling back awaits).

**Decision: the start and stop claims check the graph under the table lock** (dependencies `Running` for a start, no live dependent for a stop), and a start that finds a dependency `Starting` waits for it. Rejected: aborting and rolling back because a concurrent batch won the claim of a shared dependency (a spurious failure of two healthy batches), and trusting the plan (it is stale the moment the lock is released). Cost: the stop check scans the table, linear per stop and quadratic over a shutdown of N applications; a per-application dependent counter was rejected because every transition of every dependent would have to maintain it.

**Decision: one accessor, `Application::settings() -> ApplicationSettings<'_>`**, a small borrowed struct (`dependencies`, `start_timeout`) built from the `ApplicationSpec` by `SpecApplication` and `WasmApplication` (an application without a spec returns the default: no dependencies, the default start limit). The manager reads it once at registration into its table (like `version`), so planning never waits for an application's own lock. A new setting is a field of the struct, not a new method on every implementation. Rejected: a trait method per setting, and the manager downcasting to the two concrete types, or a second registration argument (every registration path would have to pass what the application already knows).

Cost: planning is one pass under the table's read lock, linear in the applications reachable from the request (a stop builds the reverse index of the running applications, linear in the table); nothing runs on a request path and no lock is held across an `await`.

#### Dependency groups

**Decision: rollback and validation are per dependency group.** A batch is split into connected groups: applications linked by dependency edges (a requested application, what it depends on, and any requested application sharing one of those), always inside one tenant (`connected_groups`, union-find over the edges). Each group is validated on its own and is all-or-nothing: a failure rolls back only the applications THIS group started, last started first; independent groups and other tenants keep running, and a group with a cycle or a missing dependency is reported (`GroupReport.invalid` names the cycle path or the missing pair) without stopping the healthy ones. Within a group a dependent must not run without its dependency, which is why a group stays all-or-nothing. Groups start sequentially in the order of their first requested application (concurrent groups would make logs and failures depend on scheduling on a boot path). Rejected: all-or-nothing for the whole batch (one broken application would stop every healthy one) and no rollback (a dependent running against a failed dependency).

#### Why an application is Failed

`FailureCause` is recorded with the state: `StartFailed` (the start failed or timed out and the cleanup `stop()` succeeded: restartable), `CleanupFailed` (the cleanup failed or timed out), `StopFailed`, `Abandoned` (a panic in the application or its task). Only `StartFailed` is started again by itself, also as a dependency; any other cause returns `NotRestartable { application, cause }` (as the cause inside `StartAborted` for a dependency). A waiter that finds a dependency it was waiting for `Failed` gets `DependencyFailed` and never retries the start itself.

#### Shutdown interaction

Once `request_shutdown` is called the claim of a start fails with `ShuttingDown`, groups not yet started are `NotAttempted(ShuttingDown)`, and a start in flight is cancelled: its application gets the cleanup `stop()` and ends `Failed` (`StartFailed`, restartable), and its group rolls back what it started. Node shutdown requests this in stage 0 and, at the beginning of the applications stage, waits for the batches in flight (`wait_for_batches`, within the grace period) before it plans the stops, so what a cancelled batch left running is stopped by the normal pass. Worst case of a batch without shutdown: for each of n applications its start limit plus the 10 s cleanup, then at most 60 s of rollback (n x (limit + 10) + 60 s); after shutdown is requested a batch ends within one cleanup and one rollback (about 70 s), longer than the default 25 s grace, so the node waits only as long as its grace allows and the batch task finishes in the background: it can start nothing new. Rejected: letting batches run to completion during shutdown (a start of minutes would hold the node past its bound) and dropping the batch future (no cleanup, no rollback).

#### Other bounds and gaps

- The application's own lock is part of the start and stop bound (`timeout_at` covers acquiring it). During a start the lock is held up to the start timeout (at most 3600 s): `health_check` and `with_application` of THAT application wait for it, the table and other applications do not.
- A panic inside the batch code (not only inside an application) still rolls back what the panicking group started. `start_many` then returns the partial `StartReport`: the groups that finished, the panicking group's applications as `RolledBack`/`RollbackFailed`, and `abnormal` set to a description (the applications of later groups have no entry). A single `start` turns `abnormal` into `ApplicationError::Other`. The in-flight batch counter is released whatever happens. The batch runs in two tasks for this: the group task and the owned task that rolls back after a `JoinError`; the finished groups live in state shared between them.
- A running application that was not requested joins no group (two requested applications sharing a running dependency are separate groups, and an invalid group does not list it); ordering still lists it, as a leaf, so the report says it was already running.
- Time bound of a whole batch: the groups are started one after the other, so the worst case is the SUM over groups of n x (start limit + 10 s cleanup) + 60 s of rollback each, not the figure of one group. Consequence, stated on purpose: a slow or failing group delays the groups after it, including those of other tenants (head-of-line blocking at boot or deploy). Rejected: starting independent groups concurrently (failure order and logs would depend on scheduling).
- `unregister` removes the instance from the table under one write lock together with the state check, before it touches the object registry, and puts the instance back if the registry fails.
- Known gap: `register` writes the object-registry entry before the final duplicate check under the table lock, so two racing registrations of one name both write the (identical) entry before one is refused.

#### Loader partial failure

The apps-directory loader never fails the directory for one application. It reports every application (`LoaderReport`), counts outcomes in `plexspaces_node_wasm_apps_loader_apps_total` (labels `tenant_id`, `namespace`, `outcome` only; [metrics](metrics.md)) and, when any application is not running, the node reports DEGRADED health through the health reporter it already owns: a non-critical readiness checker named `wasm-apps-loader` fails with a COUNT only (`N application(s) not running`). Privacy decision: the message is read by probes that may be unauthenticated, so it carries no application, tenant or cause text (paths, module details, another tenant's error text); names and causes are in the logs. A failed or panicked loader run reports a fixed text. The loader task is supervised, so a panic in it is also recorded as degraded health and logged; without a health reporter the node logs at error level that the degraded state cannot be surfaced. Readiness stays true, so one broken application does not take a healthy node out of rotation. Rejected: failing readiness, and a new method on the reporter. The reporter caches dependency results for its probe age, so the degraded state appears at the next refresh.

#### Deploy status codes and request validation

A failed start returns one gRPC code through one mapping (`start_error_status`), whatever the deploy path: a dependency cycle, a missing dependency or an invalid setting is `INVALID_ARGUMENT`; a dependency that is not running, an application that may not be started again or one in the wrong state is `FAILED_PRECONDITION`; a node that is shutting down is `UNAVAILABLE`; a timeout is `DEADLINE_EXCEEDED`; an unknown application is `NOT_FOUND`; the rest is `INTERNAL`. A failed batch (`StartAborted`) takes the code of its cause and names the failing application in the message. `ApplicationError::code()` is the application's proto code and has none of these distinctions, so it is not reused. `DeployApplication` also validates `dependencies` (at most 64 valid application names of at most 128 bytes) before the module is deployed. In `app-config.toml` a `dependencies` that is not an array of strings, or a `start_timeout_seconds` that is not a non-negative integer, is a load error naming the application and the key, not a silently dropped value.

#### Start timeout validation

`start_timeout` is validated by one function, `ApplicationManagerImpl::resolve_start_timeout` (0 or unset: default; negative, with a fraction of a second, or above 3600 s: `ConfigError`). Whole seconds only, because the configuration keys are `start_timeout_seconds` and a saved value must reload unchanged. The manager applies it at registration and `DeployApplication` applies it in `validate_deploy_request`, before the module is deployed, mapping the error to `INVALID_ARGUMENT`, so a rejected deploy leaves no module cached in the runtime. Both the release YAML (`start_timeout_seconds`, `dependencies`) and the WASM `app-config.toml` (`start_timeout_seconds`, `dependencies`) are real parse paths, and the file saved for an API deployment keeps both.

## AskReply and SendMessage Services

The actor runtime exposes two explicit FaaS-style RPCs:

- `AskReply` for request-reply delivery
- `SendMessage` for fire-and-forget delivery

### Architecture

```mermaid
sequenceDiagram
    participant Client
    participant Gateway
    participant AskReply
    participant Registry
    participant Act as Actor
    participant ActorRef
    
    Client->>Gateway: GET "/api/v1/actors/{namespace}/{actor_type}?action=get"
    Gateway->>AskReply: AskReplyRequest
    AskReply->>AskReply: Read tenant_id from JWT claims
    AskReply->>Registry: discover_actors_by_type(tenant_id, namespace, actor_type)
    Registry-->>AskReply: [actor_id1, actor_id2, ...]
    AskReply->>AskReply: Random selection
    AskReply->>ActorRef: ask(message, timeout)
    ActorRef->>Act: handle_request(ctx, message)
    Act->>ActorRef: send_reply(reply)
    ActorRef-->>AskReply: reply
    AskReply-->>Gateway: AskReplyResponse
    Gateway-->>Client: HTTP 200 + JSON
```

### API Definition

**Proto Definition**:
```proto
rpc SendMessage(SendMessageRequest) returns (SendMessageResponse) {
  option (google.api.http) = {
    post: "/api/v1/actors/{namespace}/{actor_type}"
    additional_bindings {
      put: "/api/v1/actors/{namespace}/{actor_type}"
      body: "*"
    }
  };
}

rpc AskReply(AskReplyRequest) returns (AskReplyResponse) {
  option (google.api.http) = {
    get: "/api/v1/actors/{namespace}/{actor_type}"
    additional_bindings {
      get: "/api/v1/actors/{namespace}/{actor_type}/ask"
    }
    additional_bindings {
      post: "/api/v1/actors/{namespace}/{actor_type}/ask"
      body: "*"
    }
    additional_bindings {
      put: "/api/v1/actors/{namespace}/{actor_type}/ask"
      body: "*"
    }
  };
}

message AskReplyRequest {
  string namespace = 1;           // From path
  string actor_type = 2;          // From path
  string http_method = 4;         // GET, POST, or PUT
  bytes payload = 5;              // Query params (GET) or body (POST/PUT)
  map<string, string> headers = 6; // HTTP headers
  map<string, string> query_params = 7; // Query parameters
  string path = 9;                // Full HTTP path (optional)
  string subpath = 10;            // Subpath after actor_type (optional)
}
```

### HTTP Request Handling

**AskReply Requests**:
1. Route `GET /api/v1/actors/{namespace}/{actor_type}` and `GET|POST|PUT /api/v1/actors/{namespace}/{actor_type}/ask` to `AskReply`
2. For `GET`, convert query parameters to a JSON payload
3. For `POST` and `PUT`, pass the request body through as payload
4. Set `message.uri_path` and `message.uri_method` from the HTTP request
5. Call `actor_ref.ask(message, timeout)`
6. Return the actor reply in the HTTP response

**SendMessage Requests**:
1. Route `POST|PUT /api/v1/actors/{namespace}/{actor_type}` to `SendMessage`
2. Extract the request body as payload
3. Preserve HTTP headers and query parameters as message metadata
4. Set `message.uri_path` and `message.uri_method` from the HTTP request
5. Call `actor_ref.tell(message)`
6. Return acknowledgement immediately

The endpoint determines semantics directly. There is no HTTP-level `invocation` switch and no `GET` route for `SendMessage`.

### Actor Lookup

**Efficient O(1) Lookup**:
- `ActorRegistry` maintains `actor_type_index: HashMap<(tenant_id, namespace, actor_type), Vec<ActorId>>`
- `discover_actors_by_type(ctx, actor_type)` returns matching actor IDs for the caller scope
- Random selection if multiple actors found (load balancing)
- Returns 404 if no actors found

**Registration**:
```rust
actor_registry.register_actor(
    &ctx,                         // carries tenant_id + namespace
    actor_id,
    message_sender,
    "counter".to_string(),        // actor_type
    config,
    instance,
    behavior_kind,
).await;
```

### Path and Subpath Routing

For advanced routing capabilities:

- **Full Path**: `message.metadata["http_path"]` contains complete URL path
- **Subpath**: `message.metadata["http_subpath"]` contains path after actor_type

**Example**:
- URL: `/api/v1/actors/default/counter/metrics/latest`
- `http_path`: `/api/v1/actors/default/counter/metrics/latest`
- `http_subpath`: `metrics/latest`

Actors can use this for custom routing (e.g., `/metrics`, `/health`, `/actions/{name}`).

**Future Enhancement**: Declarative routing DSL for per-actor sub-routing configuration.

### Routing Patterns Implementation

#### HTTP Gateway Implementation

gRPC and HTTP share a **single TCP port** via `GrpcHttpServerBuilder` (in `crates/grpc-middleware`). Tonic services are merged into Axum using `Routes::into_axum_router()`; modular HTTP route handlers are composed by `all_http_routes()` under `crates/node/src/http_routes/`:

```rust
// In crates/node/src/node/http_assembly.rs and grpc_server.rs
use plexspaces_grpc_middleware::GrpcHttpServerBuilder;
use crate::http_routes::all_http_routes;

let http_routes = all_http_routes(
    actor_service.clone(),
    service_locator.clone(),
    node_connectivity.clone(),
    auth_disabled,
    jwt_key_pair.clone(),
    auth_state,
    ws_state,
    static_registry,
    tracing_service,
);

let (listener, app) = GrpcHttpServerBuilder::new(addr)
    .grpc_service(tonic_web::enable(ActorServiceServer::new(...)))
    // ... more grpc services ...
    .http_routes(http_routes)
    .build()
    .await?;

// Single select loop — one server for both gRPC and HTTP
tokio::select! {
    result = axum::serve(listener, app) => { ... }
    _ = shutdown_signal => {}
}
```

**Key Implementation Details**:

1. **Single Port**: `GrpcHttpServerBuilder::build()` binds one `TcpListener`; tonic's `Routes::into_axum_router()` converts all gRPC services to an Axum router which is then merged with the HTTP routes.

2. **Modular HTTP Routes**: `actor_routes`, `node_routes`, and `deploy_routes` are independent modules composed by `all_http_routes()` — each owns its state and handlers.

3. **Direct Service Calls**: HTTP handlers invoke `ActorServiceImpl` directly (no internal gRPC round-trip):
   ```rust
   async fn actor_http_request(...) -> Result<Json<Value>, StatusCode> {
       crate::http_gateway::actor_http_request(
           tenant_id, method, path, query, body, headers, actor_service
       ).await
   }
   ```

#### Request Parsing and Translation

**Path Parameter Extraction**:
```rust
// Extract from Axum path parameters
let namespace = params.get("namespace")
    .map(|s| s.to_string())
    .unwrap_or_else(|| "default".to_string());
let actor_type = params.get("actor_type")
    .ok_or_else(|| StatusCode::BAD_REQUEST)?;
```

**Query Parameter Parsing (GET)**:
```rust
// Parse query params into JSON payload
let mut payload_map = HashMap::new();
for (key, value) in query_params {
    payload_map.insert(key, value);
}
let payload = serde_json::to_vec(&payload_map)?;
```

**Body Parsing (POST/PUT)**:
```rust
// Read request body
let body_bytes = hyper::body::to_bytes(req.into_body()).await?;
let payload = body_bytes.to_vec();
```

**Endpoint-to-Service Mapping**:
```rust
let service = match (method.as_str(), path.ends_with("/ask")) {
    ("GET", false) => "AskReply",
    ("GET", true) => "AskReply",
    ("POST", false) | ("PUT", false) => "SendMessage",
    ("POST", true) | ("PUT", true) => "AskReply",
    _ => return Err(StatusCode::METHOD_NOT_ALLOWED),
};
```

The HTTP gateway chooses the service from the route. The SDK-level `call` and `cast` message types are still used inside actor dispatch, but they are no longer inferred from a generic HTTP method mapping.

#### Response Conversion

**gRPC Response to HTTP/JSON**:
```rust
let payload_json = if resp_inner.payload.is_empty() {
    serde_json::Value::Null
} else {
    // Try UTF-8 decode first
    match String::from_utf8(resp_inner.payload.clone()) {
        Ok(utf8_str) => {
            // Try to parse as JSON
            serde_json::from_str(&utf8_str)
                .unwrap_or_else(|_| serde_json::Value::String(utf8_str))
        }
        Err(_) => {
            // Base64 encode binary data
            let encoded = base64::engine::general_purpose::STANDARD
                .encode(&resp_inner.payload);
            serde_json::Value::String(encoded)
        }
    }
};

let response = serde_json::json!({
    "actor_id": resp_inner.actor_id,
    "success": resp_inner.success,
    "payload": payload_json,
    "error_message": resp_inner.error_message,
    "headers": resp_inner.headers,
});
```

#### Actor Discovery Flow

```rust
// 1. Type-based lookup in ActorRegistry
let actors = actor_registry.discover_actors_by_type(
    tenant_id,
    namespace,
    actor_type,
).await;

// 2. Random selection (load balancing)
if actors.is_empty() {
    return Err(StatusCode::NOT_FOUND);
}
let selected = actors.choose(&mut rng)
    .ok_or_else(|| StatusCode::NOT_FOUND)?;

// 3. Get ActorRef and send message
let actor_ref = actor_registry.get_actor_ref(selected).await?;
match message_type {
    "call" => {
        let reply = actor_ref.ask(message, timeout).await?;
        // Return reply as HTTP response
    }
    "cast" => {
        actor_ref.tell(message).await?;
        // Return 202 Accepted
    }
}
```

#### Multi-Node Routing Implementation

**Local vs Remote Decision**:
```rust
// In ActorRef::ask() and ActorRef::tell()
if target_actor_id.node_id == self.node_id {
    // Local routing: resolve scoped local ActorRef and deliver through the actor runtime
    let sender = registry
        .lookup_actor(&ctx, &target_actor_id)
        .await
        .ok_or_else(|| anyhow!("actor not found in scope"))?;
    sender.tell(message).await?;
} else {
    // Remote routing: gRPC client call
    let client = self.get_or_create_client(&target_actor_id.node_id).await?;
    client.send_message(grpc_request).await?;
}
```

**gRPC Client Pooling**:
```rust
// Connection pool per remote node
struct GrpcClientPool {
    clients: Arc<RwLock<HashMap<String, Arc<ActorServiceClient>>>>,
}

impl GrpcClientPool {
    async fn get_or_create(&self, node_id: &str) -> Result<Arc<ActorServiceClient>> {
        // Check cache first
        if let Some(client) = self.clients.read().await.get(node_id) {
            return Ok(client.clone());
        }
        
        // Create new client
        let endpoint = format!("http://{}:{}", node_address, port);
        let client = ActorServiceClient::connect(endpoint).await?;
        let client_arc = Arc::new(client);
        
        // Cache client
        self.clients.write().await.insert(
            node_id.to_string(), 
            client_arc.clone()
        );
        
        Ok(client_arc)
    }
}
```

### Multi-Tenancy

**Tenant and Namespace Isolation**:
- All actors must have `tenant_id` (from JWT/auth, or caller-provided test context if auth is disabled)
- All actors have `namespace` (optional, can be empty, from RequestContext)
- Path parameters `{namespace}` and `{actor_type}` are extracted from the URL
- Actor HTTP routes use `/api/v1/actors/{namespace}/{actor_type}` and `/ask`
- JWT authentication (ES256 only) extracts `tenant_id` from claims
- Access control uses the JWT-derived `tenant_id`
- JWKS endpoint (`/.well-known/jwks.json`) exposes ES256 public key for external verification
- Admin/internal contexts with empty namespace bypass namespace filtering for cross-namespace queries

**Default Behavior**:
- If no authentication: local test clients may provide `tenant_id` out of band
- If JWT provided: `tenant_id` from JWT claims
- Namespace comes from the request path

### Observability

**Metrics**:
- The actor service reuses the routing series above (`plexspaces_actor_messages_routed_total`,
  `plexspaces_actor_registry_tell_total`, `plexspaces_actor_ref_ask_total`); it has no series of its own
  keyed by actor id, group or shard. Shard-group operations are counted per `tenant_id` and `namespace`.

**Tracing**:
- Structured logging with tenant_id, actor_type, method
- Actor selection and invocation duration tracking
- Error logging with full context

### Error Handling

**Common Errors**:
- **404 Not Found**: No actors of specified type found
- **400 Bad Request**: Missing or invalid `actor_type`
- **401 Unauthorized**: JWT authentication failed or tenant mismatch
- **500 Internal Server Error**: Actor invocation failed (ask timeout, etc.)

### AWS Lambda Integration

**Lambda Function URL Setup**:
1. Deploy PlexSpaces Node as Lambda function
2. Enable Function URL for HTTP access
3. Route requests to `/api/v1/actors/{namespace}/{actor_type}`
4. Lambda automatically scales based on request volume

**API Gateway Integration**:
1. Create REST API or HTTP API
2. Configure routes: `/api/v1/actors/{namespace}/{actor_type}` → Lambda
3. Add JWT authorizer for tenant isolation
4. Enable CORS for web applications

### Example Usage

```rust
// Register actor with type
actor_registry.register_actor(
    actor_id.clone(),
    sender,
    Some("counter".to_string()),
    Some("default".to_string()),
).await;

// Actor handles HTTP method and path-based routing
async fn handle_request(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
    // Access URI method and path directly
    match msg.uri_method.as_deref() {
        Some("GET") => {
            if let Some(path) = &msg.uri_path {
                if path.contains("/metrics") {
                    self.handle_metrics(ctx, msg).await?
                } else {
                    self.handle_get(ctx, msg).await?
                }
            } else {
                self.handle_get(ctx, msg).await?
            }
        }
        Some("POST") => self.handle_post(ctx, msg).await?,
        Some("PUT") => self.handle_put(ctx, msg).await?,
        Some("DELETE") => self.handle_delete(ctx, msg).await?,
        _ => self.handle_default(ctx, msg).await?,
    }
    Ok(())
}

// Also supports subpath-based routing via metadata
async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
    if let Some(subpath) = msg.metadata.get("http_subpath") {
        match subpath.as_str() {
            "metrics" => self.handle_metrics(ctx, msg).await?,
            "health" => self.handle_health(ctx, msg).await?,
            _ => self.handle_default(ctx, msg).await?,
        }
    } else {
        self.handle_default(ctx, msg).await?
    }
    Ok(())
}
```

See [Concepts: FaaS-Style Invocation](concepts.md#faas-style-invocation) and [Architecture: FaaS Invocation](architecture.md#faas-invocation) for more details.

## Flow-Controlled Messaging

PlexSpaces provides sender-side and receiver-side flow control for high-fan-out messaging scenarios. The outbox module (`plexspaces_channel::outbox`, feature `outbox` of `crates/channel/`) composes existing primitives (DB-backed channels, facets, GenServer actors) to deliver throttled, retryable messaging without external infrastructure like Kafka or SQS.

```
SenderActor
  └─ outbox.dispatch() → OutboxRelay (AIMD concurrency, DB-backed channel)
                           ├─ Channel (SQLite/Postgres, durable storage)
                           └─ drain loop → tell() → TargetActor (bounded mailbox)
                                                      MailboxFull → DeliveryError::Capacity
                                                        → AIMD on_rejection() → limit halves
```

### ConcurrencyLimiter (AIMD)

Pure-logic, lock-free concurrency control using the AIMD (Additive Increase Multiplicative Decrease) algorithm — the same approach TCP uses for congestion control.

- **Additive increase**: On successful delivery, limit increases by 1 (up to `max_limit`)
- **Multiplicative decrease**: On RESOURCE_EXHAUSTED, limit halves (down to `min_limit`)
- **Permit model**: `try_acquire()` returns an `Option<Permit>`; the permit's `Drop` impl releases the slot
- **Strategies**: `AIMD` (adaptive) or `FIXED` (static limit, no adjustment)
- **Configuration**: `ConcurrencyConfig` proto — `initial_limit`, `min_limit`, `max_limit`, `strategy`
- **Implementation**: `crates/channel/src/outbox/concurrency_limiter.rs` — AtomicU32, CAS loops, zero async. Built per tenant scope: `ConcurrencyLimiter::new(&ctx, &config)` copies `(tenant_id, namespace)` out of the `RequestContext` (proto `OutboxScope`), rejects an empty tenant, and resolves its metric handles once

### OutboxRelay

Async drain loop that bridges a durable channel to actor delivery at AIMD-controlled concurrency.

- Dequeues message batches from the channel (batch size bounded by available permits)
- Acquires concurrency permits before each delivery
- On success: `limiter.on_success()`, channel `ack()`, increment delivered counter
- On `DeliveryError::Capacity` (mailbox full): `limiter.on_rejection()`, channel `nack(requeue=true, delay=backoff)` with exponential backoff written to `visible_at`
- On other errors: evaluate `should_retry()` from `crates/common/src/retry.rs`; nack with requeue if retryable, otherwise nack to DLQ
- Uses the shared `compute_backoff()` utility with full jitter (configurable `jitter_ratio`)
- **Delayed redelivery**: `nack(requeue=true, delay=Some(duration))` sets `visible_at = now + delay` in the DB; the message is invisible to `receive()` until that timestamp elapses. `delivery_count` is incremented on each nack, enabling per-message retry budgets.
- **Implementation**: `crates/channel/src/outbox/outbox_relay.rs`. `OutboxRelay::new(&ctx, &config, channel, limiter, delivery)` rejects a limiter built for a different scope

### Dispatch Helpers

Pure utility functions for working with outbox proto types. Located in `crates/channel/src/outbox/dispatch_proto.rs`:

| Function | Purpose |
|----------|---------|
| `parse_dispatch_request()` | Decode a `DispatchRequest` from protobuf bytes |
| `build_dispatch_response()` | Construct a `DispatchResponse` with accepted/rejected counts |
| `build_dispatcher_status()` | Build a `DispatcherStatus` from `RelayStats` + `ConcurrencyLimiter` |
| `validate_config()` | Validate `OutboxConfig` constraints (min/max limits, batch size) |

### Outbox Metrics

All outbox metrics use the `plexspaces_outbox_` prefix, carry the bounded labels `tenant_id` and `namespace` (the scope the limiter or relay was built for), and are registered in `unified_metric_definitions()`:

| Metric | Type | Description |
|--------|------|-------------|
| `plexspaces_outbox_relay_delivered_total` | counter | Messages successfully delivered |
| `plexspaces_outbox_relay_errors_total` | counter | Non-backpressure delivery errors |
| `plexspaces_outbox_relay_dead_lettered_total` | counter | Messages sent to DLQ |
| `plexspaces_outbox_relay_retries_total` | counter | Retry attempts |
| `plexspaces_outbox_relay_backpressure_total` | counter | RESOURCE_EXHAUSTED responses |
| `plexspaces_outbox_relay_pending` | gauge | Pending messages in channel |
| `plexspaces_outbox_limiter_current_limit` | gauge | Current AIMD concurrency limit |
| `plexspaces_outbox_limiter_in_flight` | gauge | In-flight concurrency permits |
| `plexspaces_outbox_limiter_success_total` | counter | Permits completed successfully |
| `plexspaces_outbox_limiter_rejection_total` | counter | RESOURCE_EXHAUSTED rejections (triggers MD) |
| `plexspaces_outbox_limiter_acquire_rejected_total` | counter | Permit acquisition failures at capacity |

### End-to-End AIMD Feedback Loop

The outbox flow control system forms a closed feedback loop between sender and receiver:

```
OutboxRelay.dequeue() → acquire permit → deliver(msg) →
  TargetActor mailbox enqueue:
    IF mailbox has capacity → process → Success
      → limiter.on_success() [limit += 1] → channel.ack()
    ELSE → MailboxFull → DeliveryError::Capacity
      → limiter.on_rejection() [limit /= 2]
      → channel.nack(msg_id, requeue=true, delay=compute_backoff())
      → DB: SET visible_at = now + delay, delivery_count += 1
      → message invisible until visible_at passes
      → relay re-dequeues after delay → retry cycle
```

**Tuning guidance**:
- `mailbox_capacity` (actor config): The real admission gate. Size to the actor's sustainable burst capacity.
- `initial_limit` (ConcurrencyLimiter): Start at 2× the expected sustainable concurrency. AIMD will find the right value.
- `min_limit` / `max_limit`: Floor and ceiling for AIMD adaptation. `min_limit=1` ensures at least one message in flight.
- `RetryPolicy.max_attempts`: After this many nack cycles, the message goes to DLQ. Set based on acceptable delivery latency.
- `RetryPolicy.initial_interval_ms` / `backoff_rate`: Control exponential backoff curve. Full jitter is applied automatically.

### PartitionedOutboxRelay (Scalable Fan-Out)

For million-target scenarios where a single relay bottlenecks, `PartitionedOutboxRelay` shards messages across N independent partitions. Each partition has its own channel, AIMD concurrency limiter, and relay task.

**Routing**: `hash(target_actor_id) % N` (FNV-1a) — same target always goes to the same partition, preserving per-recipient message ordering.

**Architecture**:
```
PartitionedOutboxRelay (N=4)
├─ HashRouter: FNV-1a(target_actor_id) % 4 → partition index
├─ Partition 0: InMemoryChannel → ConcurrencyLimiter → OutboxRelay → deliver()
├─ Partition 1: InMemoryChannel → ConcurrencyLimiter → OutboxRelay → deliver()
├─ Partition 2: InMemoryChannel → ConcurrencyLimiter → OutboxRelay → deliver()
└─ Partition 3: InMemoryChannel → ConcurrencyLimiter → OutboxRelay → deliver()
```

**Key API**:
- `PartitionedOutboxRelay::new(&ctx, id, config, delivery)` — creates N partitions for the tenant scope of `ctx` (panics if `num_partitions == 0`; `InvalidConfiguration` for an empty tenant)
- `send(target_actor_id, msg)` — routes to correct partition via hash
- `run()` — spawns N tokio tasks, returns join handles
- `stop()` — stops all relays
- `status()` — aggregates `PartitionedDispatcherStatus` across all partitions
- `num_partitions()` — returns partition count

#### Configuration

Proto (`PartitionedOutboxConfig` in `outbox.proto`):
```protobuf
message PartitionedOutboxConfig {
  uint32 num_partitions = 1;     // >= 1, required
  OutboxConfig per_partition = 2; // applied to each partition's relay
  HashStrategy hash_strategy = 3; // MODULO (default) or CONSISTENT (reserved)
}
```

Each partition inherits the `per_partition` config fields:
- `concurrency` — AIMD limits per partition (each has its own limiter)
- `retry_policy` — retry/backoff per partition relay
- `relay_interval_ms` — poll interval per partition (e.g. 5ms)
- `relay_batch_size` — max dequeue per cycle per partition (e.g. 20)

With 4 partitions and `initial_limit=10`, the aggregate initial concurrency is 4×10=40.

#### State Storage

| State | Where | Lifetime |
|-------|-------|----------|
| Pending messages | InMemoryChannel per partition | Process lifetime only — **not durable** |
| AIMD limit | AtomicU32 per partition limiter | Reconverges from `initial_limit` on restart |
| Delivered/failed counters | AtomicU64 per partition (RelayStats) | Lost on restart; exposed via `status()` and `plexspaces_outbox_*` metrics |
| In-flight permits | AtomicU32 per partition limiter | Transient; released on delivery completion |

**For durable partitioned dispatch**, compose N `OutboxRelay` instances manually with DB-backed channels and a `HashRouter`:

```rust
let router = HashRouter::new(num_partitions);
let relays: Vec<Arc<OutboxRelay>> = (0..num_partitions)
    .map(|i| {
        let channel = create_sqlite_channel(format!("partition-{}", i)).await;
        let limiter = Arc::new(ConcurrencyLimiter::new(&ctx, &concurrency_config)?);
        Arc::new(OutboxRelay::new(&ctx, &config, channel, limiter, delivery.clone())?)
    })
    .collect();

// Route: same API surface, durable storage
let idx = router.route("actor-123") as usize;
relays[idx].channel.send(msg).await?;
```

#### Metrics

All N partition relays of a scope emit to the same `plexspaces_outbox_*` series (no per-partition labels). Counters aggregate across partitions automatically; gauges (`pending`, `in_flight`, `current_limit`) are last-writer-wins. For per-partition visibility, use `status().partition_statuses[i]`.

#### Scaling: Changing Partition Count

Unlike Kafka, partition channels are transient queues — messages flow through in milliseconds, not days. To change partition count:
1. Create a new `PartitionedOutboxRelay` with the desired N
2. Stop sending to the old relay
3. Wait for the old relay to drain (pending → 0)
4. `stop()` the old relay
5. Switch to the new relay

No data movement or rebalancing. No coordination protocol.

#### Gotchas

1. **`num_partitions` must be >= 1** — panics on 0 (matches proto `gte: 1` validation)
2. **`storage_channel` is ignored** — always creates `InMemoryChannel`; not durable
3. **Task lifecycle is caller's responsibility** — `run()` returns handles; caller MUST `stop()` + await all handles before dropping. Dropping handles without `stop()` leaks N background tasks.
4. **Metrics don't distinguish partitions** — all relays emit to shared metric names; use `status()` for per-partition drill-down
5. **Channel capacity** — each partition's channel is sized at `max(relay_batch_size, 100) × 10`; sending faster than relay drains returns a channel-full error
6. **Hash function is not configurable** — always FNV-1a mod N. `HASH_STRATEGY_CONSISTENT` is reserved for future use.

#### Testing

```bash
# All outbox tests (hash_router + partitioned_relay + others):
cargo test -p plexspaces-channel --features outbox --lib outbox::

# Partitioned relay tests only:
cargo test -p plexspaces-channel --features outbox --lib outbox::partitioned_relay

# Hash router tests only:
cargo test -p plexspaces-channel --features outbox --lib outbox::hash_router
```

Tests cover: all-messages-delivered (4 partitions × 100 msgs), status aggregation, same-target-same-partition ordering, zero-partitions panic, and failure-isolation (RESOURCE_EXHAUSTED in one partition doesn't affect others).

**Implementation**: `crates/channel/src/outbox/hash_router.rs` (FNV-1a routing), `crates/channel/src/outbox/partitioned_relay.rs` (relay orchestration).

### Shared Retry Utility

All retry/backoff computation across PlexSpaces uses a single `RetryPolicy` proto type (consolidated from 6 prior duplicate types) and a shared Rust implementation in `crates/common/src/retry.rs`:

- `compute_backoff(policy, attempt, rng)` — exponential backoff with configurable jitter ratio (`jitter_ratio = 0` is deterministic)
- `should_retry(policy, attempt, error)` — checks max attempts and retryable error filters

The `jitter_ratio` field scales the random window: ratio=0.3 means the result falls in `[0.7*cap, cap]`; ratio=1.0 means full jitter `[0, cap]`.

### Conflict Resolution (OVERWRITE / Last-Write-Wins)

When a message arrives with an `idempotency_key` that matches an already-queued (unprocessed) message, the `ConflictResolutionPolicy` field on `Message` determines behavior:

| Policy | Wire value | Behavior |
|--------|-----------|----------|
| `KEEP_ORIGINAL` | 0 (default) | Drop the incoming duplicate; the original queued message is preserved. Use for at-most-once delivery (payments, orders). |
| `OVERWRITE` | 1 | Replace the queued message with the incoming one (Last-Write-Wins). Use for transient state updates (heartbeats, status signals). |

**Sequence number gating**: If both the queued and incoming messages carry a `sequence_number` header, OVERWRITE only replaces when the incoming sequence is strictly greater. This prevents out-of-order delivery from rolling back newer state.

**Implementation layers**:
- **In-memory mailbox** (`crates/channel/src/mailbox/queue.rs`): scans the internal queue (VecDeque), removes the matching entry, then enqueues the new message. Sequence number comparison happens before removal.
- **SQLite and PostgreSQL channel** (`crates/channel/src/sql.rs`, one implementation for both databases): `UPDATE channel_messages SET payload=?, headers_json=?, conflict_resolution=?, timestamp=? WHERE <scope> AND idempotency_key=? AND claim_token=''`, i.e. only a queued message that no consumer has claimed is replaced. If a row was updated, it keeps its queue position (`created_at`); otherwise the message falls through to INSERT. The `conflict_resolution` column is `INTEGER` on SQLite and `SMALLINT` on PostgreSQL (`db/migrations/*/008_channel_messages.up.sql`). The SQL channel statement itself does not compare sequence numbers.

**Proto definition**: `ConflictResolutionPolicy` enum in `proto/plexspaces/v1/common/idempotency.proto`.

### BackpressureStrategy (Consolidated)

The `BackpressureStrategy` enum is defined once in `proto/plexspaces/v1/common.proto` and used by both mailbox and channel configurations. Three strategies:

| Strategy | Wire value | Behavior |
|----------|-----------|----------|
| `ERROR` | 1 (default for bounded) | Return error immediately to the sender. No deadlock risk. |
| `DROP_OLDEST` | 2 | Drop the oldest message in the buffer to make room. |
| `DROP_NEWEST` | 3 | Drop the incoming message (silently accept but discard). |

This replaced the prior duplicate definitions in `mailbox.proto` and `channel.proto`. The old `BLOCK` strategy (sender waits for space) was removed to eliminate deadlock scenarios in actor-to-actor messaging.

### End-to-End AIMD Feedback Loop

PlexSpaces flow control forms a closed feedback loop between the receiver-side admission gate and the sender-side concurrency limiter. The loop runs continuously without operator intervention:

1. **Receiver rejects** — The bounded mailbox tracks pending messages. When the mailbox is full, `tell()` returns `MailboxFull` immediately at enqueue time, before the message reaches the actor's event loop.
2. **Limiter halves** — The `OutboxRelay` receives the `RESOURCE_EXHAUSTED` response and calls `ConcurrencyLimiter::on_rejection()`, which halves the concurrency limit (multiplicative decrease).
3. **Backoff applied** — The relay computes exponential backoff via `compute_backoff(policy, delivery_count)` and calls `channel.nack(msg_id, requeue=true, delay=Some(backoff))`. The channel backend stores `visible_at = now + backoff` on the message row.
4. **Message deferred** — The claim query filters `WHERE visible_at <= now`, so the nacked message is invisible until the backoff expires.
5. **Retry succeeds** — When the message becomes eligible and is delivered successfully, the relay calls `ConcurrencyLimiter::on_success()`, which increments the limit by 1 (additive increase).

This AIMD (Additive Increase / Multiplicative Decrease) sawtooth converges to the receiver's true capacity without coordination between sender and receiver — the rejection signal is the only communication channel.

```
Concurrency
Limit
  50 ┤
     │    ╱╲        ╱╲
  25 ┤   ╱  ╲      ╱  ╲
     │  ╱    ╲    ╱    ╲      ← AIMD sawtooth
  12 ┤ ╱      ╲  ╱      ╲
     │╱        ╲╱        ╲
   1 ┤──────────────────────→ time
     reject   reject   reject
```

### `visible_at` Claims and Deferred Delivery

The `visible_at` column (`BIGINT NOT NULL DEFAULT 0`, Unix epoch milliseconds, migration `008_channel_messages`) on the `channel_messages` table controls when a message can be claimed. A claim sets it to `now + visibility_timeout` and stores a fresh `claim_token`; a nack with backoff sets it to `now + delay`. The table is keyed by `(tenant_id, namespace, channel_name, id)`.

**Storage layer** (SQLite and Postgres; `now` is bound from the channel's injected clock):
- On `receive(max)`: first release expired claims (`claim_token <> '' AND visible_at <= now`: `delivery_count + 1`, or dead-letter/drop once the retry budget is spent), then one atomic statement `WITH picked AS MATERIALIZED (SELECT id ... WHERE visible_at <= now ORDER BY created_at LIMIT n [FOR UPDATE SKIP LOCKED]) UPDATE ... SET visible_at = now + timeout, claim_token = ? ... RETURNING ...`
- On `ack(id)`: `DELETE ... WHERE claim_token <> '' AND visible_at > now` (no live claim: `MessageNotFound`)
- On `nack(id, requeue=true, delay=Some(d))`: `SET claim_token = '', delivery_count = delivery_count + 1, visible_at = now + d`
- On `nack(id, requeue=true, delay=None)`: same with `visible_at = 0` (immediate requeue)

**Why `visible_at` is 0 (not NULL) for immediately visible messages**: an integer comparison is faster than `IS NULL OR <= ?` and avoids NULL semantics in index lookups. The `idx_channel_visible` index covers `(tenant_id, namespace, channel_name, created_at)` for the ordered walk and `idx_channel_claimed` covers the expiry sweep.

### `delivery_count` Persistence

The `delivery_count` column (`INTEGER NOT NULL DEFAULT 0`) tracks how many times a message has been delivered. Unlike the in-memory retry counter in the relay (which resets on restart), `delivery_count` survives relay restarts and process crashes.

The relay reads `delivery_count` from the message on each `receive()` and uses it as the `attempt` parameter to `compute_backoff()`. This means backoff is durable: if a relay crashes after 3 failed deliveries, the replacement relay continues from attempt 4, not attempt 1.

When `delivery_count >= max_retries` (from `RetryPolicy`), the relay calls `nack(id, requeue=false, delay=None)` to dead-letter the message.

### Flow Control Tuning Guide

| Parameter | Location | Default | Effect of increasing | Effect of decreasing |
|-----------|----------|---------|---------------------|---------------------|
| `mailbox_capacity` | actor config | 1000 | More buffer before backpressure; smooths bursts | Tighter admission; earlier `MailboxFull` → faster AIMD decrease |
| `initial_limit` | `ConcurrencyConfig` | 10 | Relay starts with more parallelism; faster ramp-up but may overshoot | Conservative start; slower ramp-up but fewer initial rejections |
| `min_limit` | `ConcurrencyConfig` | 1 | Floor for AIMD decrease; higher floor prevents starvation | Lower floor allows deeper backoff under sustained overload |
| `max_limit` | `ConcurrencyConfig` | 50 | Ceiling for AIMD increase; higher ceiling for high-capacity receivers | Lower ceiling caps throughput even when receiver has headroom |
| `relay_interval_ms` | `OutboxConfig` | 50 | Longer poll interval; lower CPU but higher delivery latency | Shorter interval; lower latency but more polling overhead |
| `relay_batch_size` | `OutboxConfig` | 20 | Larger batches; fewer DB round-trips but higher per-batch latency | Smaller batches; more round-trips but smoother delivery |
| `jitter_ratio` | `RetryPolicy` | 0.3 | More randomness in backoff; better thundering-herd prevention | Less randomness; more predictable but correlated retries |

**Rule of thumb**: Set `mailbox_capacity` to the sustainable burst size the actor can process without latency degradation. Set `initial_limit` to roughly `mailbox_capacity × 0.5`. Set `max_limit` to 2-5× `initial_limit`.

### When to Use What: `tell()` vs `OutboxRelay` vs `PartitionedOutboxRelay`

| Pattern | Use when | Durability | Backpressure | Ordering |
|---------|----------|------------|-------------|----------|
| `actor_ref.tell(ctx, msg)` | Low-latency fire-and-forget to a single known actor. Acceptable to lose messages on crash. | None (in-memory) | Bounded mailbox (`MailboxFull` → `DeliveryError::Capacity`) | Per-actor FIFO |
| `OutboxRelay` | Reliable delivery to one or more actors. Messages must survive crashes. Need retry + DLQ. | Channel-backed (SQLite/Postgres) | AIMD concurrency limiter + `send_at` backoff | Channel FIFO (send_at ordering) |
| `PartitionedOutboxRelay` | High-throughput fan-out to many actors. Need per-recipient ordering + fault isolation between partitions. | In-memory (transient) | Per-partition AIMD limiter | Per-partition FIFO (hash-routed) |

**Decision flow**:
1. Is message loss acceptable? → `tell()`
2. Need durability or retry? → `OutboxRelay` with SQLite/Postgres channel
3. Need fan-out to many targets with ordering? → `PartitionedOutboxRelay`
4. Need durable fan-out? → Manual composition: N `OutboxRelay` instances with a `HashRouter` and DB-backed channels (see "Durable Partitioned Dispatch" above)

**Telemetry fast-path pattern**: Try `tell()` first for lowest latency. If it fails (receiver at capacity), fall back to `OutboxRelay` for reliable delivery. This gives you the best of both: fast-path when the receiver is healthy, guaranteed delivery when it's overloaded.

## Observability

### Metrics

- Actor count and state distribution
- Message throughput and latency
- TupleSpace operations
- Workflow execution times
- Resource usage (CPU, memory, I/O)

### Tracing

- Distributed tracing across actors
- Request correlation IDs
- Span tracking for workflows
- Integration with OpenTelemetry

### Health Checks

- Node health status
- Actor health monitoring
- Backend connectivity
- Resource availability

## APIs and Primitives

### ActorContext API

The `ActorContext` provides actors with access to all system services:

```rust
pub trait ActorContext: Send + Sync {
    // Actor operations
    fn actor_service(&self) -> &dyn ActorService;
    
    // Service discovery
    fn object_registry(&self) -> &dyn ObjectRegistry;
    
    // Coordination
    fn tuplespace(&self) -> &dyn TupleSpaceProvider;
    
    // Channels
    fn channel_service(&self) -> &dyn ChannelService;
    
    // Process groups
    fn process_group_service(&self) -> &dyn ProcessGroupService;
    
    // Facets
    fn facet_service(&self) -> &dyn FacetService;
    
    // Node operations
    fn node_operations(&self) -> &dyn NodeOperations;
}
```

**Usage Example (SDK Handler)**:
```rust
use plexspaces_sdk::{gen_server_actor, plexspaces_handlers, handler, cast_message, json};

#[gen_server_actor]
struct MyActor { data: String }

#[plexspaces_handlers]
impl MyActor {
    #[handler("process")]
    async fn process(&mut self, ctx: &plexspaces_sdk::ActorContext, msg: &plexspaces_sdk::Message) 
        -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        // Send message to another actor via ActorRef
        let target_ref = ctx.get_actor_ref("target").await?;
        let event = cast_message(json!({ "event": "processed" }));
        target_ref.tell(event).await?;
        
        // Write to TupleSpace
        ctx.ts_write("orders", &json!({ "id": "123", "status": "pending" })).await?;
        
        Ok(json!({ "status": "ok" }))
    }
}
```

### ActorRef API

Lightweight handle for sending messages to actors:

```rust
impl ActorRef {
    // Fire-and-forget
    pub async fn tell(&self, message: Message) -> Result<(), ActorError>;
    
    // Request-reply
    pub async fn ask(
        &self,
        message: Message,
        timeout: Duration
    ) -> Result<Message, ActorError>;
    
    // Get actor ID
    pub fn actor_id(&self) -> &ActorId;
    
    // Check if local or remote
    pub fn is_local(&self) -> bool;
}
```

### TupleSpace API

Linda-style coordination operations:

```rust
pub trait TupleSpace: Send + Sync {
    // Blocking operations
    async fn read(&self, pattern: Pattern) -> Result<Tuple, TupleSpaceError>;
    async fn read_with_timeout(
        &self,
        pattern: Pattern,
        timeout: Duration
    ) -> Result<Option<Tuple>, TupleSpaceError>;
    async fn take(&self, pattern: Pattern) -> Result<Tuple, TupleSpaceError>;
    async fn take_with_timeout(
        &self,
        pattern: Pattern,
        timeout: Duration
    ) -> Result<Option<Tuple>, TupleSpaceError>;
    
    // Non-blocking operations
    async fn read_if_exists(&self, pattern: Pattern) -> Result<Option<Tuple>, TupleSpaceError>;
    async fn take_if_exists(&self, pattern: Pattern) -> Result<Option<Tuple>, TupleSpaceError>;
    async fn read_all_if_exists(&self, pattern: Pattern) -> Result<Vec<Tuple>, TupleSpaceError>;
    async fn take_all_if_exists(&self, pattern: Pattern) -> Result<Vec<Tuple>, TupleSpaceError>;
    
    // Write operations
    async fn write(&self, tuple: Tuple) -> Result<(), TupleSpaceError>;
    async fn write_all(&self, tuples: Vec<Tuple>) -> Result<(), TupleSpaceError>;
    
    // Utility operations
    async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError>;
    async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError>;
    async fn wait_until_exists(&self, pattern: Pattern) -> Result<(), TupleSpaceError>;
    async fn clear(&self) -> Result<(), TupleSpaceError>;
    
    // Advanced operations
    async fn subscribe(
        &self,
        pattern: Pattern,
        listener: Arc<dyn TupleSpaceListener>,
        qos: QoSLevel,
        actions: ActionType,
    ) -> Result<SubscriptionId, TupleSpaceError>;
    
    async fn unsubscribe(&self, subscription_id: SubscriptionId) -> Result<(), TupleSpaceError>;
}
```

### Workflow API

Durable workflow orchestration:

```rust
pub trait WorkflowContext: Send + Sync {
    // Execute workflow step
    async fn step<F, Fut>(
        &self,
        step_id: &str,
        f: F
    ) -> Result<serde_json::Value, WorkflowError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<serde_json::Value, WorkflowError>>;
    
    // Wait for external signal
    async fn wait_for_signal(
        &self,
        signal_name: &str,
        timeout: Duration
    ) -> Result<serde_json::Value, WorkflowError>;
    
    // Send signal to workflow
    async fn send_signal(
        &self,
        workflow_id: &str,
        signal_name: &str,
        data: serde_json::Value
    ) -> Result<(), WorkflowError>;
    
    // Query workflow state (read-only)
    async fn query(
        &self,
        query_name: &str,
        args: serde_json::Value
    ) -> Result<serde_json::Value, WorkflowError>;
}
```

### Journaling API

Durable execution and event sourcing:

```rust
pub trait Journal: Send + Sync {
    // Append journal entry
    async fn append_entry(&self, ctx: &RequestContext, entry: &JournalEntry) -> Result<u64, JournalError>;
    
    // Replay from sequence number
    async fn replay_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64
    ) -> Result<Vec<JournalEntry>, JournalError>;
    
    // Get latest checkpoint
    async fn get_latest_checkpoint(
        &self,
        ctx: &RequestContext,
        actor_id: &str
    ) -> Result<Checkpoint, JournalError>;
    
    // Save checkpoint
    async fn save_checkpoint(
        &self,
        ctx: &RequestContext,
        checkpoint: &Checkpoint
    ) -> Result<(), JournalError>;
}
```

### Supervisor API

Fault tolerance and restart management:

```rust
pub trait Supervisor: Send + Sync {
    // Add child actor
    async fn add_child(&self, spec: ChildSpec) -> Result<ActorId, SupervisorError>;
    
    // Remove child actor
    async fn remove_child(&self, actor_id: &ActorId) -> Result<(), SupervisorError>;
    
    // Restart child actor
    async fn restart_child(&self, actor_id: &ActorId) -> Result<(), SupervisorError>;
    
    // Get supervisor stats
    async fn get_stats(&self) -> Result<SupervisorStats, SupervisorError>;
}
```

### Channel Service API

Queue and topic patterns with support for multiple backends. The node owns one `ChannelServiceImpl` (crate `plexspaces-channel`, feature `channel-service`) that serves all tenants; see the scoping rules in the [channel README](../crates/channel/README.md#channelservice-scoping-and-lifecycle):

```rust
pub trait ChannelService: Send + Sync {
    // Every call carries the caller's RequestContext: a channel is addressed by
    // (tenant_id, namespace, name), so tenants never see each other's channels.

    // Send to queue (load-balanced)
    async fn send_to_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        message: Message
    ) -> Result<String, Error>;

    // Publish to topic (all subscribers)
    async fn publish_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
        message: Message
    ) -> Result<String, Error>;

    // Subscribe to topic
    async fn subscribe_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str
    ) -> Result<BoxStream<Message>, Error>;

    // Receive from queue. None = wait until a message arrives (or shutdown);
    // Some(Duration::ZERO) = non-blocking poll; Some(d) = wait at most d.
    // The message is consumed: delivery through this trait is at-most-once.
    async fn receive_from_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        timeout: Option<Duration>
    ) -> Result<Option<Message>, Error>;

    // Close every channel of every scope (node shutdown); the service stays closed
    async fn shutdown(&self);
}
```

`ChannelServiceImpl` bounds what one tenant can consume: a per-`(tenant, namespace)` channel
quota (`with_scope_quota`, default 1 000), a node-wide channel cap (`with_max_channels`,
default 10 000), a maximum encoded message size (`with_max_message_bytes`, default 1 MiB) and
a bounded queue capacity per channel. Idle channels are recycled scope-first. Worst-case
in-memory footprint is `channels x capacity x max message bytes`; see the
[channel README](../crates/channel/README.md#channelservice-scoping-and-lifecycle).

WASM guests reach the service through the `channels` WIT interface. `channel-receive` with
`timeout-ms = 0` polls. `channel-ack`, `channel-nack`, `channel-subscribe` and
`channel-unsubscribe` return a `not-supported` error: `channel-receive` consumes the message
(at-most-once), so there is nothing to settle, and the guest ABI has no way to push
subscription messages. A receipt-based ack/nack API (the trait would return a receipt id from
receive) would be the path to at-least-once for guests on durable backends; it is not provided.

### Channel Backends

PlexSpaces supports multiple channel backends, each optimized for different use cases. The **OutboxRelay** (`crates/channel/src/outbox/`) uses DB-backed channels (SQLite/Postgres) as durable outbox storage, draining messages at AIMD-controlled concurrency — see [Flow-Controlled Messaging](#flow-controlled-messaging) for details.

#### InMemory Channel
- **Use Case**: Testing and development
- **Durability**: Non-durable (messages lost on restart)
- **Performance**: Fastest (in-process)
- **ACK/NACK**: Supported
- **Graceful Shutdown**: Continues accepting messages (no persistence needed)

#### Redis Channel
- **Use Case**: Production distributed messaging
- **Durability**: Durable (leases on Redis sorted sets, with persistence)
- **Performance**: Low latency (< 1ms local)
- **ACK/NACK**: Supported (consumer groups)
- **Graceful Shutdown**: Stops accepting new, completes in-progress
- **Features**: Consumer groups, message recovery, DLQ support

#### Kafka Channel
- **Use Case**: High-throughput production messaging
- **Durability**: Durable (Kafka persistence)
- **Performance**: High throughput (> 100K msg/sec)
- **ACK/NACK**: Supported (consumer groups)
- **Graceful Shutdown**: Stops accepting new, completes in-progress
- **Features**: Partitions, consumer groups, message recovery

#### SQLite Channel
- **Use Case**: Single-node persistence, testing
- **Durability**: Durable (file-based)
- **Performance**: Moderate (disk I/O)
- **ACK/NACK**: Supported with delayed redelivery (`send_at`, `delivery_count`)
- **Graceful Shutdown**: Stops accepting new, completes in-progress
- **Features**: Message recovery, WAL mode, file-based persistence, delayed redelivery via `send_at` column, per-message retry tracking via `delivery_count`

#### NATS Channel
- **Use Case**: Lightweight pub/sub
- **Durability**: Configurable (JetStream for durability)
- **Performance**: Low latency
- **ACK/NACK**: Supported (with JetStream)
- **Graceful Shutdown**: Stops accepting new, completes in-progress

#### UDP Channel
- **Use Case**: Low-latency cluster-wide messaging
- **Durability**: Non-durable (best-effort delivery)
- **Performance**: Sub-millisecond latency
- **ACK/NACK**: Not supported (best-effort)
- **Graceful Shutdown**: Closes socket, stops receiving
- **Features**: 
  - Multicast pub/sub for cluster-wide broadcasting
  - Requires `cluster_name` configuration (release `node.cluster_name` or `PLEXSPACES_CLUSTER_NAME` via `config_manager`)
  - Nodes with same `cluster_name` can communicate
  - TTL configuration for network scope
  - Maximum message size enforcement

**UDP Channel Configuration**:
```rust
let udp_config = UdpConfig {
    multicast_address: "239.255.0.1".to_string(), // Multicast IP (224.0.0.0-239.255.255.255)
    multicast_port: 9999,
    bind_address: "0.0.0.0".to_string(), // Bind to all interfaces
    ttl: 1, // Local network only (increase for routing)
    max_message_size: 1400, // Ethernet MTU (recommended)
    unicast_mode: false, // Use multicast (true for point-to-point)
    cluster_name: "my-cluster".to_string(), // Required: nodes with same name can communicate
    interface_name: String::new(), // Optional: specific network interface
};
```

### Mailbox Dual-Queue Architecture

Every actor mailbox maintains **two independent queues** to guarantee that lifecycle signals are never buried under application load:

```
Mailbox
 ├─ ctrl_queue  (unbounded, no back-pressure)
 │    __DOWN__, __EXIT__, __PING__, __PONG__, __INFO__, …
 └─ data_queue  (bounded, back-pressure applies)
      call, cast, timer, …
```

**Routing rule**: a message whose `message_type` starts with `"__"` is a *control message* and is routed to the ctrl queue.  All other messages go to the data queue.

**Dequeue priority**: on every `dequeue()` call, the ctrl queue is checked first via a single `Relaxed` atomic load (`ctrl_size`).  When empty (steady state) this is one branch — zero mutex cost.

```rust
use plexspaces_actor::{is_ctrl_message, CTRL_MSG_PREFIX, create_ping_message};

// Check classification
assert!(is_ctrl_message("__DOWN__"));
assert!(!is_ctrl_message("call"));

// Liveness probe — auto-replied as __PONG__ by the actor run loop
let ping = create_ping_message(my_id, target_id);
let pong = target.ask(ping, Duration::from_millis(100)).await?;
```

**`__PING__` / `__PONG__`**: the actor run loop handles `__PING__` automatically before dispatching to actor code.  A `__PONG__` reply with the same `correlation_id` is sent back, allowing the caller's `ask()` future to complete without any actor-level handler.

**Data queue**: one `MessageQueue` behind a short `std::sync::Mutex` (never held across an `.await`) decides capacity, backpressure and last-write-wins atomically. In-memory mailboxes let the actor pop it directly (no background task); ordering (FIFO, LIFO, random, priority) is applied when a message is taken.

| Mailbox backing | Data path | Delivery |
|-----------------|-----------|----------|
| In-memory (default) | actor pops the queue | at most once |
| Durable (SQLite/Postgres/Redis/Kafka/SQS) | queue (staging) -> writer -> `Channel` -> pump (claims) -> actor | at least once |

A durable mailbox is one given a persistent channel; a backend that cannot persist, acknowledge and redeliver is rejected with `MailboxError::PersistenceUnavailable` (see [channel README](../crates/channel/README.md#persistence-rules)).

```rust
use plexspaces_channel::mailbox::MailboxBuilder;

// Create mailbox with Redis channel backend
let (mailbox, receiver) = MailboxBuilder::new()
    .with_redis("redis://localhost:6379".to_string())
    .build("actor-mailbox".to_string())
    .await?;

// The actor loop acks a message after its handler succeeded and nacks it after a failure.
// A nacked message is requeued, or dead-lettered once the channel's retry policy is exhausted;
// a message never acked is redelivered after the visibility timeout. Handlers must be idempotent.
```

**Mailbox Graceful Shutdown**:
```rust
mailbox.graceful_shutdown(Some(Duration::from_secs(30))).await?;
```

**Actor Integration**:
- `Actor::stop()` automatically calls `mailbox.graceful_shutdown()` for non-memory channels
- In-progress messages complete before actor terminates
- Replies are sent for completed messages
- ACK/NACK handled in actor message processing loop

See [Durability Documentation](durability.md) for comprehensive channel and mailbox documentation.

### Process Group Service API

Group communication for actor sets (Erlang pg/pg2-inspired).

A `group_name` is 1 to 255 characters with no control or invisible character (Unicode Cf, variation selectors, whitespace other than a plain space, ...) and no `:member` segment. The proto pattern is only a coarse first filter; the registry (`validate_group_name`) is the authority, enforces the full rule on every operation and answers `ProcessGroupErrorCode` `InvalidGroupName` (see [Error codes](#error-codes)). Rejected alternatives: refusing every `:` (it breaks names such as `channel:general`), the pattern `^[a-z][a-z0-9_-]*$` (it excludes names in use), escaping the separator in the storage key (every key and reader would change), and a general-category crate for the invisible-character list (a new dependency for one predicate).

```rust
pub trait ProcessGroupService: Send + Sync {
    /// Create a new process group
    async fn create_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), Error>;
    
    /// Delete a process group
    async fn delete_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), Error>;
    
    /// Join process group with optional topic subscriptions
    async fn join_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        topics: Vec<String>,
    ) -> Result<(), Error>;
    
    /// Leave process group
    async fn leave_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
    ) -> Result<(), Error>;
    
    /// Get all group members across cluster
    async fn get_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, Error>;
    
    /// Get only local members (this node)
    async fn get_local_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, Error>;
    
    /// List all groups for tenant/namespace
    async fn list_groups(
        &self,
        ctx: &RequestContext,
    ) -> Result<Vec<String>, Error>;
    
    /// Publish message to group members (with optional topic filter)
    async fn publish_to_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic: Option<&str>,
        message: Message,
    ) -> Result<u32, Error>; // Returns number of recipients
}
```

**Key Features**:
- **RequestContext**: All operations use `RequestContext` for tenant/namespace isolation
- **Topic Filtering**: Optional topic parameter for fine-grained pub/sub
- **Multi-tenancy**: Groups scoped by tenant_id + namespace from RequestContext
- **Erlang pg2 Semantics**: Multiple joins, local vs global members, join_count tracking
- **gRPC Service**: Full gRPC service implementation in `plexspaces-services`
- **ServiceLocator Integration**: Available via `service_locator.get_process_group_service()`

**See Also**:
- [Process groups module](../crates/actor/src/process_groups.rs) - Process group service and API (module documentation)
- [Channel ProcessGroup Backend](../crates/channel/src/process_group_backend.rs) - Channel implementation using ProcessGroupService

### Object Registry API

Service discovery and registration:

```rust
pub trait ObjectRegistry: Send + Sync {
    // Lookup object
    async fn lookup(
        &self,
        tenant_id: &str,
        object_id: &str,
        namespace: &str,
        object_type: Option<ObjectType>
    ) -> Result<Option<ObjectRegistration>, Error>;
    
    // Register object
    async fn register(
        &self,
        registration: ObjectRegistration
    ) -> Result<(), Error>;
    
    // Unregister object
    async fn unregister(
        &self,
        tenant_id: &str,
        namespace: &str,
        object_id: &str
    ) -> Result<(), Error>;
}
```

## WASM Runtime & SDKs

### Architecture

The WASM runtime provides polyglot actor support through one canonical WIT package,
`plexspaces:actor@0.1.0`, with two worlds for the two execution styles:

```
SDK Layer (Python/TypeScript/Go/Rust)
  ↓ decorators (@actor, @handler, state())
WIT Interface (Contract)
  actor-world (deployable polyglot actors) │ plexspaces-actor (native typed actors)
  ↓
Host Bindings
  Actor-world host adapter  │ ComponentHost
  ↓
HostFunctions (Service Gateway)
  ↓ delegates to framework services
Framework (Node, ActorRef, ActorRegistry, TimerFacet, etc.)
```

### WIT Host Interface (actor-world)

The `actor-world` world in `wit/plexspaces-actor` is the deployable interface for Python,
TypeScript, Go, and Rust WASM actors. Its ABI is proto-bytes-first:

- all request/response bodies are `list<u8>` carrying protobuf wire bytes,
- operation names remain typed WIT methods,
- failures use `result<_, actor-error>` rather than stringly `"ERROR:..."` conventions,
- SDKs own protobuf encode/decode while host code delegates to `HostFunctions` and core services.

The flat `interface host` has been reorganized into 9 namespaced WIT interfaces. Each maps directly
to a namespace accessor in the SDKs (Python: `host.kv.*`, Go: `host.KV().*`, TypeScript: `host.kv.*`).

| WIT Interface | Functions |
|---|---|
| `host-logging` | `log`, `now-ms` |
| `host-actor` | `send`, `ask`, `self-id`, `spawn`, `stop`, `link`, `unlink`, `monitor`, `demonitor`, `send-after`, `pg-join`, `pg-leave`, `pg-members`, `pg-broadcast` |
| `host-kv` | `kv-get`, `kv-put`, `kv-delete`, `kv-list`, `kv-put-with-ttl`, `kv-get-ttl`, `kv-cas`, `kv-increment`, `kv-multi-get`, `kv-multi-put`, `alarm-set`¹, `alarm-get`¹, `alarm-delete`¹ |
| `host-ts` | `ts-write`, `ts-read`, `ts-take`, `ts-read-all` |
| `host-locks` | `lock-acquire`, `lock-release`, `lock-renew` |
| `host-blob` | `blob-upload`, `blob-download`, `blob-delete`, `blob-list` |
| `host-pool` | `pool-checkout`, `pool-checkin`, `pool-get-metrics` |
| `host-shard` | `create-shard-group`, `bulk-update-shard-group`, `map-shard-group`, `broadcast-shard-group`, `reduce-shard-group`, `all-reduce-shard-group`, `barrier-shard-group`, `scatter-gather`, `spawn-actors`, `application-metrics-add`, `application-get-metrics`, `application-get-status` |
| `host-http` | `http-fetch` |

¹ Alarm functions are co-located in `host-kv` at the WIT level for implementation simplicity; SDK code uses the `host.alarm` / `host.Alarm()` namespace accessor for a clean API surface.

Additional standalone interfaces in the same WIT package:

| WIT Interface | Functions |
|---|---|
| `channels` | `channel-send`, `channel-send-with-options`, `channel-receive`, `channel-publish`, `channel-subscribe`, `channel-unsubscribe`, `channel-ack`, `channel-nack`, `channel-create`, `channel-delete`, `channel-depth` |
| `outbox` | `outbox-dispatch`, `outbox-status` |
| `registry` | `register`, `unregister`, `lookup`, `lookup-by-alias`, `discover`, `heartbeat` |

**Deprecated flat interface**: The original single `interface host` with ~60 methods remains compiled
in for backward compatibility but is deprecated. New code should use the namespaced interfaces and
the corresponding SDK namespace accessors.

### State Preservation

WASM components are re-instantiated after each `handle()` call (wasmtime Component Model re-entrancy guard). State is preserved via a `get_state` → drop → `set_state` cycle:

1. After `handle()` completes, call `get_state()` on the current instance
2. Drop the old Store and create a fresh WASM instance
3. Call `init(config)` on the fresh instance
4. Call `set_state(saved_state)` to restore actor state

### Design Decisions

- **No `parent-id`**: The framework uses Erlang-style supervisor trees for hierarchy, not explicit parent/child tracking exposed to individual WASM actors.
- **No `cancel-timer`**: Timer/reminder management is handled by the framework's `TimerFacet`/`ReminderFacet` (actor facets). Actors can be stopped to cancel pending timers.
- **Durable alarms vs. `send-after`**: `alarm-set(timestamp_ms)` is a single durable per-actor alarm stored as the reserved reminder `__alarm__` and delivered, at least once, only by the node's `ReminderService` (which `alarm-set` wakes; it survives deactivation and restarts). The time is validated (rejected beyond year 9999). `send-after` is a non-durable in-process timer. When the alarm fires the runtime delivers a `"__alarm__"` message to the actor's `handle()` function. `alarm-delete` cancels it; `alarm-set` called again replaces the pending alarm atomically.
- **`kv-multi-get` / `kv-multi-put` WIT encoding**: TinyGo cannot pass WIT `list<string>` as host-import inputs, so both functions use `payload` (list<u8>) at the WIT boundary. The caller JSON-encodes the key list / entry map; the host parses JSON and delegates to the `KeyValueStore` trait. Binary values are base64-encoded within the JSON to preserve arbitrary bytes.
- **`send-after` with tracked JoinHandles**: Timer tasks are stored in `SimpleHostImpl::pending_timers` for proper cleanup when the actor stops.

### SDKs

| Language | Location | Build Tool | Status | Registry API |
|----------|----------|------------|--------|---|
| Python | `sdks/python/` | componentize-py | Available | `host.registry.lookup_by_alias(ctx, alias)` |
| TypeScript | `sdks/typescript/` | jco componentize | Available | `host.registry.lookupByAlias(alias)` |
| Go | `sdks/go/` | TinyGo | Available | `host.Registry().LookupByAlias(alias)` |
| Rust | `sdks/rust/plexspaces-sdk` | cargo (native) | Available | `plexspaces_sdk::object_registry::lookup_actor_by_identity(...)` |

Each SDK exposes `register`, `unregister`, `lookup`, `lookup-by-alias`, `discover`, and `heartbeat` for the Object Registry. The `lookup-by-alias` function implements the Orleans grain directory pattern using alias keys of the form `"{actor_type}:{name}:{namespace}:{tenant_id}"`.

All SDKs also expose the **outbox** (flow-controlled messaging) sub-API:

| Language | Accessor | Dispatch | Status |
|----------|----------|----------|--------|
| Python | `host.outbox` | `host.outbox.dispatch(ctx, dispatcher_id, targets, payload, msg_type, key)` | `host.outbox.status(ctx, dispatcher_id)` |
| TypeScript | `host.outbox` | `host.outbox.dispatch(ctx, id, targets, payload, type, key)` | `host.outbox.status(ctx, id)` |
| Go | `host.Outbox()` | `host.Outbox().Dispatch(ctx, id, targets, payload, type, key)` | `host.Outbox().Status(ctx, id)` |
| Rust (native) | `plexspaces_sdk::OutboxRelay` | Direct API — `OutboxRelay`, `ConcurrencyLimiter`, `DeliveryError` | `RelayStats` |

See [SDK documentation](sdk.md) and [WASM deployment guide](wasm-deployment.md) for details.

### Multi-Actor WASM Modules

A single WASM module can host multiple actor roles (e.g. `leader` and `worker` in a
parameter-server pattern). The framework distinguishes them via `ActorSpawnSpec.role`, which
is sourced from the `role` field in `app-config.toml`:

```toml
[[supervisor.children]]
name   = "leader"
actor_type = "parameter_server_wasm"
role   = "leader"

[[supervisor.children]]
name   = "worker"
actor_type = "parameter_server_wasm"
role   = "worker"
```

At activation the framework writes `"role"` into the WASM init payload JSON.  Each SDK
provides a router that reads this field and selects the matching actor class:

| SDK | Router / Dispatch |
|-----|-------------------|
| Go | `ActorRouter.Route(role, factory)` in `sdks/go/plexspaces/router.go` |
| TypeScript | `ActorRouter.route(role, factory)` in `sdks/typescript/src/router.ts` |
| Python | `select_actor_class(config, class_map, default)` in `sdks/python/plexspaces/runtime.py` |

Dispatch priority in all three SDKs (mirrors Erlang supervisor child-spec semantics):
1. `config["role"]` — exact match, then suffix match on compound aliases
2. Normalised `actor_id` name component — longest prefix wins
3. `config["actor_type"]` — shared behavior class fallback for single-role modules

## Database Models and ER Diagram

PlexSpaces uses multiple database tables across different services for persistence and coordination. Each service has its own schema optimized for its specific use case.

### Overview

This section documents the database schemas for all PlexSpaces services that require persistent storage. Understanding these schemas is essential for:

- **Operators**: Capacity planning, backup strategies, and performance tuning
- **Developers**: Understanding data relationships and implementing new features
- **Debuggers**: Troubleshooting issues by inspecting database state

### Multi-Backend Support

All database-backed services support multiple storage backends:

| Backend | Use Case | Configuration |
|---------|----------|---------------|
| **SQLite** | Development, testing, embedded deployments | File path or `:memory:` |
| **PostgreSQL** | Production, multi-node clusters | Connection URL |
| **DynamoDB** | AWS serverless deployments | Table name + region |

For in-memory testing, use SQLite with `:memory:` path, which provides fast, isolated storage without persistence.

### Unified Migrations

All schema migrations live in a single place and run once at database connection time:

- **Location**: `db/migrations/sqlite/` and `db/migrations/postgres/` (see [plexspaces-db](../db/README.md)).
- **When**: The service locator calls `plexspaces_db::run_migrations(connection_string)` at startup before creating any store. File-based and PostgreSQL databases use this path only.
- **In-memory**: For SQLite `:memory:`, unified migrations are skipped (each connection is a fresh DB). Each store that supports `:memory:` creates its own schema inline when connected to `:memory:` so tests and single-process in-memory usage work without running the full migration set.
- **Stores that open their own pool**: the user, tenant and API token stores of the node (`open_user_pool` in `crates/node/src/node/grpc_server.rs`) open their pool with `plexspaces_db::open_sqlite_pool_with` when `auto_migrate` is set or the database is in memory, which applies the unified migrations through that pool (idempotent); otherwise the schema is the operator's and the pool is opened without migrating. An in-memory database exists only on the pool that created it, so it cannot be migrated from outside. Before the user service starts, `user_schema_usable` reads the `users`, `tenants` and `api_tokens` tables and checks the stored tenant names: with authentication on a schema that cannot be read stops the node start; with authentication off the user service is skipped with a warning. Rejected: creating tables inline (a second copy of the schema).

### Service Database Tables Overview

| Service | Crate | Tables | Purpose |
|---------|-------|--------|---------|
| **Object Registry** | `crates/actor` (`object_registry/`) | `object_registrations` | Unified service discovery with indexed columns; discovery pages by offset or by a primary-key keyset cursor (`DiscoverCursor`, gRPC `page_token`), see the [actor README](../crates/actor/README.md#object-registry) |
| **Locks** | `crates/keyvalue` (`locks` module) | `locks` | Distributed lock coordination |
| **Scheduler** | `crates/scheduler` | `scheduling_requests` | Actor scheduling metadata |
| **Channel** | `crates/channel` | `channel_messages` | Persistent message queuing |
| **Workflow** | `crates/workflow` | `workflow_definitions`, `workflow_executions`, `workflow_execution_labels`, `step_executions`, `signals` | Durable workflow orchestration |
| **Journaling** | `crates/journaling` | `journal_entries`, `checkpoints`, `actor_events`, `reminders` | Event sourcing and actor state persistence |
| **Blob** | `crates/blob` | `blob_metadata` | Object storage metadata |
| **TupleSpace** | `crates/tuplespace` | `tuples` | Linda-style coordination |
| **KeyValue** | `crates/keyvalue` | `kv_store` | General key-value storage |

### Entity-Relationship Diagram

```mermaid
erDiagram
    object_registrations {
        text tenant_id PK
        text namespace PK
        text object_id PK
        int object_type
        text object_name
        text version
        text node_id
        text grpc_address
        text object_category
        int health_status
        timestamp last_heartbeat
        timestamp created_at
        timestamp updated_at
        blob registration_blob
    }

    locks {
        text tenant_id PK
        text namespace PK
        text lock_key PK
        text holder_id
        text version
        timestamp expires_at
        int lease_duration_secs
        timestamp last_heartbeat
        bool locked
        jsonb metadata
    }

    scheduling_requests {
        string request_id PK
        string status
        jsonb requirements_json
        string namespace
        string tenant_id
        string selected_node_id
        string actor_id
        string error_message
        timestamp created_at
        timestamp scheduled_at
        timestamp completed_at
        jsonb metadata_json
    }

    channel_messages {
        string id PK
        string channel_name
        blob payload
        timestamp timestamp
        bool acked
        timestamp created_at
    }

    workflow_definitions {
        string tenant_id PK
        string namespace PK
        string id PK
        string version PK
        string name
        blob definition_proto
        timestamp created_at
        timestamp updated_at
    }

    workflow_executions {
        string execution_id PK
        string tenant_id FK
        string namespace FK
        string definition_id FK
        string definition_version FK
        string status
        string current_step_id
        string input_json
        string output_json
        string error
        string node_id
        int version
        timestamp last_heartbeat
        string metadata_json
        timestamp created_at
        timestamp started_at
        timestamp completed_at
    }

    workflow_execution_labels {
        string execution_id PK
        string label_key PK
        string label_value
    }

    step_executions {
        string step_execution_id PK
        string execution_id FK
        string step_id
        string status
        string input_json
        string output_json
        string error
        int attempt
        string metadata_json
        timestamp started_at
        timestamp completed_at
    }

    signals {
        string signal_id PK
        string execution_id FK
        string signal_name
        string payload
        timestamp received_at
    }

    journal_entries {
        string id PK
        string actor_id
        bigint sequence
        timestamp timestamp
        string correlation_id
        string entry_type
        blob entry_data
    }

    checkpoints {
        string actor_id PK
        bigint sequence PK
        timestamp timestamp
        blob state_data
        int compression
        jsonb metadata
        int state_schema_version
    }

    actor_events {
        string id PK
        string actor_id
        bigint sequence
        string event_type
        blob event_data
        timestamp timestamp
        string caused_by
        jsonb metadata
    }

    reminders {
        string actor_id PK
        string reminder_name PK
        bigint interval_seconds
        int interval_nanos
        bigint first_fire_time_seconds
        int first_fire_time_nanos
        blob callback_data
        int max_occurrences
        bigint last_fired_seconds
        bigint next_fire_time_seconds
        int fire_count
        bool is_active
        bigint created_at
        bigint updated_at
    }

    blob_metadata {
        string blob_id PK
        string tenant_id
        string namespace
        string name
        string sha256
        string content_type
        bigint content_length
        string etag
        string blob_group
        string kind
        string metadata_json
        string tags_json
        timestamp expires_at
        timestamp created_at
        timestamp updated_at
    }

    tuples {
        string id PK
        string tuple_data
        string created_at
        string expires_at
        int renewable
    }

    kv_store {
        string tenant_id PK
        string namespace PK
        string key PK
        blob value
        bigint expires_at
        bigint created_at
        bigint updated_at
    }

    workflow_definitions ||--o{ workflow_executions : "defines"
    workflow_executions ||--o{ workflow_execution_labels : "has"
    workflow_executions ||--o{ step_executions : "contains"
    workflow_executions ||--o{ signals : "receives"
```

### Object Registry Schema Details

The `object_registrations` table uses indexed columns for fast queries while preserving the full `ObjectRegistration` protobuf blob:

**Indexed Columns (for fast queries):**
- `tenant_id`, `namespace`, `object_id` - Primary key for tenant isolation
- `object_type` - Discover by type (actors, services, nodes, etc.)
- `node_id` - Find objects on a specific node
- `health_status` - Filter by health state (`health_statuses` filters by a set of states in one read)
- `last_heartbeat` - Find stale registrations
- `object_category` - Filter by sub-type (e.g., "GenServer", "redis")

**Blob Column:**
- `registration_blob` - Full `ObjectRegistration` protobuf for complete data

**Performance:**
- `heartbeat()` - O(1) single column UPDATE (no blob read/write)
- `discover()` - O(log n + k) using indexed columns
- `lookup()` - O(1) primary key lookup

### Multi-Backend Support

Each service supports multiple database backends:

| Service | SQLite | PostgreSQL | DynamoDB | Redis |
|---------|--------|------------|----------|-------|
| Object Registry | Yes | Yes | Yes | - |
| Locks | Yes | Yes | Yes | Yes |
| KeyValue | Yes | Yes | Yes | Yes |
| Workflow | Yes | Yes | - | - |
| Journaling | Yes | Yes | Yes (own tables, not `db/migrations`) | - |
| Channel | Yes | Yes | - | - |
| Blob (metadata) | Yes | Yes | - | - |
| TupleSpace | Yes | Yes | - | Yes |
| Scheduler | Yes | Yes | - | - |

> **Note**: For testing, use SQLite with `:memory:` connection string. This provides the same interface as file-backed SQLite but with faster, non-persistent storage.

### Related Resources

Schema definitions are in `db/migrations/`; service-specific behavior and table usage are documented in each crate:

| Service | README | Tables (in `db/migrations/`) |
|---------|--------|------------------------------|
| Object Registry | [README](../crates/actor/README.md#object-registry) | `002_object_registrations` |
| Locks | [README](../crates/keyvalue/README.md#distributed-locks) | `003_locks` |
| KeyValue | [README](../crates/keyvalue/README.md) | `001_keyvalue_store` |
| Journaling | [README](../crates/journaling/README.md) | `004`–`006` (journal, actor_events, reminders) |
| Scheduler | [README](../crates/scheduler/README.md) | `007_scheduling_requests` |
| Channel | [README](../crates/channel/README.md) | `008_channel_messages` |
| Blob | [README](../crates/blob/README.md) | `009_blob_metadata` |
| Workflow | [README](../crates/workflow/README.md) | `010`–`014` (definitions, executions, labels, steps, signals) |
| TupleSpace | [README](../crates/tuplespace/README.md) | `015_tuples` |

See [db/README.md](../db/README.md) for how migrations are run at startup.

## WebSocket Transport

WebSocket is a first-class transport alongside gRPC and REST. It targets thin clients — browsers, edge devices, IoT nodes — that make outbound TCP connections but have no inbound port for gRPC.

### Transport Client Traits

`ActorTransportClient` and `NodeTransportClient` in `crates/service-traits` abstract over gRPC and WS routing. High-level services (`ActorServiceImpl`, `NodeRegistry`) call these traits and never know which transport is used.

```rust
// crates/service-traits/src/transport_client.rs
#[async_trait]
pub trait ActorTransportClient: Send + Sync {
    async fn send_message(&self, node_id: &str, req: ...) -> Result<...>;
    async fn ask_reply(&self, node_id: &str, req: ...) -> Result<...>;
}
```

`WsActorTransportClient` checks `WsRegistry::get_sender(node_id)` first; if connected, wraps the request in a `WsFrame` and sends it via the session's `mpsc::Sender`. If not connected, delegates to `GrpcActorTransportClient`.

### WsRegistry

`WsRegistry` (`crates/node/src/ws_registry.rs`) tracks live WebSocket sessions in an `RwLock<HashMap<String, WsSession>>`. Each `WsSession` holds:

| Field | Type | Purpose |
|-------|------|---------|
| `node_id` | `String` | Canonical ID (ULID if client sent empty) |
| `sender` | `mpsc::Sender<WsFrame>` | Channel to the writer task for this connection |
| `role` | `NodeRole` | Always `NodeRoleThin` for WS connections |
| `tenant_id` | `String` | Extracted from JWT at upgrade time |
| `connected_at` | `Instant` | Session start time |
| `last_heartbeat` | `Instant` | Updated on each heartbeat frame |

Access via `ServiceLocator::get_ws_registry()` which returns `Arc<dyn WsRegistryTrait>`.

### WS Route Handler

`crates/node/src/http_routes/ws_routes.rs`:

1. **Upgrade** — JWT validated at HTTP upgrade (`ws_upgrade_handler`); tenant extracted and stored in `WsRouteState`.
2. **Split** — Socket split into `(write, read)`. A writer task drains an `mpsc::Receiver<WsFrame>` into the socket (capacity 256).
3. **Handshake** — `await_registration()` waits up to 10s for the first binary frame to be `NodeRegister`. Returns `(node_id, role, registration, ack_request_id)` — **without sending the ack**.
4. **Register-before-ack** — `handle_ws_connection` calls `ws_registry.register(session)` and optionally `node_registry.register_node()` **before** sending `NodeRegisterAck`. This ensures state is consistent when the client acts on the ack.
5. **Message loop** — `dispatch_frame()` routes each subsequent frame to `handle_tell`, `handle_ask`, or the heartbeat handler.

### Session Cutoff

A session ends with the token that opened it. With authentication on, the upgrade handler fixes an absolute deadline from the token's `exp` (an instant on the node clock, so handshake time does not delay it). The session loop races every frame handler and every revocation lookup against that deadline, so a handler blocked on a full channel or a hung database cannot keep the session open past `exp`. At the deadline the node sends a close frame with code 1008 and reason `token expired`. A token with a `jti` (an API token) is rechecked against the revocation list every 60 seconds; a revoked token ends the session with code 1008 and reason `token revoked`. Every ending is counted in `plexspaces_ws_sessions_closed_total{reason}`. Clients reconnect with a fresh token on 1008. Protocol detail: [WebSocket Transport: Session cutoff](websocket.md#session-cutoff); rationale, rejected alternatives and cost: [Security](security.md#websocket-upgrade-ws).

### Pending Ask Correlation

`PendingAsks` (`crates/node/src/ws_transport_client.rs`) holds an `RwLock<HashMap<String, (node_id, oneshot::Sender<AskReplyResponse>)>>`:

- Entry inserted **before** the `WsFrame` is sent (prevents a race where the response arrives before the sender is registered).
- The WS receive loop calls `pending_asks.resolve(request_id, response)` when an `AskReplyResponse` frame arrives.
- On timeout, `pending_asks.remove(request_id)` cleans up.
- On disconnect, `pending_asks.cancel_for_node(node_id, error)` cancels only the asks for the disconnecting session.

### Thin Node and SWIM

When a thin node registers:
- the node assigns the id `thin:{tenant}:{client id}` and the address `ws://{id}`; neither is the client's choice ([Security](security.md#thin-node-registration))
- `NodeRegistry::register_node()` is called with `NodeRoleThin`, by a context that owns that id
- SWIM metadata `node_type = "thin"` is mirrored into `SwimMember.metadata`
- `select_indirect_targets()` in `swim.rs` filters out members with `node_type = "thin"` (they have no inbound gRPC to relay pings through)
- the client id is validated (`validate_node_client_id`), the id is claimed atomically (`WsRegistry::try_register`), and one task per session registers and later unregisters the node in order; delivery to the session is refused for another tenant (`WsActorTransportClient`); the stale-heartbeat scan skips `ws://` rows ([Security](security.md#thin-node-registration))
- the canonical node address key (`canonical_node_address_key`) strips any `scheme://`, so `ws://thin:a:c1` and `ws://thin:a:c2` are different keys

### Node Resource Hints

`PingResponse` carries a `NodeResourceHints` embedded message (field 9) populated in real-time by the server:

```protobuf
message NodeResourceHints {
  float  cpu_percent         = 1;  // 0–100; 0 = unavailable
  uint64 memory_available_mb = 2;  // MiB available
  uint32 available_cores     = 3;  // hardware_concurrency
}
```

`NodeServiceImpl::ping()` populates this via `sysinfo` (CPU + memory) and `std::thread::available_parallelism`. Thin nodes that want to advertise their own capabilities at connect time set `NodeRegistration.resource_hints` (field 11). The schema is shared between both messages so resource fields stay in sync.

### TypeScript WsThinClient

`sdks/typescript/src/ws_thin_client.ts` provides a zero-dependency browser/Node.js thin-node client. All `WsFrame` encoding is hand-rolled in `sdks/typescript/src/wire/ws-frame-wire.ts` using `proto-wire-common.ts` primitives — no protobufjs, no grpc-web.

Key implementation details:
- **ULID generator**: inline, `crypto.getRandomValues`, Crockford base32 — 10-byte random bit-packed into 16 × 5-bit groups (80 bits → 26 chars)
- **Auto-heartbeat**: 25-second interval keeps session alive
- **Ask correlation**: `pendingAsks: Map<request_id, {resolve, reject}>` populated before frame is sent
- **Nested sub-message decode**: `parsePingResponse` decodes `NodeResourceHints` as length-delimited field 9, then reads fields 1/2/3 from the nested bytes

### Integration Tests

`crates/node/tests/suite/ws_integration_tests.rs` covers:
- Auth-disabled upgrade
- Registration handshake with `request_id` echo assertion
- Server-assigned ULID when client sends empty `node_id`
- `WsRegistry` accessible via `ServiceLocator` immediately after ack
- `list_thin_nodes()`, `is_connected()`, `session_count()`
- Disconnect detection via poll loop (no fixed sleep)
- Heartbeat → HeartbeatAck with `request_id` echoed
- Multiple concurrent sessions
- Duplicate node_id rejection (WsError code 9)
- Ask round-trip over WS (non-existent actor → AskResponse success=false, not raw WsError)

See [WebSocket Transport](websocket.md) for the full protocol reference.

## Performance Internals

### Mailbox: Sender/Receiver Split

`Mailbox::new()` returns `(Mailbox, MailboxReceiver)`. The split removes the two `tokio::sync::Mutex` acquisitions that were previously needed per dequeue (Receiver isn't Sync, so Mutex was used as a type-system workaround).

```rust
// Split on construction (config, mailbox id, tenant, namespace, idempotency store, injected channel)
let (mailbox, mut receiver) = Mailbox::new(
    config,
    "actor-1".to_string(),
    "tenant-1".to_string(),
    "default".to_string(),
    None, // node-wide IdempotencyStore (None: no deduplication)
    None, // injected durable Channel (None: in-memory, or one created from config)
).await?;
// receiver is !Clone, !Sync — owned by the actor task, no locking needed
let message = receiver.dequeue().await;
```

`MailboxBuilder::new().with_scope("tenant-1", "default").with_sqlite(path).build(id)` is the fluent form.

The actor loop uses a single flat `tokio::select! { biased; ctrl.recv() | data.recv() }` — no nested select state machines.

**Durable path**: `enqueue` stages the message; a writer task persists it with `Channel::send` (retrying transient failures with bounded backoff) and wakes a pump task, which claims it with `Channel::try_receive` and feeds the actor through a bounded lane. The pump waits on a wake-up (writer persisted, `nack_message` requeued) and otherwise re-reads on a jittered idle timer that backs off to half the visibility timeout, so idle durable actors cost a few reads a minute. A channel lent to the mailbox (the repository's per-actor channel) is not closed on `graceful_shutdown`; the next incarnation reuses it. Idempotency keys are stored per mailbox (`idempotency_store_key(mailbox_id, key)`). See [Durability](durability.md) and the [channel crate README](../crates/channel/README.md#mailbox-feature-mailbox).

### Actor Loop: Cooperative Scheduling

Each actor maintains a `msg_budget: u32` counter. After processing 32 consecutive messages, it calls `tokio::task::yield_now()` to give other tasks on the same worker thread a turn. This mirrors Erlang's reduction counting and prevents burst-heavy actors from monopolizing a thread.

```
loop {
    select! { biased; shutdown | ctrl | data }
    msg_budget += 1;
    if msg_budget >= 32 { yield_now().await; msg_budget = 0; }
}
```

### Metric Handle Caching (`ActorHotMetrics`)

Per-message `metrics::counter!()` macros do a string-hash DashMap lookup (~50–100 ns each). `ActorHotMetrics` pre-creates `Counter`/`Histogram` handles keyed by `message_type` in a `HashMap` local to the actor task:

- First message of a given type: DashMap insert + cache in HashMap
- Subsequent messages: `HashMap::get` (~5 ns), `counter.increment(1)` 

### WebSocket Frame Encoding at Enqueue

Previously the WS writer task serialized protobuf encoding for all outbound frames serially. Now callers encode before sending:

```rust
// Enqueue side (caller thread): parallelize encoding across worker threads
tx.send(frame.encode_to_vec()).await?;

// Writer task: no encoding work, just forward bytes
while let Some(bytes) = rx.recv().await {
    ws_sender.send(Message::Binary(bytes.into())).await?;
}
```

### TracingControl: Runtime Per-Actor Tracing Toggle

All actor tracing is **off by default** (`Dispatch::none()` — zero overhead, no closed-span panics). The `TracingControlServiceImpl` implements both:

1. **`TracingGate` trait** (`crates/actor`) — `is_enabled(actor_type, actor_id) -> bool`; two DashMap reads (~10 ns)
2. **`TracingControlService` gRPC trait** — `EnableTracing`, `DisableTracing`, `GetTracingStatus`

State precedence: actor-id override > actor-type override > global switch.

At actor spawn, the task samples `TracingGate::is_enabled()` once and installs either:
- `Dispatch::none()` — tracing off, zero overhead
- `tracing::dispatcher::get_default(|d| d.clone())` — tracing on, clean root span (no closed-parent-span panic)

**Limitation**: the dispatcher is chosen at spawn time. Enabling tracing for a running actor requires restarting it.

### Atomic Stats (No Mutex)

`RedisOperationStats` and `SqlOperationStats` use `AtomicU64` with `Ordering::Relaxed` for all counters, replacing `Arc<Mutex<Stats>>`. `record_operation` is now a single `fetch_add` with no lock acquisition.

## See Also

- [Architecture](architecture.md): High-level overview
- [WebSocket Transport](websocket.md): Protocol reference, client examples
- [Getting Started](getting-started.md): Quick start guide
- [Use Cases](use-cases.md): Real-world applications
- [API Reference](https://docs.rs/plexspaces/): Full API documentation
