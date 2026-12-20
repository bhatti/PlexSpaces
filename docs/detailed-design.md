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
    id: ActorId,
    tenant_id: String,      // Owner tenant that visibility checks compare callers against
    namespace: String,      // Source of truth for namespace (from app/actor)
    inner: ActorRefInner,   // Where the actor lives and how sends reach it
    // ... registration metadata shared by clones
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
- `ask_01HXYZ...//temporary_sender::default@node-1` (temporary sender actor)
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
- **Tenant-id**: The ActorRef stores the owner tenant of the actor (for visibility checks); the caller's tenant is never stored and comes from auth (the verified JWT) at request time.
- **Namespace**: Stored in ActorRef. Source of truth is application (if deployed) or actor creation.

**Deployed-code namespace grant** (`ApplicationSpec.allowed_namespaces`):
- **Grant**: an application's guest code reaches its own namespace plus the explicit names in `allowed_namespaces` (never `*`, never another tenant). The one typed value `plexspaces_common::AppGrant { allowed_service_links, allowed_namespaces }` carries it from the spec (`WasmApplication::grant()`) through `WasmConfig`, `WasmInstance::new`, `HostFunctions::with_grant` and `ActorServiceMessageSender::new`; it is defined once in `plexspaces-common`, the lowest crate that `plexspaces-wasm-runtime` and `plexspaces-application` share.
- **Context**: `RequestContextExt::deployed_code(tenant, namespace, extras)` builds the context of every guest-code host (`auth_enabled` always true, not admin, not internal), so `authorize_namespace`, `derive_in_namespace`, spawn and process groups follow from it without a special case.
- **Enforcement on the sender side** (`ActorRegistry::tell`, `ask_with_sender`, `ActorRef` sends, link/unlink/monitor/demonitor operands): checked before the lookup and before the remote hop, so the typed `ActorRegistryError::NamespaceNotAllowed` (PERMISSION_DENIED, one fixed message) is identical for an existing and a missing target and a foreign node never sees the attempt. A claimed `sender_id` outside the grant is refused at the origin, which is what keeps the unrestricted `send_reply` from being steered into a foreign namespace.
- **Who sets it**: `allowed_namespaces` is a key of `app-config.toml` and of a release-YAML `applications:` entry (one parser, `wasm_apps_loader`; explicit names only, validated with `plexspaces_common::validate_explicit_namespaces`). An API deploy must be covered by the deployer's own grant per extra (`authorize_extra_namespaces`, `PERMISSION_DENIED` otherwise); an operator-owned spec may name any namespace of its tenant. Extras apply to sends and spawns; links and monitors stay in the own namespace. The deploy origin is typed (`DeployOrigin::{Api(ctx), Operator(ctx)}`): the `DeployApplication` RPC requires the auth-layer marker (`UNAUTHENTICATED` without it) and the apps-directory loader calls `register_wasm_deployment(tenant, request)`.
- **Rejected alternatives**: a positional `allowed_namespaces` argument beside `allowed_service_links` (a swapped pair of collections compiles); a per-registry global rule (it cannot tell guest code from the node's own sends); a proto error code (a Rust variant like `VisibilityDenied` and `LinkMonitorDenied`). See [Security](security.md#namespaces-confine-api-callers-and-deployed-code).

### Message Passing

#### Tell (Fire-and-Forget)

```rust
actor_ref.tell(&ctx, message).await?;
```

#### Ask (Request-Reply)

```rust
let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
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
- **`ActorRegistry::ask(ctx, actor_id, message, timeout)`**: Request-reply; the reply returns through a oneshot channel keyed by a fresh correlation id in `PendingAsks` (a temporary sender id is stamped as `sender_id`, no actor is created)
- **`ActorRegistry::ask_with_sender(ctx, actor_id, message, timeout, correlation_id)`**: Ask with a caller-supplied correlation id for fanout (`TooManyAsksInFlight` when the tenant's pending-ask cap is reached; `InvalidOperation` when the id is already in flight, so the first ask keeps its reply instead of being replaced and told the actor stopped)
- **`ActorRegistry::tell_reliable(ctx, actor_id, message, outbox_channel)`**: Store-and-forward tell — tries direct delivery first, falls back to an outbox channel on failure. Returns `Ok(true)` for direct delivery, `Ok(false)` for outbox fallback. SDK wrapper: `plexspaces_sdk::tell_reliable()`

**Design Principles**:

1. **Single Authority**: All routing goes through `ActorRegistry`
2. **RequestContext First**: All functions take `&RequestContext` for tenant/namespace isolation
3. **Locality via ActorId**: `is_on_node()` compares node_id; registry lookup handles aliased local actors
4. **No Cyclic Dependencies**: ActorRegistry doesn't depend on ActorRef

**Parallel Operations**:

`ask_with_sender()` enables shard-group fanout with one correlation id per ask:

```rust
// Send all asks asynchronously, each with its own correlation id
let futures: Vec<_> = shard_ids.iter().map(|shard_id| {
    let correlation_id = Ulid::new().to_string();
    registry.ask_with_sender(ctx, shard_id, message.clone(), timeout, correlation_id)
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
- **Local calls** (`ask`): The pending ask (`PendingAsks` oneshot) resolves with the error reply message (callers check `message_type == "error_reply"`)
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

All parameters are optional; a bare `@fsm_actor` is valid.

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
| **BlobStorageFacet** | `blob_storage` | Integration | `crates/facet/src/capabilities/blob_storage.rs` |
| **SecretsFacet** | `secrets` | Integration | `crates/facet/src/capabilities/secrets.rs` |
| **TransactionFacet** | `transaction` | Integration | `crates/facet/src/capabilities/transaction.rs` |
| **StreamingFacet** | `streaming` | Integration | `crates/facet/src/capabilities/streaming.rs` |
| **StatelessWorkerFacet** | `stateless_worker` | Integration | `crates/facet/src/capabilities/stateless_worker.rs` |
| **LockFacet** | `locks` | Coordination | `crates/facet/src/capabilities/locks.rs` |
| **RegistryFacet** | `registry` | Discovery | `crates/facet/src/capabilities/registry.rs` |
| **ProcessGroupFacet** | `process_group` | Coordination | `crates/facet/src/capabilities/process_groups.rs` |
| **LoggingFacet** | `logging` | Observability | `crates/facet/src/logging_facet.rs` |
| **MetricsFacet** | `metrics` | Observability | `crates/facet/src/metrics_facet.rs` |
| **SchemaValidationFacet** | `schema_validation` | Safety | `crates/journaling/src/schema_validation_facet.rs` |
| **ExecutionTraceFacet** | `execution_trace` | Observability | `crates/journaling/src/execution_trace_facet.rs` |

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

**Storage Facets** - Data access:
- `KeyValueFacet`: Key-value store operations

**Coordination Facets** - Distributed coordination:
- `LockFacet`: Distributed locking
- `ProcessGroupFacet`: Actor group membership
- `RegistryFacet`: Actor discovery and registration

**Integration Facets** - External systems:
- `HttpClientFacet`: tenant-scoped outbound HTTP through the node's service links

**Safety Facets** - Method-level input validation:
- `SchemaValidationFacet`: Full JSON Schema draft-7 validation (via `jsonschema` crate) of handler input at priority 95. Schemas are method-keyed (`method_name → JSON Schema`), not tool_call-field-keyed. Invalid inputs are short-circuited before the actor sees them and before `DurabilityFacet` journals them. Supports `strict` (reject), `warn` (log + pass), and `permissive` modes; an unknown `validation_mode` is a configuration error. Schemas come only from the facet config and are compiled at construction time, so invalid schema JSON is detected at deploy time, not runtime. A rejection logs only the method and the violation count at `warn`; the violation text, which can quote the input, goes to the caller and to gated `debug` logs.

**Execution Trace Facets** - Ordered lifecycle capture:
- `ExecutionTraceFacet`: Records a `TraceStep` for every `before_method` / `after_method` pair at priority 85. An actor handles one message at a time, so the facet keeps a single pending slot that `after_method` pairs with the same method. Captures wall-clock duration, caller-supplied semantic labels via the `x-trace-label` header, and step metadata via `x-trace-*` headers. The headers come from the caller, so a step keeps at most 16 entries (the first by sorted key, so the kept set is stable) and the label, each key and each value are cut to 256 bytes on a character boundary; fixed bounds, not config, since there is no setting to get wrong. Payloads are off by default (`include_payloads = false`); when enabled each input/output is cut to `max_payload_bytes` (default 4096). On actor termination it exports the complete `ExecutionTrace` through `KvTraceExporter`: `trace:{id}` is written with a TTL (7 days) and `trace_index:{actor_id}` keeps the newest 1000 ids, updated with compare-and-swap. `TraceStep` and `ExecutionTrace` are the proto messages (`plexspaces.v1`, serde generated by the prost plugin so the stored JSON keeps the proto field names; the defaulted fields may be absent when reading); the derived values are the free functions `step_duration_ms`, `trace_duration_ms`, `success_count` and `error_count` of `plexspaces_journaling`. ExitReason maps to the outcome string ("completed"/"error"/"killed"). In-memory state is bounded by `max_steps` and `max_retained_traces`. `ExecutionTraceFacetFactory::new(kv_store)` requires the node's `KeyValueStore`. The actor runtime does not call `Facet::on_error` today, so failed handler calls are not recorded as steps; the facet records them once the runtime reports errors.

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

The enum names the built-in facet types; the facets with a registered implementation are the ones in the inventory above (no facet implements `MOBILITY`; its design is in [Mobility](#mobility-design-not-implemented)).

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
- `DurableActor = Actor + DurabilityFacet`

### Facet Priority System

Facets execute in priority order (higher = runs first):

- **900**: logging, **800**: metrics (run first, capture everything)
- **100**: virtual actor, **90**: durability, **50**: timer, **30**: capability facets (locks, key-value, ...)
- Custom facets choose their own priority; the defaults above are the constants in the facet registry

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

**A message the loop never answers fails its ask at once.** When a stop cancels a handler after the grace period, or the stop backstop aborts a loop whose handler never yields, the message in flight is released from the mailbox count (`InFlight` guard; without it a durable mailbox flush waits out its whole 30 s drain for a message that will never finish) and the ask waiting on it is failed with `ActorRegistryError::ActorStopped` (gRPC `UNAVAILABLE`, `ActorRefError::ActorTerminated`) instead of the asker's own timeout; the failure is tenant-scoped like a reply (a message that names another tenant's correlation id cannot fail that tenant's ask), and a closed channel after the ask's own deadline (the expiry sweep can run first when dispatch was slow) is reported as `Timeout`, not as a stopped actor. A normally processed message keeps its ask for the reply to resolve. A durable mailbox still redelivers the unacknowledged message after its visibility timeout. Rejected: leaving the asker to time out (up to the 30 s ask timeout per stuck stop) and a nack from a spawned task in `Drop` (a detached task at shutdown that can outlive its runtime). When the stop backstop aborts a loop whose handler never yields, the messages queued behind it are not enumerated and their asks end at their own timeout; messages queued behind a handler cancelled at the grace period fail at once through `drop_undelivered`.

**An actor whose every handle is dropped without a stop still terminates properly.** The loop's shutdown channel closing runs the same teardown as a stop (terminate hook, facet detach, `Terminated` state, exit reason for the links) with the metric reason `owner_dropped`, instead of leaving the actor `Active` and registered with no loop. Linked actors hear `ExitReason::Error("owner dropped")`, not a clean shutdown, because nobody asked the actor to stop (a supervisor applies its restart rules). The mailbox closes to new messages first; what is still queued in an in-memory mailbox is dropped and counted, and the asks waiting on those messages fail at once with `ActorStopped`.

**Eviction and passivation drain the victim first.** Both stop the actor through the same graceful stop, which closes its mailbox to new messages, lets it handle the message in flight and everything already queued (up to `MESSAGE_DRAIN_TIMEOUT`, 5 s), and only then terminates it. Rationale: if the message loop's shutdown arm won over queued messages, asks queued behind an eviction would be dropped and fail at their own timeout although the actor is healthy; a pool at its cap evicts continuously under load, so that would be a steady source of timeouts. Draining bounded by a deadline (as in Go's `http.Server.Shutdown` or a Kubernetes termination grace period) keeps the eviction latency bounded. Mail that was queued before the stop is handled in order, up to the deadline. Mail that arrives *during* the drain is refused with the message handed back (`MailboxError::Closed`, proto `MAILBOX_ERROR_CLOSED` / `ActorRefError::ActorStopping`); `ActorRegistry` dispatch does not wait for the old incarnation (the sender may be the draining handler itself): the message joins the instance's bounded FIFO successor queue (`plexspaces_actor_deferred_to_successor_total`), and one task per instance delivers it to a new incarnation, activated through the usual single-flight activation, once the old teardown is done. A full queue fails the send, and undeliverable or abandoned mail is dropped and counted (`reason` `successor_queue_full`, `successor_delivery_failed`, `successor_abandoned` on `plexspaces_actor_messages_failed_total`). In-memory mail is not guaranteed across a stop: at the deadline the actor terminates anyway, and the messages still queued in an in-memory mailbox are dropped, logged and counted in `plexspaces_actor_drain_dropped_total{tenant_id,namespace}`; a handler still running then is cancelled after a further grace period and its message is nacked (a durable mailbox redelivers it to the next incarnation; an in-memory one cannot, so it is counted as dropped too). The teardown runs in a task of its own, so a caller that times out does not cut it short, and a second stop of an actor already being torn down joins the running teardown. Idle passivation stops at most 16 idle instances at a time, pre-filters by the access stamp, and releases its activation guard before the stop (a delivery between the idleness check and the stop is harmless: the stop drains it). Crashes, EXIT-signal terminations and `BrutalKill` do not drain. During node shutdown the same drain runs inside the application's share of the grace period; the 5 s per actor never extends the node's bound ([Application shutdown](#application-shutdown)).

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
- An application's name, namespace, registry key and behavior-class owner are its authorized `application_id`; `DeployApplicationRequest` has no `name` (the HTTP route ignores a `name` form field). See [security.md](security.md#wasm-guests-scope-sender-and-outbound-http)
- The `BehaviorRegistry` is keyed by (tenant, namespace, class) and is looked up with the spawn scope (`ActorFactoryImpl::spawn_scope`), so reactivation rebuilds the application's own module. `register(scope, owner, class, constructor)` refuses a second owner of a key (`AlreadyRegistered`); the same owner replaces its entry; `unregister_owner` runs at undeploy. The constructor receives the spawn scope, so the instance's tenant and namespace come from the spawn. Rejected alternative: a node-wide duplicate-class refusal, which leaves another application's class spawnable by name. See [security.md](security.md#wasm-guests-scope-sender-and-outbound-http)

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
- Durable side effects: a completed `ctx.run` step is returned from the journal on replay (the message in flight at a crash is delivered at least once)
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

**Tenant scope**: every lock is keyed by `(tenant_id, namespace, lock_key)` in every backend. A context without a tenant is refused by every operation with the typed `LockError::TenantRequired` before it reaches the backend (the system scope, an admin context without a tenant used by node processes, is the one exception and keeps its own lock space), where an empty tenant would share one lock space with every caller that forgot to set it. The key-value store does the same with `KeyValueStoreError::TenantRequired` (proto code `KEY_VALUE_STORE_ERROR_TENANT_REQUIRED`, gRPC `UNAUTHENTICATED` like the service's own tenant check). Rejected: reporting it as a storage error (the caller cannot tell a missing tenant from a failing backend).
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

let reply = actor_ref.ask(&ctx, msg.to_proto(), Duration::from_secs(5)).await?;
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
type = "process_group"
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

let reply = actor_ref.ask(&ctx, msg.to_proto(), Duration::from_secs(5)).await?;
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

let reply = actor_ref.ask(&ctx, msg.to_proto(), Duration::from_secs(5)).await?;
// RegistryFacet handled the operation
```

#### HttpClientFacet

`HttpClientFacet` (`crates/facet/src/capabilities/http_client.rs`, facet type `http_client`, default priority 20) gives a native actor the outbound HTTP a WASM guest gets from `host-http.http-fetch`: `facet.request(link, OutboundHttpRequest)` goes to a configured service link through the node's `OutboundHttpClient` (retries, circuit breaker, fail-closed credentials, size cap), never to an arbitrary URL. Attaching needs the actor's tenant (like every capability facet); before each request the facet checks `link_allows_tenant` for that tenant, so a link restricted to other tenants fails with `HttpClientFacetError::LinkNotAllowed` without reaching the client, and client failures return as `HttpClientFacetError::Client(OutboundHttpClientError)`.

**Decisions.** (1) `OutboundHttpClient` and its request/response/error types live in `plexspaces-common` (re-exported by `plexspaces-service-traits`): the facet crate cannot depend on service-traits, which depends on it. Rejected: moving the facet into the actor crate (it would leave `plexspaces_facet::capabilities`) and a second narrow trait (duplicate abstraction). (2) Service links change at runtime and each change replaces the node's client (or removes it), so the factory is given `LocatorOutboundHttpClient`, an implementation of the same trait that looks up the locator's current client on every call; with no client every link is unknown (`UnknownLink`) and no tenant may use it. Rejected: a fixed client (stale after a link change) and a new client-source trait. (3) `link_allows_tenant` is async for that reason. (4) A roadmap facet type with no factory (`mobility`) fails with `FacetError::NotImplemented`, a typo with `NotFound`.

#### BlobStorageFacet

`BlobStorageFacet` (`crates/facet/src/capabilities/blob_storage.rs`, facet type `blob_storage`, default priority 20) gives a native actor the whole-object blob access a WASM guest gets from `host-blob`: `put(name, data, content_type)`, `get`, `metadata`, `delete` and `list(prefix, limit)` in the actor's own tenant and namespace through the node's blob service. Attaching needs the actor's tenant; a call before attach or after detach is `BlobStorageFacetError::NotAttached`; `Service(BlobServiceError)` carries the blob service's typed failure (`is_not_found()`).

Config (`{}` is valid; an unknown key is refused, so a typo cannot drop the prefix or the cap): `key_prefix` (prepended to every name and hidden in returned metadata; it must end in `/`, or `app1` would also cover `app10/..`) and `max_object_bytes` (default 16 MiB). The prefix is a naming partition inside the actor's tenant and namespace, not an access boundary: other actors of that scope, and WASM guests, can read the same names. An empty object name is refused, a stored size that is negative is an error (never read), and `list` returns one page of at most 1000 names (paging comes with the streaming facet). Backend failures reach WASM guests and actors as `Internal error` (the detail is logged once, server side); client-caused errors keep their text.

**Decisions.** (1) A thin layer over the node's `BlobServiceTrait`: one storage path and one tenant check; config only narrows. Rejected: a store handle per facet (bypasses tenant scoping and limits). (2) Objects move whole and are capped; `put` refuses an oversized object before storing, `get` checks the stored size before reading, so one actor cannot hold unbounded memory. Streaming is left to the streaming facet, which defines the stream contract once. (3) `BlobServiceTrait`, `BlobServiceError` (the proto `BlobErrorCode` plus a caller-safe message), `UploadBlobParams` and `ListFilters` live in `plexspaces-common` (`blob.rs`; `plexspaces-service-traits` and `plexspaces-blob` re-export them): the facet crate cannot depend on service-traits. The trait mirrors the blob service's own API (by id and by name, filtered list, presigned URL), so the WASM host calls, the dashboard, the gRPC server and this facet share one typed contract and nothing downcasts to the concrete service; `open_blob` (the streaming reader) stays on `BlobService`. Rejected: keeping `Box<dyn Error>` (callers could not tell not-found from unavailable) and a second narrow trait. (4) The blob service is registered after the facet factories at node start, so `BlobStorageFacetFactory` looks it up per created facet; a node without blob storage answers `FacetError::ConfigurationError`.

#### SecretsFacet

`SecretsFacet` (`crates/facet/src/capabilities/secrets.rs`, facet type `secrets`, default priority 20) gives a native actor `get(name) -> Secret` for the secrets the operator granted its tenant under `runtime.secrets`. There is no list and no write. The facet takes no settings of its own (any key but the ones the container adds is refused); attaching needs the actor's tenant. `NotFound` means a missing or an ungranted name, indistinguishable; `Unavailable` a provider that could not be read (the cause is logged) or a call outside attach; `Invalid` a malformed name.

**Decisions.** (1) `SecretsProvider`, `Secret` and `SecretsError` live in `plexspaces-common` (`secrets.rs`; the facet crate cannot depend on service-traits). The node registers one provider through `ServiceLocator::register_secrets_provider`, always as `AllowListSecretsProvider` over the configured one, so no caller can bypass the grants. (2) `Secret` hides its bytes (`Debug` prints `Secret(***)`) and wipes them on drop (`zeroize`). (3) Two providers: environment (`<prefix><TENANT>__<NAME>`, snapshotted at startup: no process-global reads at call time; startup refuses two grants that map to one variable, such as `a-b` and `a_b`) and a mounted directory (`<path>/<tenant>/<name>`, read on every call so a rotated file is seen at once; a path is resolved and must stay inside the tenant's directory, so a Kubernetes volume's `name -> ..data/name` links work and a link that leaves it is `NotFound`; at most 1 MiB). Rejected: refusing every symlink (it breaks the Kubernetes volume layout) and a Vault client now (a provider can be added behind the same trait). (4) The provider is looked up when a facet is created, like the blob service; a node without `runtime.secrets` answers `FacetError::ConfigurationError`. (5) Secret names are 1..128 characters of `[A-Za-z0-9._-]` not starting with `.`.

#### TransactionFacet

`TransactionFacet` (`crates/facet/src/capabilities/transaction.rs`, facet type `transaction`, default priority 30) gives an actor optimistic multi-key transactions over the node's key-value store, in its own tenant and namespace: `begin()` returns a `Transaction` with `get`, `put`, `delete` (both read the key first, so an overwrite of a key another commit changed is a conflict, not last-writer-wins) and `commit`. Reads are remembered, writes are buffered (a transaction reads its own writes), and `commit` applies them only if nothing it read or wrote changed, else `TransactionError::Conflict(key)` and nothing is applied. Config (`{}` is valid, unknown keys refused): `key_prefix` (ends in `/`), `max_keys` (128), `max_value_bytes` (1 MiB), `max_key_bytes` (512).

**Guarantee.** Atomic and isolated against concurrent writers that use this facet: of two commits that read what the other writes, at least one aborts (no write skew), and a commit never rests on another commit's write that is later rolled back. NOT atomic against a crash in the middle of `commit`: the store has per-key compare-and-set but no multi-key atomic write, so a node that dies between two key writes leaves a partial result, and a rollback that itself fails is reported as `RollbackFailed(keys)`. Work that must survive that belongs in a workflow with compensation (saga).

**Decisions.** (1) The facet owns its keyspace `<key_prefix>txn/<key>` and stores each value in an envelope: a tag byte (present or tombstone), a 16-byte per-commit ULID token, then the value. Compare-and-set can write but not delete, hence the tombstone (absent and tombstone read the same, so a delete is not a spurious conflict); the token makes each commit's bytes unique so a rollback only undoes its own write, never an equal value another commit wrote since. Bytes that are not an envelope are a store error, never "absent". (2) Commit is write-then-validate (the standard optimistic order): written keys are compare-and-set in sorted order against the value read, then the keys that were only read are re-checked, and any failure restores what was written (a key someone else has written since is left alone). (3) Rejected: two-phase commit across actors (needs a durable coordinator and recovery, no use case yet) and a new multi-key atomic method on `KeyValueStore` (every backend and the conformance suite would change); either can replace the commit step later without changing this API. Tombstones are tiny and are replaced by the next write; no sweep exists yet. (4) The store is looked up when a facet is created (`get_keyvalue_store`); a node without one answers `FacetError::ConfigurationError`.

#### StreamingFacet

`StreamingFacet` (`crates/facet/src/capabilities/streaming.rs`, facet type `streaming`, default priority 25) gives an actor tenant-scoped topics and queues through the node's `ChannelService`: `publish(topic, bytes)`, `subscribe(topic)` (a stream of `StreamMessage {id, payload}`), `send(queue, bytes)` and `receive(queue, timeout)` (`None` waits, `Some(ZERO)` polls). Config (`{}` is valid, unknown keys refused): `name_prefix` (ends in `/`, a naming partition and not an access boundary) and `max_payload_bytes` (256 KiB).

**Decisions.** (1) A thin layer over `ChannelService`, the node's one messaging path (queues, capacity limits, providers, tenant scoping). Rejected: a stream type owned by the facet (a second set of delivery semantics). (2) Delivery is exactly what the service promises: a queue message is consumed when `receive` returns it (at-most-once), a topic is fan-out, and a subscriber that falls too far behind has its stream ended. Acknowledgement and redelivery need a trait extension (`Channel` has `ack`/`nack`, the service does not expose them) and are not offered. (3) `ChannelService`, `MessageStream` and `ChannelServiceError { code: ChannelErrorCode, message }` moved to `plexspaces-common` (`channel_service.rs`; `plexspaces-service-traits` re-exports them): the facet crate cannot depend on service-traits. The old `Box<dyn Error>` plus `downcast_ref` recovery is gone; proto `ChannelErrorCode` gained `PAYLOAD_TOO_LARGE` and `INTERNAL` (a backend failure is logged where it happens and reaches the caller as "Internal error"). (4) The service keeps queues and topics in one name registry, so the facet names them `<prefix>q/<name>` and `<prefix>t/<name>` and refuses `/` inside a name, which makes the mapping one to one. A subscription stream keeps its channel open until it is dropped, even after the actor detaches, and counts against the scope's channel quota. (5) The service is looked up when a facet is created; without one: `FacetError::ConfigurationError`. Large objects stay with the blob facet.

#### StatelessWorkerFacet

`StatelessWorkerFacet` (`crates/facet/src/capabilities/stateless_worker.rs`, facet type `stateless_worker`, default priority 25) lets an actor use the node's elastic pools (N interchangeable, state-free workers per tenant and namespace). `with_worker(pool, task)` checks a worker out, runs `task(ActorHandle)` and checks the worker in: healthy when the task returned `Ok`, unhealthy (so the pool replaces it) when it failed, and on every path. `checkout`/`checkin` are the manual form. Config (`{}` is valid, unknown keys refused): `pool_prefix` (ends in `/`) and `checkout_timeout_ms` (default 5000, 1..=60000).

**Decisions.** (1) A thin client of `ElasticPoolService`: the pool owns sizing, quotas, the circuit breaker and tenant scoping; the facet pairs every checkout with a checkin. Rejected: transparent routing of one actor id over a pool (needs registry and `ActorRef` routing changes, and `before_method` cannot replace the result today) and pool logic in the facet. (2) The facet returns the worker's `ActorHandle`; a facet has no messaging service, so the actor sends with its own context (`ctx.ask(worker.actor_id, ..)`). (3) `ElasticPoolService` and `PoolServiceError` moved to `plexspaces-common` (`elastic_pool.rs`; `plexspaces-service-traits::elastic_pool` re-exports them) because the facet crate cannot depend on service-traits. (4) The pool service is looked up when a facet is created; without one: `FacetError::ConfigurationError`.

#### KeyValueFacet

Key-value store access (wasmCloud-inspired):

**Configuration** (`KeyValueConfig`; every key has a default, so `{}` is valid, and unknown keys are ignored):
- `store_type`: only `memory` (default) is built in; any other value is `FacetError::InvalidConfig`. Use `KeyValueFacet::with_store` for another `KeyValueStore`
- `connection_string`: optional
- `default_ttl`: optional default TTL
- `enable_cache` (default `true`) and `cache_size` (default 1000)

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

Node-level export and the gRPC `MetricsService` share the unified pipeline in [Metrics and Prometheus export](metrics.md) (`metrics` crate + `metrics-exporter-prometheus`).

`MetricsFacet` (`crates/facet/src/metrics_facet.rs`, SDK name `metrics`, default priority 800) takes no configuration. It increments `plexspaces_facet_metrics_calls_total` after each handled method and `plexspaces_facet_metrics_errors_total` on each handler error, and never alters a call.

**Use Cases**: Monitoring, alerting, capacity planning

#### LoggingFacet

`LoggingFacet` (`crates/facet/src/logging_facet.rs`, SDK name `logging`, default priority 900) logs each method call and return at `tracing` debug level. Its only configuration key is `level` (string, default `INFO`), recorded as a field of the log event. It logs the argument and result sizes, never their content.

**Use Cases**: Debugging, call tracing

There is no tracing, authentication or authorization facet: request authentication and namespace authorization are enforced by the gRPC and HTTP layers (see [Security](security.md)), and execution traces by `ExecutionTraceFacet`.

### Event Facets

#### EventEmitterFacet

Event-driven communication:

`EventEmitterFacet` (`crates/facet/src/event_emitter.rs`, SDK name `event_emitter`) keeps a list of `EventSubscriber`s and event filters. `EventEmitterFacet::new(config, priority)` builds it; `add_subscriber` and `remove_subscriber` manage the subscribers.

**Use Cases**: Event-driven architectures, reactive systems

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
let facet_types: Vec<String> = actor.list_facets().await; // the attached facet types
```

### Custom Facets

Users can create custom facets for domain-specific capabilities by implementing the `Facet` trait (`crates/facet/src/facet.rs`). The required methods are `facet_type`, `as_any`, `as_any_mut`, `on_attach(actor_id, config)`, `on_detach(actor_id)`, `get_config` and `get_priority`; `before_method`, `after_method`, `on_error`, `get_state`/`set_state` and the exit/down/init/terminate hooks have defaults:

```rust
#[async_trait]
impl Facet for FraudDetectionFacet {
    fn facet_type(&self) -> &str { "fraud_detection" }
    // as_any, as_any_mut, on_attach, on_detach, get_config, get_priority ...

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        // Score the call before the actor sees it; return an InterceptResult to continue
        // or short-circuit.
        Ok(InterceptResult::Continue)
    }
}
```

#### InterceptResult variants

`before_method` and `after_method` answer with an `InterceptResult`:

| Variant | Meaning |
|---------|---------|
| `Continue` | Pass on to the next facet or the actor |
| `ReplaceArgs(bytes)` | Replace the payload for later facets and the handler (`before_method` only) |
| `ReplaceResult(bytes)` | Replace the reply bytes (`after_method` only) |
| `ShortCircuit(bytes)` | Stop and answer the sender with these bytes as a normal reply, for facets that legitimately answer (a cache hit) |
| `Reject(FacetRejection)` | Stop and refuse the message with a `FacetRejectionCode` and a message |

**Decision**: a refusal is its own variant. The runtime closes a rejected message through the error path (durability must not leave it in flight or replay it into the handler), counts it in `plexspaces_actor_messages_rejected_total{facet,code}` instead of as a success, answers an ask with an `error_reply` carrying the code and text, and logs a rejected cast at `warn` without crashing the actor. Rejected: keeping `ShortCircuit` with an error JSON body (indistinguishable from a success, so it was counted ok and a cast rejection was invisible), and a generic error type per facet (the runtime cannot map it to a reply or a metric label without knowing every facet). Returning a variant the stage cannot honour is a facet error (logged, counted), not silently ignored. The schema validation facet rejects strict-mode violations with `INVALID_ARGUMENT`.

### Facet Registry

A `FacetRegistry` maps a facet type name to a `FacetFactory`; the node registers the built-in factories at startup (`register_core_facet_factories`) and spawn specs name facets by type:

```rust
registry.register("fraud_detection".into(), Arc::new(FraudDetectionFacetFactory));
let facet = registry.create_facet("fraud_detection", serde_json::json!({ "threshold": "0.95" })).await?;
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
        HTTPAPI["HTTP API<br/>(blob HTTP port)"]
        GRPCAPI["gRPC-Gateway<br/>(node listen port)"]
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
    expiry_sweep_interval_seconds: u32, // Expired-blob sweep period (0 = 3600)
    expiry_sweep_batch_size: u32,       // Blobs reclaimed per batch (0 = 500)
    expiry_sweep_jitter_percent: Option<u32>, // Spread of each sweep delay (unset = 10, 0 = none)
}
```

**Expiry.** A blob past `expires_at` is absent for every read, list and presign (the repository
filters it), and the node's reaper reclaims its object and row on the sweep interval. Decisions:
(1) hide on read plus reclaim in the background, so correctness never depends on sweep timing;
(2) one cross-scope repository read, `list_expired`, with each removal done in the blob's own
scope, so tenant isolation of every write is unchanged; (3) object removed before the row, so a
crash only repeats an idempotent step; (4) DynamoDB TTL is rejected because it deletes the row
and orphans the object; the DynamoDB `expiry_index` is sparse and sharded 16 ways so expiring
writes do not share one partition; (5) the sweep task is owned by the node like the other
background tasks and stops at shutdown before blob storage closes.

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

#### HTTP API (blob HTTP port)

The upload and download routes are served on `blob_http_port` (default: the node's listen port plus 100, so 8100 for `0.0.0.0:8000`), behind the node's HTTP authentication.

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

#### gRPC-Gateway API (node listen port)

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

There is no blob facet. Actors reach blob storage through the blob service (gRPC `BlobService`, or the WIT `host-blob` interface for WASM actors); see [Object Store (Blob Store)](#object-store-blob-store).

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
- **Process groups** (`ProcessGroupError::code()`, defined in `plexspaces-service-traits`, re-exported by `plexspaces-actor`; `validate_group_name` stays in the actor crate): `GroupNotFound` and `ActorNotInGroup` `NOT_FOUND`, `GroupAlreadyExists` `ALREADY_EXISTS`, `Storage` and `Serialization` `INTERNAL` (detail logged only), `PermissionDenied` `PERMISSION_DENIED`, `InvalidGroupName` `INVALID_ARGUMENT`, `ShuttingDown` `UNAVAILABLE`. `error_to_status` in the process group gRPC service matches on the code once; HTTP follows the shared `http_status_of_code` table (404, 409, 500, 403, 400, 503). See [Security](security.md#http-status-of-a-failed-grpc-call). The `ProcessGroupService` trait keeps its boxed error (`Box<dyn Error + Send + Sync>`) and the service returns a `ProcessGroupError` in it, so a caller that holds only the trait reads the code by downcasting: the channel backend treats `create_group` as idempotent only when `downcast_ref::<ProcessGroupError>()` gives `ProcessGroupErrorGroupAlreadyExists`. An untyped error, or a typed error of another code whose text happens to say "already exists", is a failure. Decision: the type lives in the lowest crate both the channel and the actor crates reach, with no new dependency. Rejected alternatives: matching the message text (a storage error can carry the same words), and a typed trait error (all eight methods return it, about 15 files; tracked as a follow-up).

## TupleSpace

PlexSpaces TupleSpace is inspired by Linda memory model. WASM actors using the actor-world WIT call **`ts-write`** / **`ts-read`** / **`ts-take`** / **`ts-read-all`** with protobuf wire bytes using the shared `plexspaces.tuplespace.v1.WriteRequest` and `ReadRequest` models. The runtime decodes those bytes once at the host boundary and delegates to the same TupleSpace backend used by native code. See [WASM Deployment: TupleSpace (ts_write)](wasm-deployment.md#tuplespace-hostts--host-ts-interface-for-wasm).

For a comprehensive showcase of TupleSpace as a multi-agent coordination backbone (blackboard, task delegation, voting, veto protocol, barrier, and capability discovery), see the [multi_agent_coordination examples](../examples/typescript/apps/multi_agent_coordination/README.md) (TypeScript and Python).

### Linda Operations

#### Write

```rust
tuplespace.write(Tuple::new(vec!["order", order_id, "pending"])).await?;
```

#### Read (Non-Destructive)

```rust
let tuple = tuplespace.read(pattern).await?; // Option<Tuple>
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

- **Status**: available on a node when `runtime.pools` defines a template (see [Installation](installation.md#worker-pools)); the `PoolService` gRPC (`crates/services/src/pool_service.rs`, [Services](services.md#poolservice)) serves remote clients, guests and embedded code use the host calls and the Rust SDK.
- **Trait**: `ElasticPoolService` in `plexspaces-service-traits`; every method takes the caller's `RequestContext` (create_pool, checkout, checkin, get_metrics, scale_to, scale_by, pause_scaling, resume_scaling, drain, delete_pool, shutdown). One error type, `PoolServiceError` (proto `PoolServiceErrorCode`), including `InvalidCheckout`, `QuotaExceeded`, `PoolAlreadyExists` and `PoolBusy` (a delete with workers out).
- **Implementation**: `crates/elastic-pool` — `ElasticPool` holds the workers and the pool logic; `PoolRegistry` implements `ElasticPoolService` for every scope of the node.
- **Scoping (decisions)**: a pool is keyed by (tenant, namespace, name): two scopes can use the same name and never share a worker, counter or quota. Definitions are node-level templates (`runtime.pools`); a scope's pool is created on its first checkout of the template's name. Rejected: pools created under any name by whoever asks (a guest would choose behavior classes and sizes) and one shared pool per template (workers would be shared across tenants). `runtime.pool_quota` bounds one scope (pools, and workers as the sum of `max_size`); creation is serialized so the quota check and the insert are one step.
- **Workers**: real actors. Each worker is spawned through the node's `ActorFactory` from `actor_config.actor_type` (a behavior class registered in the scope's behavior registry, for example a WASM application's actor) in the pool's tenant and namespace, and stopped on scale-down, unhealthy checkin, delete and forced delete. A pool whose workers cannot start is an error carrying the first failure; one that comes up smaller keeps working and the scaler retries.
- **Checkout ownership**: a checkin must name the checkout id its worker was handed out under; unknown, already returned, idle and other workers' ids all answer `InvalidCheckout` (no information about other checkouts). An unhealthy checkin stops the worker and spawns a replacement. `delete` refuses while workers are checked out unless `force` (then the busy workers are stopped too); a refused delete leaves the pool registered.
- **Scaling behavior**: `current_load = min(1.0, (busy + waiting) / total)` is a `0.0..=1.0` ratio, the same unit as `scaling_threshold` (default 0.8, scale up when strictly above) and `scale_down_threshold` (default 0.3, scale down when strictly below). Scaling is clamped to `min_size..=max_size` and to `ScalingPolicy` step bounds (`max_scale_step == 0` means 10). `ScalingPolicy.cooldown` (default 30s) gates repeated scaling in the same direction; `scaling_check_interval` (default 10s, minimum 10ms) and cooldown are converted from seconds plus nanos and negative values are rejected. `ElasticPool` is a clonable handle; the auto-scaler stops when the last handle drops or `delete` is awaited. `drain` waits on a signal (no polling) until all workers are checked in.
- **ServiceLocator**: `get_elastic_pool_service` / `register_elastic_pool_service` (implemented in `plexspaces-services`); node initialization constructs the `PoolRegistry` over the node's actor factory from `runtime.pools` and `runtime.pool_quota` and registers it.
- **SDK**: `ElasticPoolClient::from_service_locator(service_locator)` in the Rust SDK delegates to the registered service (every call takes the `RequestContext`); no duplicate business logic.
- **Proto**: `proto/plexspaces/v1/pool/pool.proto` defines PoolConfig, PoolMetrics and ActorHandle; errors are `PoolServiceErrorCode` (`actors/types.proto`); the node config is `PoolTemplate`/`PoolQuotaConfig` in `release.proto`.
- **Shutdown (decision)**: `ElasticPoolService::shutdown(timeout)` runs in the node's `applications` stage after the applications stop (they may hold checkouts and return them while stopping): it refuses new checkouts and creations, gives holders `timeout` (what is left of the grace period) to check in, then force-deletes every pool, so no worker outlives the node. The node gives holders the grace time left minus a 2 s reserve (`POOL_FORCE_STOP_RESERVE`), because the stage is cut off at the grace deadline and a force-stop started after it would never finish; rejected: a separate shutdown stage (changes the stage and budget model for one subsystem). Pools drain concurrently, so the grace is shared. Rejected: a locator hook (a second lifecycle mechanism next to the trait) and leaving workers to die with the process (a drain would not wait for in-flight checkouts).
- **Roles and guest surface (decision)**: gRPC changes to a pool (create, scale, drain, delete, pause/resume) need a tenant admin; checkout, checkin and reads need a member. An explicit `create_pool` obeys the template rules and the scope quota; it needs no class allow-list because an admin may already spawn any registered class as an actor. Guests get no `pool-create` host call: pools come from templates, so a guest cannot choose worker counts. Rejected: guest create (needs its own quota and policy design) and members changing pools.
- **WASM host**: The actor-world WIT (`wit/plexspaces-actor/world.wit`) exposes `pool-checkout`, `pool-checkin`, and `pool-get-metrics`. SDKs wrap these with generated protobuf models such as `plexspaces.pool.v1.ActorHandle` and `PoolMetrics`. A guest acts in its own tenant and namespace (the host passes its request context); a name without a template, a quota refusal or a failed worker start is a typed error and apps can fall back to process group broadcast. See [Parameter sweep (migrating_merlin)](../examples/python/apps/migrating_merlin/README.md) and [WASM Deployment: Elastic pool](wasm-deployment.md#elastic-pool-wasm-host).

## Event Bus, Outbox and Background Tasks

### Event bus

`EventBus` (`crates/common/src/event_bus.rs`) is a typed publish/subscribe facade over the node's `ChannelService`: an event is a proto message that implements `BusEvent` (a topic constant), so subscribers get decoded values instead of bytes. The `ServiceLocator` always builds the channel service and the bus (`ServiceLocator::event_bus()`, `ActorContext::event_bus()`), so no caller handles a missing bus.

- **Tenant events** (`publish`/`subscribe`) live in the caller's tenant and namespace. `EventEmitterFacet` publishes `ActorEvent` on the tenant topic `actor-events`.
- **Framework events** (`sys/` topics: `NodeReachableEvent`, `NodeUnreachableEvent`, `OutboxPendingEvent`, `TaskCompletedEvent`) publish under the reserved tenant `system`; a tenant facet cannot publish or subscribe there.
- **Publishers of reachability**: `WsRegistry` (a WebSocket session registers or the last one for a node releases) and SWIM (a direct probe finds a peer alive after it was not, `declare_dead`). Gossip alone does not count as a reachability source. Events only cut latency: every consumer keeps its polling fallback.

### Node outbox

`OutboxRelayService` (`crates/channel/src/outbox/service.rs`) implements the `OutboxService` trait (`crates/common/src/outbox_service.rs`). `enqueue` stores a message in the channel `outbox/<destination_node_id>` of the caller's scope and wakes that destination's relay; a relay is an `OutboxRelay` with its own AIMD limiter. A supervisor starts relays from `OutboxPendingEvent`s and from a periodic sweep over `ChannelRepository::pending_channels` (the database is the source of truth, so a restart loses nothing), expedites a destination's deferred messages when `NodeReachableEvent` arrives (`Channel::expedite`, debounced to one per second), and retires a relay whose channel stayed empty for three sweeps.

- **Delivery** goes through `ActorRegistry::tell` (same routing and tenant checks as a direct send); a mailbox-full answer is the AIMD congestion signal.
- **What is queued**: `ActorRegistry::tell_reliable_via_service` stores a message only after a transient failure (`ActorRegistryError::is_transient`: mailbox full, node unreachable, actor stopping); a denied namespace or an unknown actor is returned to the caller. The guest durable send checks the namespace grant before it enqueues.
- **Relay cap**: `max_destinations` bounds live relays. At the cap a sweep gives the slot of a relay with nothing due (for example one whose messages are all backed off) to a destination that has due work, so idle relays never starve it.
- **Event streams**: if the bus ends a subscription that fell behind, the supervisor resubscribes; the periodic sweep covers the gap.
- **Guests**: a WASM outbox dispatch tries the direct tell first and stores the message in the outbox when it gives up (`GuestMessageSender::send_message_durable`); its result reports `queued` besides `accepted` and `rejected`. Without an outbox the message is rejected, not persisted.
- **At least once**: a claim can lapse while a delivery is in flight, so receivers that cannot tolerate a repeat deduplicate on the idempotency key (opt-in per actor, below).
- **Idle waits** use `crates/channel/src/wake.rs` (`AdaptiveIdle`), shared with the durable mailbox pump: a wake or a stop ends the wait at once, otherwise it doubles from 500 ms to the ceiling.

### Mailbox idempotency

Deduplication is off by default and per actor: `ActorConfig.mailbox.idempotency.enabled` gives the actor a store (actors with the same configuration share one; keys stay per mailbox). An actor without it pays nothing and receives every copy, including a redelivery after a lapsed claim.

### Background tasks

`TaskService` (`crates/elastic-pool/src/tasks/`) implements `BackgroundTaskService` (`crates/common/src/task_service.rs`): durable work on the workers of an elastic pool. Decision D12: **the queue row is the authority.** Its claim decides who owns a task and its claim count is not the attempt number: the attempt count lives in the record, because a deferral or store retry also redelivers the row; the record in the key-value store (`tasks/rec/<id>`) is a read model written only by the claim holder, so the store needs no compare-and-swap. A cancel writes a tombstone (`tasks/cancel/<id>`) the claim holder reads before running; a task that is running is `AlreadyFinished`. The record keeps no TTL while pending and gets `result_ttl_seconds` once terminal.

- One worker loop per (tenant, namespace, queue) (a *lane*) claims a task at a time (a permit per task bounds concurrency), checks a worker out of the queue's pool, asks it the task's method within the queue's lease (`visibility_timeout_seconds`), and always checks the worker back in. A failed attempt is nacked with backoff until the retry policy's attempt cap (at most 1000; the channel gets `ClaimOptions { lease, max_deliveries, keep_dead_letters: false }` with headroom above it, so the service, not the channel default of 3, decides when a task fails), then the task is FAILED and its row dropped (the record holds the failure; no dead-letter row piles up). `TaskCompletedEvent` is published on every terminal transition.
- `initial_delay` (0 to 7 days, the cancel tombstone's lifetime; others are `InvalidSpec`) and a passed `deadline` are applied by the claim holder (it defers the row, or ends the task CANCELLED). Cancelling a delayed task stops it from ever running, but its row stays queued until due, still counts toward `max_pending`, and the completion event is published then. If the terminal record cannot be stored, the row is requeued instead of acked, so a result is never lost silently. `idempotency_key` makes a repeated submit return the first task id.
- Limits: `task_quota.max_pending` per scope, `max_queues` per scope; queue names follow the pool name rules. Everything is tenant-scoped; a task of another scope is `NOT_FOUND`.
- One deadline from the claim covers the wait for a worker and the run, so the claim is still held when the outcome is settled. An unreadable record store makes the claim holder requeue instead of running (it never treats "cannot read" as "missing"). A cancel is checked again after the task is marked RUNNING.
- **Lanes**: a lane unused for 2 minutes with nothing queued is retired (running tasks finish first) and a later submit starts it again. Every 30 s a sweep also starts lanes for durable queues that hold due work, so tasks left by a restart run without a new submit.
- Known gaps: a crash between writing the record and enqueueing leaves a PENDING record nothing runs (the record has no TTL); the quota is a soft limit (each lane keeps a counter that a sweep re-syncs from the channel; this node's lanes only); `list` reads every key of the scope per page; an idempotency key is remembered after the task is queued, so two concurrent submits with one key can both enqueue; a task longer than its lease is cut off and counts as a failed attempt.
- Surfaces: `TaskService` gRPC/REST (`crates/services/src/task_service.rs`, [Services](services.md#taskservice)), locator `get_task_service`; the Rust SDK `TaskClient` (`plexspaces-sdk`); and for WASM guests the `host-tasks` WIT interface (`task-submit`, `task-get`, `task-cancel`, part of `actor-world`), served through `GuestMessageSender` over the same service in the calling actor's own scope. the Python, Go and TypeScript SDKs wrap it as `host.tasks` / `host.Tasks()` (see [SDK reference](sdk.md)). Example: [background_tasks](../examples/rust/embedded/background_tasks/README.md).

### Control messages

A message type with the prefix `__` (EXIT, DOWN, PING, PONG) goes to a mailbox's unbounded control lane and drives supervision. `ActorRegistry::tell` refuses it from callers (`InvalidOperation`); the framework delivers its own signals through `tell_framework` (link EXIT, a validated `NotifyActorDown`, the pong reply). `ActorRegistry::ask` and the gRPC `SendMessage` route refuse it too, and the receiver recognises a control message by `message_type` only (a payload or header that spells `__EXIT__` is data). Cross-node EXIT and DOWN travel through `ActorService::notify_actor_down` (the `NotifyActorDown` RPC, node-to-node identity only), which the receiving node checks against the link or monitor it recorded.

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

**Multi-node spawn**: When `placement.node_ids` lists multiple nodes (or `from_registry` returns multiple), `create_shard_group_internal` spawns each shard on the corresponding node: local shards via `ActorFactory::spawn_actor(ctx, &spec, facets)` (3-param, spec carries identity/namespace/config/labels), remote shards via `ClientsManager::actor_service_client(node_id)` and gRPC `SpawnActor`. Integration test: `test_create_shard_group_multi_node_scatter_gather` (in-process two nodes, node2 on a local gRPC server, node1’s ObjectRegistry updated so node2 is discoverable) validates that CreateShardGroup with `node_ids: [node1, node2]` yields two shard actor IDs (one per node).

### SendToShard: Key Routing and Load Balancing

`SendToShard` delivers one message to one shard of a group, chosen one of two ways. A non-empty `partition_key` goes through the group's partitioner (`services/actor_service/partition/strategies.rs`: hash, consistent hash, range), so one key always reaches one shard. A `load_balancing` strategy (`ROUND_ROBIN`, `LEAST_LOADED`, `RANDOM`) goes through `TaskRouter::select_shard_actor` (`crates/scheduler`), for tasks that need no stable shard. Exactly one of the two must be set; both or neither is `INVALID_ARGUMENT`. The delivery after the choice (message handling, `wait_for_response`, metrics) is the same, and the group is looked up in the caller's tenant and namespace (`NOT_FOUND` otherwise; `FAILED_PRECONDITION` when the node has no task router or the group is not registered with it).

- Round robin cycles through the members in group order, one counter per tenant, namespace and group.
- Least loaded picks the member with the smallest mailbox depth (`ActorRegistry::queue_depth`, the messages queued and not yet taken by the actor) and the first member of the group on a tie.
- Limit: a member on another node has no mailbox this node can read. It counts with the last depth set through `TaskRouter::update_actor_load`, else 0, so until a load is reported a remote member looks idle. Rejected: a depth probe over gRPC per request (a round trip on the routing path for a value that is stale when it arrives).
- The router has no hash strategy: key routing belongs to the partitioners, and a second hash in the router would drift from them.

### Scheduling Requests: Claims in the State Store

`ScheduleActor` stores a request PENDING in the `SchedulingStateStore` (SQLite, or DynamoDB with the `ddb-backend` feature) and publishes it to the `scheduling:requests` channel. Every node runs a `BackgroundScheduler`; any number of them may run over one store, and each request is processed by exactly one.

- **Claim**: `claim_request(ctx, request_id, claimant, lease)` turns a PENDING request (or a CLAIMED one whose claim lapsed) into CLAIMED, with `claimed_by` and `claim_expires_at`, in one conditional write (SQL: `UPDATE ... WHERE status = 'PENDING' OR (status = 'CLAIMED' AND claim_expires_at_ms < now)` and `rows_affected() == 1`; DynamoDB: a conditional `UpdateItem`). `Ok(true)` only for the caller that won; a request that is taken, finished or still held answers `Ok(false)`; a missing request, or one of another tenant or namespace, is `NotFound`. The lapse time comes from the injected `Clock` of the store, never from the database, so tests move a `ManualClock`.
- **Sweep**: the worker queries `query_pending_requests` in the system scope (PENDING requests, plus CLAIMED ones whose claim lapsed, of every tenant) when it starts, every poll interval (5 s on a node) and on each message published to the channel. The message is only a wake-up; the store decides. Each request is then claimed and written in its own tenant and namespace.
- **Outcome**: the winner selects a node and writes SCHEDULED or FAILED with `finish_request(ctx, request, claimant)`: one conditional write that only applies while the request is still CLAIMED by that claimant (SQL: `UPDATE ... WHERE status = 'CLAIMED' AND claimed_by = ?` with the tenant and namespace match; DynamoDB: a conditional `PutItem`), and that clears the claim fields. `Ok(false)` means the claim was lost (it lapsed and another scheduler took the request over): nothing is written, the scheduler logs a warning with the request, tenant, namespace and claimant, counts `plexspaces_scheduler_claim_lost_total`, and never retries. `update_request` on a request that does not exist is `NotFound` in both stores. A winner that fails before it writes (for example the capacity read fails) leaves its claim to lapse, and the request is taken again after the lease (60 s on a node). The lease has no renewal, so it must outlast one request's processing (one capacity read and one write).
- **Crash recovery**: a scheduler that dies after claiming leaves a CLAIMED request; once the claim lapses, the next sweep of any scheduler claims it (like a visibility timeout). A stale scheduler that finishes after its claim lapsed cannot overwrite the new claimant's outcome: its `finish_request` matches no row and returns `Ok(false)`.
- **Stop**: `stop()` lets the request in flight finish (its store update and its log line), skips the rest of the sweep and ends `start()`; `wait_stopped()` returns once the worker has ended, and node shutdown awaits it (under the shutdown budget of the quiesce stage) so the store is not closed under a write. The wait between sweeps is raced against the stop signal; a sweep never is, so nothing is aborted mid-request.
- **Errors**: store operations return `SchedulingStoreError` (`NotFound`, `AlreadyExists`, `ScopeMismatch`, `InvalidRequest`, `Backend`; proto `SchedulingStoreError`). `ScheduleActor` maps `AlreadyExists` to gRPC `ALREADY_EXISTS` with the caller's own request id and everything else to `INTERNAL`.

Rejected: lease renewal as the only guard (a worker that stalls anyway would still overwrite a newer outcome); a read-then-write claim check before the outcome write (a window between the two); a per-request lock key in the KV lock manager (a second system whose state must agree with the request row, and a lock that outlives the row's status); one lease per node (every node held its own key, so it coordinated nothing, and it needed a process-global registry and a heartbeat that could fail without stopping the worker); aborting the worker task on stop (it could cut a request between the store update and the log).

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
- **Empty `barrier_id`** is `INVALID_ARGUMENT`, as is one above 256 bytes; a group records at
  most 1,000 barrier ids (a further new id is `RESOURCE_EXHAUSTED`); a group without shards is
  `FAILED_PRECONDITION`.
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
- `resolve_timeout(timeout)` — Convert an optional proto `Duration` to a `std::time::Duration` clamped to `0..=MAX_SHARD_TIMEOUT_SECS` (3,600 s; `clamp_proto_timeout`), defaulting to `DEFAULT_SHARD_TIMEOUT_SECS`
- `default_shard_timeout()` — Returns `Duration::from_secs(DEFAULT_SHARD_TIMEOUT_SECS)` (30 s)

**Type alias**:
```rust
pub type ParallelShardResult = (u32, String, Duration, bool, String, Option<Message>);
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
- **Task steps call actors** through a `StepDispatcher`; compensation (`on_error`) is not
  implemented (see "Task step dispatch" below)

### Task step dispatch

`WorkflowExecutor::new(storage, dispatcher)` holds an `Arc<dyn StepDispatcher>`
(`crates/workflow/src/dispatch.rs`); the executor records the attempts and applies the retry
policy, the dispatcher runs one attempt. The node builds the runner with `ActorStepDispatcher`
over its `ActorService`.

- **Config**: the step's `config` is a `TaskStepConfig` (proto): `actor` (canonical id),
  `method`, `timeout_ms` (0 or absent: 30000). `TaskStepConfigExt::from_value` parses it; a
  missing, empty or mistyped field is `StepDispatchError::InvalidStep`.
- **Payload**: a `call` message with the JSON payload
  `{"action": <method>, "input": <step input>, "idempotency_key": "<execution id>:<step id>"}`,
  sent with the workflow's own `RequestContext`, so the call stays in its tenant and namespace.
  The key is the same for every attempt and for a resumed run, so a handler can drop a
  redelivery; delivery is at-least-once.
- **Reply**: the JSON payload is the step output; a GenServer `error_reply` or a payload that is
  not JSON is `StepFailed`.
- **Retry classification**: `StepFailed` and `TargetUnavailable` (not found, unavailable,
  timeout) are retried per the `RetryPolicy`; `InvalidStep` is not, and records one attempt. The
  local ask reports a `tonic::Status`, classified by its code; an error that arrives as text
  (a remote hop) is `StepFailed`.
- **Tests** use `simulated::SimulatedStepDispatcher` (feature `test-support`): the `action`
  simulation (`fail`, `flaky`, `generate`, `transform`, `multiply`).

Rejected: calling an `ActorRef` from the executor (ties the crate to actor routing and cannot be
tested without a node); building the payload from the raw `config` (an unrelated config key would
reach the actor, and the wire shape would change with the config).

### Workflow Storage, Tenancy and Recovery

`WorkflowStorage` is the single storage contract (21 required methods plus 4 provided
convenience wrappers; `async_trait`). The executor, `WorkflowControlActor`, the `WorkflowService`, the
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
    closed row is never rewritten. The success path is `WorkflowStorage::complete_execution`
    (output and COMPLETED in ONE statement on SQL, one conditional `UpdateItem` on DynamoDB, same
    guard), so a crash cannot leave a RUNNING execution that already has its output. Rejected:
    the two writes output then status (a crash between them) and a read-then-write in the
    executor (not atomic). On both backends
    a finished execution cannot be cancelled or given an output afterwards (gRPC
    `CancelExecution`: `FAILED_PRECONDITION`).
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
  `RunnerError::AtCapacity`, after `close()` `RunnerError::ShuttingDown`. Across a
  `WorkflowError` boundary they are `WorkflowError::AtCapacity` (`WORKFLOW_ERROR_AT_CAPACITY`,
  gRPC `RESOURCE_EXHAUSTED`) and `WorkflowError::ShuttingDown` (`WORKFLOW_ERROR_SHUTTING_DOWN`,
  gRPC `UNAVAILABLE`); the service and the control actor use one conversion
  (`RunnerError::into_workflow_error`). Rejected: folding both into `Execution` (a caller could
  not tell a retryable refusal from a failed run).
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
- **Resume** (`WorkflowRunner::resume`, used by `WorkflowControlActor`'s `resume`; an execution owned by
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
  after the stale threshold, like after a crash); they are logged, returned in `RunnerStopReport` and
  counted as a timeout of the `applications` stage (no new stage label).
- **Metrics** through the `RunnerMetrics` trait (the workflow crate has no metrics dependency;
  the node implements it), tenant/namespace labels bounded by `BoundedScopes`; see
  [Metrics](metrics.md#workflow-runner). **Health**: a non-critical readiness check.
- **Delegation.** `WorkflowControlActor` start/cancel go through the runner (it keeps no map of
  running executions; `WorkflowControlActor::new` takes a runner); `WorkflowServiceImpl`
  `StartExecution`/`CancelExecution` too ([services](services.md#workflowservice)): a start
  returns the id with the execution RUNNING instead of blocking until it ended.
- **Known limits.** *Poison executions* are bounded by the stored resume-attempt counter (see
  "Workflow Storage, Tenancy and Recovery" above); a claim won but never resumed because the
  runner closed still counts. *Cross-node cancel* only writes CANCELLED. *A blocking branch* stalls its
  run (not its heartbeat, which runs on a task of its own; the beats stop only if every worker
  thread is blocked). *The outcome metric of a finished run costs
  one read.* The scan is cluster-wide: every node with a runner scans every tenant.

## Object Registry Listings and Dashboard Visibility

**Indexes edited in place; existing databases must be recreated.** The object-registry indexes were edited in place in `db/migrations` 002 and in the repository schema (DynamoDB `node_index` also projects the object type and category so a discover that names a node is served by a query plus a batch get instead of a filtered scan), with no follow-up migrations: existing databases and tables must be recreated. See the [actor README](../crates/actor/README.md#object-registry).

**Namespace-filtered discovery.** `DiscoverOptions.namespaces` (and the repository's `DiscoverFilter.namespaces`) restricts a discover to the rows of the listed namespaces, in the storage query of every backend (SQLite `namespace IN (...)`, PostgreSQL `namespace = ANY($n)`, DynamoDB `#ns IN (...)` on the scan and node-index paths; the type index already pins one namespace and is left for a restriction that contains it). Decision: filter in the query, not after the read, so keyset paging, the `limit + 1` `has_more` probe and counts stay exact; rejected: re-fetching until a page fills, which makes pages approximate and a page boundary depend on other namespaces' rows. The field is `Option<Vec<String>>`: `None` filters nothing and `Some(empty)` matches no row, so every backend answers `discover` and `count` with an empty result without building a query (`DiscoverFilter::matches_no_namespace`, crate-private; the cursor is validated first, so a bad one is refused whatever the scope). The clause builders of the SQL backends and the scan plans of DynamoDB still translate the empty set to a condition no row satisfies (`1 = 0`, `= ANY(empty array)`, `attribute_not_exists(pk)`), so a path that skipped the early return fails closed instead of dropping the restriction; direct tests of those builders cover it. The DynamoDB tenant-wide restricted `Discover` is a filtered table scan; a per-namespace query on the type index would scale better and belongs with the backend work. A caller allowed no namespace therefore fails closed by construction and the gRPC service has no "read nothing" branch of its own; rejected: an empty `Vec` meaning "no filter", where one call site that forgot the special case would show a caller with an empty grant every namespace. The gRPC `Discover` and `ListObjectTypes` set it from the caller's grant when the request names no namespace, through `listable_namespaces(caller)` (one function returning the `DiscoverOptions.namespaces` shape; the set comes from `plexspaces_common::namespaces_grant_lists`, derived from the one grant rule; see [Security](security.md#namespace-authorization)). A page token carries only a key position, so one reused under another grant continues in that grant's own filtered view. The registry's point operations authorize only an object id that parses as a canonical actor id (`authorize_if_canonical`): registry ids are arbitrary strings such as `worker@host` and the registry keys by the context's namespace. The dashboard's application and object lists set it the same way (`GetApplications` and `GetObjects` pass `listable_namespaces(caller)`), and filter the other tenant-wide views in memory with `RequestContextExt::can_see_namespace` (the point rule as a boolean); see "Dashboard namespace visibility" below.

**Dashboard namespace visibility.** The dashboard service builds ONE caller context per request (`DashboardServiceImpl::dashboard_caller`, from the request metadata and the layer's `AuthLayerApplied` marker, so gRPC and the HTTP routes behave the same; the HTTP handlers that read a store directly call the same function) and derives everything from it. Decisions:

- **Lists filter, point reads authorize.** Tenant-wide views (applications, objects, actors, summaries) show the rows of the namespaces the caller's grant lists; a view of one `(tenant, namespace)` (key/value, tuple space, blobs, workflows) derives a context with `point_ctx` (the namespace the request body names, else the header's, authorized against the CALLER before the derived context exists), so a restricted token that names no namespace is refused. A namespace a list request names (the `namespace` field or query parameter) is authorized first and is `PermissionDenied`, never an empty list. `GetObjects` works in the caller's current namespace (`x-namespace`) when the request names none, while `GetApplications` and `GetActors` list every namespace the grant covers.
- **A node without authentication serves everything.** Lists and metrics use the system scope; the point views (and the dashboard actor stop) act in the no-auth tenant `default`, because the stores are keyed by an exact tenant. The blob list, the presigned link and the HTTP download share one scope function, `blob_scope`.
- **Registered namespace, not application name.** An application row is filtered and labelled by the namespace of its registry registration (`ApplicationInfo.namespace`, proto field 8; the application service registers every application under its own name and reports that name there), and its figures sum the series labelled with its tenant and that namespace. The summary and node dashboard count applications without reading live status.
- **Service links** are for tenant administrators only (a node without authentication gives every caller that role); members get `PermissionDenied`.
- **Service link changes are serialized and bounded.** An add or remove holds one lock from the catalog change to the end of the client rebuild, so two concurrent changes cannot register their clients out of order and leave one built from an older catalog (rejected: a version stamp the locator would have to check). A node holds at most 1000 links, a name is at most 255 bytes and a base URL at most 2048; replacing an existing link is always allowed.
- **Metrics.** `MetricsVisibility` has three shapes (`All`, `Tenant`, `Namespaces { tenant, allowed }`), built by `of_caller` or `of_grant` from the one grant rule; `restrict` pins the tenant label, `filter_metrics`/`filter_text` apply the namespace set. `Namespaces` shows the tenant's user series (`plexspaces_user_`, no namespace label; the prefix is reserved for them) and hides any other namespace-less series of the tenant. A caller the layer did not authenticate sees everything (`All`). `GetMetrics`, the dashboard metric views and `/metrics` share it. Rejected alternative: each reader filtering on its own.
- **Peers.** A read forwarded to another node is a delegated call (wildcard grant): point reads are authorized before forwarding; tenant-wide metric rows are filtered again by the forwarding node; the object listing asks the peer for one namespace at a time (at most 64, the grant cap) and merges the answers in registry order, so pages are exact (`remote_objects`). A peer failure reaches the caller as a fixed message, the detail goes to the log. Rejected alternative: forwarding the caller's grant.
- **No unrestricted contexts for caller work.** The remaining `new_without_auth` calls in the dashboard service carry a `// system-scope:` reason (node topology keyed by tenant only; status lookups for rows already admitted; call metadata for a peer).

## Paging

Every storage list is keyset-paged: a storage offers no offset paging because it skips or repeats
rows that change before the offset. The dashboard listings and the gRPC lists that take a
`PageRequest` (`offset`/`limit`) page in the service over a snapshot; they apply the same size
rule through `plexspaces_common::page_window`. The contract lives once in
`plexspaces_common::paging` ([crate README](../crates/common/README.md)); each storage defines
only its own typed key (ordering columns plus tenant, namespace and id) and encodes it for the
shared token codec.

- **Request**: `page_size` and `page_token`; **response**: `next_page_token`. The empty token is
  the first page.
- **Sizes**: `MAX_PAGE_SIZE` 1000, `DEFAULT_PAGE_SIZE` 100. One rule for every list: an unset or
  0 limit is 100, above 1000 is capped to 1000, and a negative limit or offset is
  `INVALID_ARGUMENT` (HTTP 400). The rule applies at the service or HTTP boundary
  (`clamp_page_size`, `page_window`); a storage checks only with `validate_storage_limit` and
  rejects a limit of 0 or above the maximum instead of correcting it, because a correcting
  storage hides a caller that forgot to bound its read (the journal applies the common rule
  through `PageWindow::from_request`). An HTTP query parameter or an optional field takes the
  rule through `requested_page_size(Option<i32>)` (unset is 0). It covers the blob list, the
  dashboard service and its HTTP `limit`/`offset`, the user service, the journal,
  `ListServiceLinks`, `ListConnectedNodes`, `NodeRegistry::list_nodes` (0 is the default, never
  "all"; a caller that needs every node pages through `plexspaces_actor::list_all_nodes`, which
  fails when the next page token does not advance or after 1000 pages, so a broken registry
  cannot hold a caller in an endless read; a lookup miss on a node target runs this full listing
  only for a target that reads like an address, `looks_like_node_address`, and only for the
  system scope: a tenant context resolves a node target (`ClientsManager::application_service_client`
  takes the caller's `RequestContext`; the WASM sender applies the same rule) only to a
  registered full node, by id or registered address through `lookup_node`, never to a thin id,
  never dials an unregistered address and never lists the cluster; rejected: listing the
  cluster on every miss (a cluster read per probe) and an allow-list config (a second source
  of truth next to the registry)), the
  tenant list, `/api/v1/nodes` and the auth list routes. Decision: a negative value is an error, never "unset". Rejected
  alternatives: per-endpoint defaults (50 for the journal, 1000 for service links) and silently
  treating a negative value as unset (a client bug would read a different page than it asked for).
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

### Workflow control actor

`WorkflowControlActor` (`plexspaces-workflow`) is the control plane of the engine for actors and
WASM guests: any of them can `ask` it to start, query, cancel, signal or resume an execution
without gRPC. Spawn it with `spawn_workflow_control(ctx, service_locator, name, runner)`, where
`runner` is `node.workflow_runner()`; it is an ordinary GenServer-type actor, so a supervisor can
restart it (the executions it started belong to the runner, so a restart loses none).

- **Contract.** A `call` message whose JSON payload is the proto3 JSON of
  `WorkflowControlRequest` (one member of `start`, `query`, `cancel`, `signal`, `resume`); the
  reply is a `call` message with the proto3 JSON of `WorkflowControlReply` (`started`, `status`,
  `cancelled`, `signalSent`, `resumed` or `failure`). Example: `{"start": {"definitionId":
  "order", "definitionVersion": "1.0", "input": {"n": 7}}}` answers `{"started": {"executionId":
  "01J..."}}`; `{"query": {"executionId": "01J..."}}` answers `{"status": {"status":
  "EXECUTION_STATUS_COMPLETED", "output": {...}}}`. `start` and `resume` return while the run
  proceeds; query for the result.
- **Failures are replies.** Every error, a malformed payload included, is
  `{"failure": {"code": "WORKFLOW_ERROR_NOT_FOUND", "message": "..."}}` with the typed
  `WorkflowError` code (malformed JSON, an unknown field or a missing id is SERIALIZATION). A
  bad request never crashes the actor. The codes are `WORKFLOW_ERROR_STORAGE`, `_SERIALIZATION`,
  `_NOT_FOUND`, `_INVALID_DEFINITION`, `_EXECUTION`, `_CONCURRENT_UPDATE`, `_PERMISSION_DENIED`,
  `_SHUTTING_DOWN` (the node stops; retry elsewhere) and `_AT_CAPACITY` (`max_concurrent_runs`
  or `max_concurrent_resumes` reached; the message names the limit) and `_STORAGE_UNAVAILABLE`
  (a transient backend condition, gRPC `UNAVAILABLE`; see "Storage error classes").
- **Scope rule.** The actor works in the tenant and namespace of the `RequestContext` it was
  spawned with. A request has no scope field and the codec refuses unknown fields, so a caller
  cannot name another tenant: the control actor of tenant B answers NOT_FOUND for the executions
  and definitions of tenant A.
- **JSON codec.** `plexspaces_workflow::control_json` is a small hand-written proto3-JSON codec
  (lowerCamelCase names, a oneof member as the only key, enums by name, defaults omitted).
  Rejected: serde derives on the generated types (not proto3 JSON, and `prost_types::Value` has
  no serde) and `pbjson` (new build step and dependencies for eleven messages).
- **Rejected alternatives.** A controller the node spawns per tenant (needs a system-scope
  behavior registry and a new `ServiceLocator` accessor); Rust-only serde message enums (unusable
  from guests, errors as strings).

### Workflow storage lists

`list_definition_versions`, `list_definitions`, `get_step_execution_history`,
`list_executions_by_status` and `list_stale_executions` take a
`CursorPageRequest { limit, after }` (`crates/workflow/src/storage/paging.rs`) and return a
`Page<T>`. The contract is on the trait (`workflow_storage.rs`) and the same for both backends.

- **Orders, identical on both backends**, proven by the
  same conformance scenarios: versions by version in byte order; definitions by (id, version) in
  byte order (`COLLATE "C"` on PostgreSQL, in `ORDER BY` and in the comparison); steps by step
  execution id (ULID, not (start time, id), so the backends agree, and the resume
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
  `CursorPageRequest::from_client` and return `next_page_token`. The latest version of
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
- **Newest event sequence**: `last_event_sequence(ctx, actor)` is one indexed `MAX(sequence)` (or a one-row reverse query on DynamoDB), never a scan: the history call also computes timestamps and scans the whole log on SQL, which a guest must not be able to trigger in a loop.
- **Facet attach scope**: the facet container injects `_tenant_id` and `_namespace` into a facet's attach config. The facets that call tenant-scoped services (durability, reminder, timer, execution trace) refuse the attach without a non-empty tenant and a present namespace (`TenantScope::required`, the rule `plexspaces_facet::capabilities::attach_scope` already applied to the capability facets), instead of failing at the first storage call. Facets that only label metrics with the scope (virtual actor, schema validation) keep an empty scope, because a builder may attach them before the actor has a tenant. Rejected: one strict rule for all (the metrics-only facets would refuse a harmless build-then-spawn flow).
- **Event truncation**: `truncate_events_to(ctx, actor, sequence)` deletes one actor's `actor_events` through a sequence (inclusive) and returns the count; journal entries and checkpoints stay (`truncate_to` is the entries counterpart, a different log, so a selector argument on it would let a wrong value delete the facet's journal). Sequences are assigned after the newest remaining event, so truncating through the newest event lets its sequence be assigned again; the guest `journal-compact` call therefore always keeps the newest event (see [Durability](durability.md#guest-event-log-and-side-effects-host-durability)).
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

### Application identity

**Decision: an application is its `application_id`.** The manager's table has one key, (tenant, `application_id`); `DeployApplicationRequest` has no `name`, and the manager has no alias lookup by name (`ApplicationInfo.application_id` carries the name the application was registered under, which is the id). The WASM module name and version derive from `application_id` and the request's `version`. The deploy refuses a duplicate id (`ALREADY_EXISTS`) before it compiles the module, and an internal failure of the module deploy or the registration answers with a fixed text while the cause is logged. Rejected: a second key by name, or an optional display name (two identities to keep equal, one to forget). See [Security](security.md#namespaces-confine-api-callers-and-deployed-code).

**Decision: undeploy cleans up before it removes the table entry, and a failed unregister can be retried.** `unregister` moves the entry to `Stopping` under the table lock (the claim), runs the cleanup, removes the registry row and only then removes the entry. A guard settles the state unless the unregister completed, so a failed or dropped (cancelled) call never leaves the entry in `Stopping`: once the cleanup began, a failed cleanup, a failed registry removal or a dropped call leaves the application `Failed` with `CleanupFailed` (not restartable, unregister allowed). Rejected: restoring the previous state (a half-cleaned application would look startable), and removing the entry first (a concurrent deploy of the same id is wiped by the cleanup and a failed cleanup cannot be retried).

**Decision: the `ServiceLocator` owns ONE `BehaviorRegistry`, and a spec child whose class nobody registered fails the application start naming the class.** The registry is created with the locator, so every application registers into the same table whatever the order of their starts. Rejected: a per-application behavior factory (`with_behavior_factory`, removed: a spawn would need a prebuilt behavior, and `Actor` sits above `service-traits`), a registry created by the first registrant (a creation race that loses classes), skipping an unregistered child (the application would run without actors its spec declares), and a proto flag that lets native applications skip.

**Decision: `CreateShardGroup` reserves its (tenant, namespace, group id) key before it spawns any shard.** The reservation (`groups_being_created`, released on drop, also when the call is cancelled) refuses a second create of the same key with `ABORTED` ("already being created": a retry can succeed once the other create ends) and is taken before the existence check, so a create that already registered its group is always seen. Rejected: checking existence only at registration (two concurrent creates would both spawn their shards before either registered the group).

**Decision: `CreateShardGroup` refusals carry their gRPC code end to end.** An invalid request (missing config, `shard_count` 0 or above `MAX_SHARD_COUNT`, too many `placement.node_ids`, empty group id or actor type, a placement outside this node's cluster) is `INVALID_ARGUMENT`; a registry placement over no nodes, or over a cluster larger than the placement bound, is `FAILED_PRECONDITION` (the request is valid, the cluster is not in the state it needs); a group that already exists is `ALREADY_EXISTS`; a group being stopped is `FAILED_PRECONDITION`. The errors are raised as `tonic::Status` inside the boxed error chain, so `shard_group_status` passes them through and only unclassified failures become `INTERNAL`. Rejected: `ALREADY_EXISTS` for the in-flight collision too (a client treating it as "done" would assume a group that may still fail to be created) and an error enum mapped at the edge (a second place that must list every variant for the same result).

### Links and monitors across nodes

**Decision: the origin authorizes and records, the peer applies only its half.** Operands must be in the caller's own namespace and are checked at the origin before any hop. The remote half of a link or unlink travels on the internal `PeerLinkActor` / `PeerUnlinkActor` RPCs (system-only, internal or delegated node call: only another node reaches them, a user token never does); the receiver (`link_from_peer`, `unlink_from_peer`) applies its local half under the delegated tenant of the call (an empty tenant is refused) and never calls back. The origin undoes only the half its own call created when the peer refuses, and refuses a concurrent link or unlink of the same pair with a per-pair in-flight guard (`ABORTED`, retryable). An actor has at most `MAX_LINKS_PER_ACTOR` (1,000) links. `NotifyActorDown` accepts a link EXIT only with a local link and a monitor DOWN only for a monitor this node issued (a bounded table the origin records before it makes the remote call, consumed once; the watcher must be a registered local actor). The sender's monitor-reference counter is unique across actors and purged when the actor stops. Rejected: letting the peer's `link` call the origin back (two crossing calls and a deadlock with the guard), a flag on the user-facing RPC (a tenant could set it), and trusting any authenticated peer to signal exits and downs. Rationale and limits in [Security: Link, monitor, unlink, demonitor](security.md#link-monitor-unlink-demonitor).

### Current limitations

- **Registry rows stamped in the own namespace.** An object registration whose `object_id` is a canonical actor id of an allowed extra namespace passes `authorize_if_canonical` (the grant covers it), but the row is stamped in the caller's own namespace, not in the namespace the id names.
- **Virtual-actor reactivation after a class owner change.** When the application that owned a behavior class is undeployed and another application claims the class in the same scope, reactivating a passivated virtual actor of the old application runs the new owner's code over the old state. It is confined to one scope; no other tenant or namespace is reached.
- **Shard groups are node-local.** `list_shard_groups` and `delete_shard_group` work on the group table of this node; `delete_shard_group` stops each shard actor of this node through the local actor factory and each shard of another node through that node's `DeleteActor` (the mechanism a failed create uses); a shard that cannot be stopped is logged and the group is removed anyway.
- **Actor quota is per node.** `node.actor_quota` caps the actors one tenant has registered on a node ([Security](security.md#actor-quota)); a shard group placed on several nodes is checked by each node for its own shards, so there is no cluster-wide total.

### Application shutdown

**Decision: every stop drains, and there is no per-application shutdown strategy.** Stopping an application (undeploy, node shutdown) stops its supervision tree, and each actor first closes its mailbox, handles what is already queued (up to 5 s, see [Eviction and passivation drain the victim first](#actors)) and only then terminates. `ApplicationSpec` has no `shutdown_strategy` and the node has no `ShutdownStrategy` enum or YAML key `shutdown_strategy`: a field that selected "immediate" would not be honoured, and a mode that skipped the drain would contradict the guarantee that a graceful stop never drops queued mail. Dropping work on purpose is still available per child through the supervisor's `ShutdownSpec::BrutalKill`. A release YAML that still carries `shutdown_strategy` fails to load with an "unknown field" error.

#### Shutdown time budget

**Decision: three nested limits, one deadline.** `Node::shutdown` (a SIGTERM/SIGINT or a programmatic call) runs one sequence under one `ShutdownBudget` (`crates/node/src/node/shutdown_budget.rs`) fixed when it starts. Every stage runs under `timeout_at` of a deadline derived from it and capped by the global one, so the stages never add up past the bound and a stage that finishes early leaves its time to the next.

| Setting | Where | Default | Effect |
|---------|-------|---------|--------|
| `shutdown.global_timeout_seconds` (`ShutdownConfig`) | release YAML | 30 | Hard bound of the whole shutdown. |
| `shutdown.grace_period_seconds` | release YAML | 25 | One budget for stopping the applications, counted from the start of that stage and capped by the global bound. |
| `shutdown.grpc_drain_timeout_seconds` | release YAML | 10 | Cap on waiting for in-flight requests after NOT_SERVING; ends as soon as none are in flight (see [In-flight requests](#in-flight-requests-and-the-drain)). |
| `shutdown_timeout_seconds` (`ApplicationSpec.shutdown_timeout`) | application entry in the release YAML (`app-config.toml` for WASM applications) | unset | Own limit of that application, for node shutdown and for undeploy alike (recorded at registration, whether the application is listed in the release or deployed through the API). Unset or 0 means no own limit: it gets what is left of the grace period (undeploy: the node's grace period). A larger value than the grace period is capped by it; a value above 3600 s is cut to 3600 s (`MAX_SHUTDOWN_TIMEOUT_SECONDS`); a negative one counts as unset. |

A missing `shutdown:` block, a missing key and a literal 0 all mean the default. The release loader rejects `grace_period_seconds` or `grpc_drain_timeout_seconds` above `global_timeout_seconds` and any value above 3600, naming the key. Lowering `global_timeout_seconds` below the default grace (25) therefore needs `grace_period_seconds` lowered with it. The defaults overlap on purpose (10 + 25 > 30): a drain that finds nothing in flight ends at once. A deliberate `drain + grace > global` and a grace period or application limit below 10 s are legal and logged as warnings at startup. `Node::shutdown(timeout)` uses `timeout` instead of `global_timeout_seconds` and lowers grace and drain to it.

| Stage | `stage` label | Work | Deadline |
|-------|---------------|------|----------|
| 0 | `prepare` | refuse new applications, stop the idle monitor and the stale-registration scan, close the workflow runner (no new executions, no recovery scan), take the initial counts | global |
| 1 | `quiesce` | NOT_SERVING (the node's shutdown flag; no waiting), stop the health evaluator, stop the listener (it stops accepting; open connections run on), stop reminders and the scheduler | global |
| 2 | `drain` | wait for the requests counted in flight | `drain`, capped by global minus the teardown reserve |
| 3 | `applications` | FIRST abort, join and release the node's workflow runs (`WorkflowRunner::stop_and_release`, inside the grace budget; scopes left unreleased count as a stage timeout), THEN stop the release's applications in reverse order, then every other running application (named from the manager's running keys), dependents before the applications they depend on ([Application dependencies](#application-dependencies)) | `grace`, capped by global minus the teardown reserve |
| 4 | `teardown` | unregister this node, close channels, log the final state | global |

**Decision: the last 2 s of the global bound are reserved for the teardown.** `TEARDOWN_RESERVE` (`shutdown_budget.rs`) is `min(2 s, global / 4)`: stages 2 and 3 end that much before the bound, so an application that hangs until its limit cannot take the time that unregistering the node and closing the channels need (a node that used the whole bound would stay registered and peers would read it as crashed until the heartbeat timeout). A small bound keeps most of its time for the applications and a zero bound has no reserve. Stages 0 and 1 keep the global deadline: they run before any slow work and cannot be cut short, so a hang there abandons the sequence (`result="forced"`, the node stays registered). Rejected: a fixed teardown timeout added on top of the bound (`Node::shutdown(timeout)` would exceed its caller's bound). A grace period above `global - reserve` is legal and warned about at startup.

**Decision: an explicit zero bound is zero, a huge bound is clamped.** `Node::shutdown(Duration::ZERO)` allows nothing to wait (every stage is cut, applications are named as not stopped, `forced`), while a configured `0` means the default (a YAML file that leaves a key out does not ask for no time). A bound that `tokio::time::Instant` cannot add (`Duration::MAX`) is clamped to one year (`MAX_GLOBAL_BOUND`) instead of panicking.

**Decision: quiesce stops the listener with the accept loop's graceful shutdown, after NOT_SERVING.** `signal_server_shutdown` completes the stop future of `http_serve::serve_connections` (hyper-util `GracefulShutdown`), so the port stops accepting once health says NOT_SERVING; connections already open, and the requests in them, run on while the drain stage waits for them through the in-flight counter. The serve future itself is dropped when the whole sequence ends, which bounds the wait for connections that never close (streams) by the global bound; dropping it aborts the connection tasks (a `JoinSet` of the accept loop), test `dropping_the_server_ends_connections_that_would_never_finish`. A signal does not close the listener by itself: it starts the sequence and quiesce does the rest. Rejected: closing the listener on the signal (the port closes before NOT_SERVING is published) and never closing it before the end (a draining node keeps accepting connections it will abort). The per-connection cost of the graceful mode is one watch registration; nothing is added per request.

Applications are stopped one after another. Each gets the smaller of its own limit and what is left of the grace period; an application that finishes early returns its time. One that exceeds its limit is abandoned and marked `Failed`, the next still stops. Applications reached after the grace period ended are not stopped; they are logged by name and returned as failures in the error (`name: not stopped, the grace period ended`). If the global bound passes (in `prepare`, `quiesce` or `teardown`, or at once for a zero bound), the node logs **one** summary (`stage`, `budget_ms`, `unfinished_applications`), skips the remaining stages (the node is not unregistered; peers drop it by heartbeat timeout like a crashed node) and returns an error that lists the unfinished applications. Whatever is still running is abandoned: there is no force-kill. Applications that the release config does not list are planned like the listed ones: after them, newest registered first, each in the tenant that registered it (`ApplicationManagerImpl::running_application_keys`, a read-only list of `(tenant, name)`), each with the limit it declared at registration (`ApplicationManagerImpl::declared_shutdown_timeout`, the same value undeploy uses; none declared means the rest of the grace period), and each named in the failure when the grace period ends before it is reached. Rejected alternatives: a fixed timeout per application, which let N slow applications run N times as long as the node's bound; and one `stop_running` call for the unlisted applications, which gave each the same duration and could report a cut-off pass only as a whole.

**Decision: one deadline flows from the caller down to the actors; no application, undeploy or node-shutdown caller adds a time constant of its own.** The limit a caller declares (the node's shutdown, undeploy, or the manager's cleanup after a failed start) is a hard upper bound: the manager keeps `force_stop_allowance(limit)` (a fifth of the limit, at most 5 s: 5 s of a 60 s limit, 2 s of 10 s, 20 ms of 100 ms; zero stays zero) for the application's own force-stop and hands `Application::stop(limit)` the rest, the graceful budget `limit - allowance`, which the application meets itself: it is turned into ONE deadline (counted from the call, so waiting for the application's own lock is part of it) that `Supervisor::shutdown_by(deadline)` shares over the whole tree. Each child waits for the smaller of its own shutdown timeout (unset: the supervisor's default, `MAX_GRACEFUL_STOP`, 40 s) and the time left to the deadline; child supervisors stop one after another on the same deadline, so N hung subtrees cost the limit once, not N times. A child still running at its deadline is force-stopped: its task is aborted and the registry teardown runs (unregistration, DOWN to monitors, EXIT to links), whatever the graceful budget was. The stop runs in a task the supervisor owns, so a caller that is cancelled or times out leaves every child stopped or force-stopped, never half-stopped. A stop task that panics (a fault in the supervisor or in registry teardown; an actor's own `terminate` panic is contained by the actor's teardown task and is not one) makes `shutdown_by` return `SupervisorError::ShutdownTaskFailed` once every other child is stopped; the first failure wins and a child supervisor's failure reaches the root. The error names a typed cause (`StopTaskFailure::{Panicked, Cancelled, SupervisorBusy}`, the last for a child supervisor still locked at its deadline) and has its own proto code `SUPERVISOR_ERROR_SHUTDOWN_TASK_FAILED`; it never carries the panic payload, which may hold a tenant's text. Rejected: logging it and returning `Ok`, which reported a failed stop as a clean one. The manager cancels the stop at the declared limit, so the application's force-stop (milliseconds) has the allowance after its graceful deadline, and an application that ignores its limit is cancelled at the limit and ends `Failed` (as with a Kubernetes termination grace period), never `Stopping`; the whole stop never takes longer than the declared limit. `WasmApplication` and `SpecApplication` pass the deadline to their root supervisor; the direct-stop fallback of `WasmApplication` only covers actors outside the tree and splits what is left equally (`per_actor_budget`, recomputed before each actor). Every limit is cut to `MAX_SHUTDOWN_TIMEOUT_SECONDS` (3600 s, `bounded_shutdown_limit`) before it is added to a clock, and a declared child or application timeout is converted by one function (`shutdown_limit`): negative or invalid is a configuration error (a child spec with one is refused by `add_child`), zero stays a brutal kill, larger values are clamped. Undeploy resolves its limit as the request's `timeout` if positive, else the application's declared `shutdown_timeout` (`ApplicationSettings.shutdown_timeout`, recorded at registration), else the node's configured grace period (`grace_period_seconds`), which the node hands to `ApplicationServiceImpl::new` when it builds the service; node shutdown uses the same declared value (`ApplicationManagerImpl::declared_shutdown_timeout`), so the two cannot disagree. Deliberate time constants that remain, each for a path without a caller limit: `FAILED_START_CLEANUP_TIMEOUT` (10 s, the `stop()` after a failed start: nobody is waiting with a limit), `ROLLBACK_STOP_TIMEOUT` (30 s per application) and `ROLLBACK_TOTAL_TIMEOUT` (60 s in all; each stop's limit is what the total leaves, capped by `ROLLBACK_STOP_TIMEOUT`, and its allowance lies inside that limit, so the total holds) for the rollback of a failed start, and `SHARD_STOP_TIMEOUT` (10 s, stopping shard actors of a group the service creates). The cleanup after a failed start is bounded by `FAILED_START_CLEANUP_TIMEOUT` as a whole and hands the application `FAILED_START_CLEANUP_TIMEOUT - force_stop_allowance` (8 s). Rejected: constants per layer, which could exceed or waste the limit the caller chose; a cancel at `limit + 5 s` after the application's graceful deadline (the real bound would be the declared limit plus 5 s, and an application that ignored its limit was left in an ambiguous `Stopping`); a `ServiceLocator` accessor for the grace period and a `NodeConfig` proto field (a new member or contract for one number the node already owns); reading the node-shutdown limit from the release spec (API-deployed applications are not in it).

**Decision: a `SpecApplication` runs its spec tree under a real `Supervisor`.** The root supervisor takes the spec's strategy and restart limits; each worker child is a supervisor child spec built from the proto `ChildSpec` (restart policy, backoff, shutdown timeout, facets) whose start function builds the unstarted actor through `ActorFactoryImpl::build_actor_from_spec` (the same scope, capacity, behavior-class and mailbox rules as a spawn, defined once) without its facets, so a restart rebuilds the child from its registered class. The supervisor is the only place that attaches a spec's facets (first start and every restart); a start function that attached them too would attach them twice on a restart. A `role: "supervisor"` child is a child `Supervisor` with its own strategy, restart policy and shutdown timeout; it is linked to its parent when added, so a nested supervisor whose budget is spent is restarted by the parent or escalates further up, and its events are forwarded to the parent (the spec has no field to filter them). A built actor whose id differs from the supervised child's id is refused: the registry entry and the supervision entry would otherwise name different actors. Only workers have actor ids in the application's spawned list. The tenant cap is checked once, in the build step; its refusal reaches `add_child` as `ActorLimitReached` (RESOURCE_EXHAUSTED) and stays typed; a failed or dropped start leaves the started children where `stop` finds them: a nested supervisor is attached to its parent while still empty and filled afterwards, so what starts below it belongs to the tree and the root's stop reaches it. `stop` shuts the tree down by the shared deadline (`LifecycleReport.tree_shutdown`) and then stops what the tree left through the actor factory, treating an actor that is already gone as stopped. A child that outlives the deadline is force-stopped by the tree, so a stop ends by the limit with nothing left running; the factory backstop runs only when the tree did not stop cleanly (after a clean tree stop a per-actor factory stop of an already-gone virtual actor could outlast the deadline the tree used up). A child with a `virtual_actor` facet runs eagerly under the supervisor, which owns its lifetime: every child's name-to-class definition is registered with the virtual actor manager at start, as for WASM applications, but lazy activation and idle passivation do not apply, so `activation_strategy: lazy` is refused with a `ConfigError`. Supervised children (spec and WASM alike) skip the actor factory's post-build steps (the facet manager's facet store and the Created/Starting/Activated lifecycle events): one shared start path in the supervisor would be the fix, and it is not built. The application reports `Unhealthy` once a child is gone for good (restart budget spent or replacement failed). `Supervisor::stop_tree` stops workers and child supervisors newest first across both kinds, so a spec `[sup(db), worker(api)]` stops `api` before `db`. A failed start leaves the tree where `stop` finds it, so the manager's rollback stops what started. Rejected: spawning the children through the actor factory without a supervisor (the spec's strategy, restart policy and shutdown timeout were silently ignored, a crashed child stayed down and the tree shutdown never ran); flattening nested supervisors into the root (ignores their own strategy and shutdown order); a `build` method on the `ActorFactory` trait (ten implementers for one caller).

**Decision: a supervisor stops its children one at a time, retries a replacement that fails to start inside the restart budget, latches a lost child where it happens and refuses duplicate children.** Children stop newest first across workers and child supervisors, each bounded by its own shutdown timeout and the shared deadline, so a child outlives the ones started after it that may depend on it; a stop task runs per child so a panic fails that child only. A replacement that cannot be started is another failure charged to the restart budget (the OTP model): the supervisor retries after the child's backoff (at least 100 ms) outside the restart turn and, once the budget is spent, emits `MaxRestartsExceeded` and escalates, instead of dropping the child at the first failed start. `Supervisor::failure()` is a watch set by the supervisor that loses a child for good and by every ancestor, so `SpecApplication::health_check` reads it directly and never depends on the bounded event channel. `add_child` and `add_supervisor_child` refuse an identity already supervised (`ConfigError`) and refuse any child once shutdown has begun, because either would run unowned. `remove_supervisor_child` waits for the nested supervisor up to its own shutdown deadline and reports `SupervisorBusy` instead of skipping the stop. Rejected: stopping a run of workers in parallel batches (adjacent dependent workers stop together) and reaping a child at its first failed restart (one transient start failure removed it for good).

**Decision: both application kinds build their tree with one assembly (`tree_assembly.rs`) and the manager fails an application whose tree lost a child for good.** `TreeAssembly` creates the root and nested supervisors, adds workers and nested supervisors in declaration order, records started actor ids as they start and maps refusals (`ActorLimitReached` stays typed); the only per-kind part is `WorkerSpecs::worker_spec`, how one declared worker becomes a supervisor child spec (`SpecApplication`: build from the behavior class; `WasmApplication`: build the WASM actor from the module). `WasmApplication` therefore supports nested `role: "supervisor"` children and the same up-front checks as a spec application (unique identities, depth and child limits from the node's `SupervisionLimits`, declared facet types the node provides). `Application::tree_failure()` (default `None`) returns the root supervisor's failure latch; the manager watches it while the application is `Running` and ends it `Failed` with `FailureCause::TreeFailed` (a stop that began first wins). A failed child supervisor is rebuilt from its declared specs by its parent (`rebuild_subtree`) before the failure escalates. What the manager does then is the application's `ApplicationSpec.restart_policy` (`max_restarts` within a sliding `window`, `backoff` between stop and start; window and backoff default to 60 s and 1 s, at most 3600 s, whole seconds, validated at registration): with budget left it stops the application and the applications running on it, waits the backoff and starts them together, dependencies first (a restart is taken from the budget before it begins, so two losses cannot both use the last slot; a stop that fails leaves the application `Failed` and starts nothing; the wait between stop and start ends with the node's shutdown, and an application waiting for its restart carries a pending marker that a stop, an unregister or a start of it clears, so none of those is followed by a start nobody asked for; a start that fails after the stop is retried inside the same budget after a doubling wait (`backoff` times 2 per failed start, at most 60 s) and ends `Failed` (`TreeFailed`) when no budget slot is left); without a policy or budget it marks the application `Failed` (`TreeFailed`, not restartable by hand) until it is redeployed. The stop of a restart uses the application's own `shutdown_timeout`, else 30 s (`TREE_RESTART_STOP_TIMEOUT`: no caller supplies a limit). The same three keys are read from the release YAML (`restart_policy:`) and from the WASM `app-config.toml` (`[restart_policy]`, see [wasm-deployment](wasm-deployment.md)). Rejected: restarting only the failed subtree inside the application (the tree already does that with its own budgets), and a fixed built-in budget (not configurable). A failed actor stop is "already gone" by the typed `ActorRegistryError::ActorNotFound`, never by message text. Rejected: a second copy of the tree code in `WasmApplication` (two copies diverge: one lacks nested supervisors and shape checks); a trait member per kind for building the whole tree (the two differ in one step).

**Decision: a child whose declared facet cannot be created or attached fails, the whole tree shape is checked before anything starts, and a group restart stops healthy siblings gracefully.** `create_facets_from_proto` fails on the first facet that cannot be built and the supervisor detaches the facets already attached, so `add_child`/`start_child` return `SupervisorError::FacetFailed` (proto `SUPERVISOR_ERROR_FACET_FAILED`) and a replacement that cannot get its facets is another charged failure; a child never runs without a facet its spec declared. A deploy first runs `validate_tree_shape` (unique identities, depth and child count within `node.supervision_limits`, iterative so a hostile nesting cannot overflow the stack), then the static spec validation, then `validate_declared_facets` against the node's facet registry, so a deploy naming an unknown facet type fails before any child starts. Supervisor ids are typed (`ActorId`) and a nested supervisor holds its parent weakly, so a dropped tree is freed. In one-for-all/rest-for-one the failed child is already gone and is only retired, but every healthy sibling is stopped through its own shutdown path within its own timeout (terminate hooks, mailbox drain) before it is started again, as a supervisor shutdown does. A virtual-actor definition the manager refuses fails the deploy instead of only logging.

**Decision: building and spawning an actor fails with a typed `ActorFactoryError`.** `ActorFactory::spawn_actor`, `stop_actor` and `activate_virtual_actor` return `ClassNotRegistered`, `LimitReached`, `ScopeViolation`, `NotFound` or `Other` (service-traits) instead of a boxed error, so no caller classifies by downcasting or by message text. The supervisor start function carries the kind through `ActorError` to `SupervisorError::ActorLimitReached` (proto `SUPERVISOR_ERROR_CHILD_START_FAILED`) and `ActorClassNotRegistered` (proto `SUPERVISOR_ERROR_CLASS_NOT_REGISTERED`), on a first start and on a restart (the restart event carries a fixed reason). A deploy answers RESOURCE_EXHAUSTED for the cap and INVALID_ARGUMENT (`ApplicationError::ConfigError` naming the child and the class) for a class nobody registered; the actor service answers RESOURCE_EXHAUSTED, FAILED_PRECONDITION, PERMISSION_DENIED and NOT_FOUND for the other kinds and hides the text of `Other`. The tenant cap is checked once, inside the build step, so a cap race does not surface as a generic spawn failure. Rejected: downcasting the boxed error at each call site (a hidden contract that breaks when a layer wraps the error).
**Decision: a group restart's retire phase has one shared deadline, a backoff wait ends with the shutdown, and the reference `add_child` returns follows restarts.** The stop of the old generation of a one-for-all/rest-for-one restart runs within one `RETIRE_PHASE_TIMEOUT` (15 s) however many members it has: with only a per-member bound, N members with stuck teardowns held the restart turn (and every other failure of that supervisor) for N times 10 s. Each restart also records how long it held the turn (`plexspaces_supervisor_restart_turn_seconds`, [metrics](metrics.md)). A restart waiting out its exponential backoff, or the delay before retrying a failed replacement, selects on the supervisor's shutdown signal (a `watch` the stop sets, also read by `add_child`, before the start and again under the children lock after it, to refuse late children: a child whose start outlasts a shutdown is stopped, not left unowned), so a one-hour backoff neither delays the stop nor keeps the tree alive. `add_child` returns a registry-routed `ActorRef`, not one bound to the first mailbox: a restart replaces the mailbox, and a bound reference would accept messages into a dead one; in-memory mail queued at the crash is lost, durable mail is redelivered. A tree that fails to initialize returns its own error variant (limit, config, spawn) with the child named in the text, not a generic startup failure that hides the variant the deploy answer is chosen from; a leftover tree from a failed start is stopped when a new root is installed, and actors still running after the deadline are reported as one entry with their count. `list_worker_node_ids` (Rust SDK) reads every registry page with the caller's page size, and its spawn call carries the caller's tenant and namespace as gRPC metadata (`scoped_request`) so the peer authorizes the spawn against the real caller. `SupervisorEvent`s are delivered only inside one application's tree (`subscribe_supervisor_events`, one tenant); no service forwards them across applications or tenants, because their reasons can carry a crashed actor's text.

**Decision: `Node::shutdown` runs once, in a task the node owns.** A signal and a programmatic call both end in `shutdown_once`: the first starts the sequence in a spawned task (a second task supervises it, so a panic is stored as an error for every caller), and every caller, the first included, only waits on a `watch` channel (`ShutdownState`: not started, running, done) for the stored result. Cancelling a caller (a dropped gRPC handler, the CLI's timeout) therefore never cancels, repeats or skips a stage. Rejected: running the sequence as the initializer of a `OnceCell` (the first caller's cancellation dropped the sequence in the middle of a stage and the next caller re-ran it from stage 0) and a mutex around it (callers queue behind it, a panic poisons it). Cost: one watch-channel send and one task per node lifetime, nothing per request. Metrics: `plexspaces_node_shutdown_stage_duration_seconds{stage}`, `plexspaces_node_shutdown_stage_timeouts_total{stage}` (the stage was cut off by its deadline, the drain reached its cap with requests still in flight, or an application used its limit or was not reached; a stage that only finished at its deadline is not counted) and `plexspaces_node_shutdown_total{result}` (`completed`: all stages ran, even when an application failed; `forced`: the global bound ended it); see [Metrics](metrics.md). Read-only accessors for a process that hosts the node: `Node::configured_shutdown_timeout()` (the normalized global bound) and `Node::shutdown_result()` (`None` until the shutdown finished).

#### Node readiness

**Decision: `Node::wait_ready()` is a deterministic signal the node sets itself.** The node owns a `tokio::sync::watch` channel of its own (`startup_state` in `crates/node/src/node/readiness.rs`: `Starting`, `Ready`, `Ended(reason)`). `Node::start` flips it to `Ready` right before the serve future is awaited, i.e. when the single-port gRPC/HTTP listener and the optional blob HTTP listener are bound (the kernel queues connections from then on), every gRPC service is registered and startup is complete. `wait_ready()` resolves on `Ready` and returns `NodeError::NotReady(reason)` when startup fails (`startup failed: ...`), when `start` ends or is cancelled before serving (a drop guard sets `Ended`, so an aborted or panicked start task releases the waiters too), or when a shutdown began before the node was ready. It never waits for a node that will not become ready, any number of callers may wait, a late caller gets the stored answer, and a node that became ready stays ready for later callers (readiness is a fact; a later shutdown does not undo it). Cost: one watch-channel send per node lifetime, nothing per request.

Rejected alternatives: (1) a fixed 200 ms pause after spawning `start` (the previous CLI behaviour: a guess that printed "started" for a node that had failed and was too short on a slow machine); (2) polling the port or the health probe (a timing loop; an accepting port says nothing about a failed start); (3) a variant of `shutdown_state` (startup and shutdown are two lifecycles that overlap, so one state machine needs combined states and each rule twice; `wait_ready` waits on both channels instead).

**Decision: a shutdown requested while the node is starting cancels the startup.** `Node::start` races the startup phase against "a shutdown has begun" (biased towards the shutdown); when the shutdown wins, the startup future is dropped at its next `.await`, `start` waits for the shutdown to finish and returns `Ok(())` without serving, and `wait_ready` reports `NotReady`. No new API is involved: the existing single-flight shutdown state is the request. Residual risk, accepted: the startup step running at that moment completes first (it is not interrupted in the middle of a poll), and a background task spawned by that step can start just after the shutdown stopped that kind of task; the process exit removes it, and an embedder that keeps the process alive after a shutdown during startup should not reuse the node. Rejected: finishing the startup before honouring the shutdown (the node initialized until it served and then stopped), and a rollback for every startup step (a second teardown path next to the shutdown stages).

**CLI.** `plexspaces start` logs "Node started successfully" when `wait_ready()` resolves; the wait runs next to the node task and the stop signals and never gates them. A signal before the node is ready still makes the CLI call the single-flight `Node::shutdown` once (see [CLI](cli.md)), and with the cancellation above the node now stops without serving, so the exit is clean.

#### In-flight requests and the drain

**Decision: one atomic counter, fed by one layer on the final router, counting handlers.** `PlexSpacesHealthReporter::in_flight_requests()` is an `InFlightRequests` (`crates/actor/src/health/service/in_flight.rs`): an atomic count with a guard (`begin()`), woken to waiters when it reaches zero. `Node::start` wraps the final axum router with `count_in_flight_requests` (`crates/node/src/node/in_flight_layer.rs`). That router already carries the gRPC services (behind the authentication guard), the HTTP routes and CORS on the single port, so one outermost layer sees every request, and it costs two atomic operations per request and no lock (axum's `from_fn` boxes one future per request, as the authentication layer does). The same count is the queue depth readiness input (`total_queue_depth`, `queue_depth_threshold`). Ordering: `begin()` is a `Relaxed` add (the count publishes no data), the guard's drop is one `Release` subtraction and the drain reads with `Acquire`; `notify_waiters` takes no lock while nobody waits, so a request costs two atomics and an `Arc` clone and nothing else. Rejected: reporting the count to the reporter per request (a write lock and a possible publish per request, plus a second counter to keep equal; the reporter has no such API).

**What counts: a request is in flight while its handler runs, not while its response body is sent.** The guard lives in the future that produces the response, and a cancelled or failed request drops it. Long-lived streams therefore never hold the drain, and no method list has to be kept in step: a server-streaming or bidirectional gRPC handler returns its response stream as soon as it is set up (`Health/Watch`, `ActorService/StreamMessages`, `NodeService/StreamConnectedNodes`, `BlobService/DownloadBlob`, the other `returns (stream ...)` methods), a WebSocket upgrade (`ws_routes`) answers `101` before its socket task starts, there is no SSE route, and no proto method is client-streaming. The source of truth is therefore the shape of the handlers, not a table; a new client-streaming method would count while it reads its input. The cost: a large unary response still being written when the drain ends is not waited for. The authentication layer keeps its own list of streaming methods for a different purpose (ending a stream at its token's expiry, `grpc_auth.rs`). Rejected: counting until the body ends with an exclusion list of streaming methods (a body wrapper per request, and an unlisted new streaming method would hold every shutdown for the full drain cap).

**Decision: `SystemService.Shutdown` starts the full node shutdown in the background and answers "accepted"; `BeginShutdown` stays drain-only.** `Shutdown` calls `NodeShutdown::shutdown_in_background`, which joins the single-flight `Node::shutdown` (`Node::start_shutdown`, the same entry a signal uses, with the limits of the release config), and returns at once with `ShutdownResponse { accepted: true, message: "Shutdown accepted; ..." }`. The message says whether this call started the sequence or one was already in progress or finished; a second call is accepted too and starts nothing. `accepted` says nothing about the outcome: callers follow `GetShutdownStatus` or the health status (NOT_SERVING). `ShutdownRequest` carries only `request_id` and `reason`: a per-call timeout would be a hidden way around the operator's budget, so the release config's `shutdown` budget (global / grace / drain) is the single source of limits. Rejected: honouring the fields (a caller could lengthen the bound past the pod's `terminationGracePeriodSeconds` or shorten it below the grace the applications need) and keeping them as ignored "records". The counter `plexspaces_node_shutdown_requests_total` has no `graceful` label. `BeginShutdown` only publishes NOT_SERVING and drains requests through the health reporter and never calls the node. The SystemOnly policy row of `Shutdown` is unchanged, so a tenant admin gets PERMISSION_DENIED before the handler runs. Why not wait in the handler: the sequence closes the listener and the connection the request arrived on, so a waiting handler could not report the outcome and the shutdown would depend on the caller's connection; fire-and-forget is also what Envoy's `/quitquitquit` and Consul's `leave` do. Cost: one lock round trip of the shutdown watch channel per call and, for the first call only, one spawned task; nothing on the request hot path.

**Decision: the service reaches the node through the trait `NodeShutdown` (`plexspaces-service-traits`, `fn shutdown_in_background(&self) -> bool`).** `plexspaces-services` is below `plexspaces-node`, so it cannot name `Node`; both depend on `plexspaces-service-traits`, so the trait adds no cycle (dependency inversion) and gives the service one capability instead of the node. `Node` implements it (`node/traits.rs`) and is passed to `SystemServiceImpl::new` at `create_grpc_services`; the node does not own the gRPC services, so the clone forms no reference cycle. The `bool` is "this call started the sequence". Rejected: an injected `Arc<dyn Fn()>` (same wiring, but the capability is unnamed and undocumented), a `ServiceLocator` accessor (every locator implementation and mock grows it), a method on `ApplicationNode` (ties application lifecycle to node shutdown and touches every mock), and the health reporter's shutdown hook (it fires on `BeginShutdown` too, which must stay drain-only).

**Wire contract.** `ShutdownRequest` carries `request_id` (1) and `reason` (2); it has no `graceful` or `timeout` field, because the sequence is always the graceful one and its limits come from the `shutdown` section of the node's release configuration. `ShutdownResponse` carries `request_id` (1), `accepted` (2: the sequence was started by this call or was already running or done) and `message` (3). The generated Python, TypeScript and Go models and `docs/openapi.json` follow the proto; no SDK has a hand-written codec for these messages.

**Exception: `SystemService.BeginShutdown` is not counted.** It calls the reporter's drain itself; counted, it would wait for its own request until the timeout. `Shutdown` does not wait, so it is counted like any request.

**Quiesce and drain are separate calls.** Stage 1 only flips the status (`enter_shutdown`: NOT_SERVING once, the shutdown hook once); stage 2 only waits (`drain_requests`), so the drain is logged once with its real wait and a zero-length drain is never logged as a timeout. `begin_shutdown` (the `SystemService` RPCs, tests) is `enter_shutdown` followed by `drain_requests`. The drain returns as soon as the count is zero; a request that never completes holds it until `min(grpc_drain_timeout_seconds, what is left of the global bound)`, the `drain` stage then counts a timeout and the later stages still run. Publishing a queue depth threshold crossing is left to the next evaluator run (about every 5 s) because the guard drops synchronously; the probes read the live count.

#### Application dependencies

`ApplicationSpec.dependencies` names applications of the same tenant that must run before the application. `ApplicationManagerImpl` (`crates/application/src/application_manager/dependencies.rs`, ordering in `dependency_graph.rs`) honours them for every start and stop, so deploys through the service, the node's release auto-start and shutdown obey one rule. Applications are keyed by `(tenant, name)` and a dependency name is resolved inside the dependent's tenant: another tenant's application of that name never satisfies it, is never started for it and is never stopped by its cascade.

- **Start.** `start(ctx, name)` and the batch call `start_many(targets)` walk the dependencies depth first from the requested applications and get a start order, dependencies first, ties in declaration order. The requested applications are split into dependency groups (see "Dependency groups" below) and every group is validated before it starts: a dependency cycle is `ApplicationError::DependencyCycle(path)` (the path names the cycle, for example `b -> c -> b`), a name that is not registered for the tenant is `MissingDependency { application, dependency }`; the group with the problem starts nothing and the healthy groups start. Dependencies that already run are left alone; dependencies that are registered but not running (`Created`, `Stopped` or `Failed`) are started. A start may begin from `Created` and `Stopped`, and from `Failed` only after a start that failed with a successful cleanup (see "Why an application is Failed"); it is refused from `Running`, `Starting` and `Stopping` (`InvalidState`) and from any other `Failed` (`NotRestartable { cause }`). So a rollback is a real rollback and a cascade-stopped dependent or an undeployed dependency can start again. The applications start one at a time; a dependent starts only after each of its dependencies is `Running` (its `start()` returned `Ok`, within the application's start timeout). The claim that moves an application to `Starting` re-checks its dependencies under the table lock, so a dependency stopped by a concurrent call after planning fails the dependent with `DependencyFailed` naming the dependency and its state.
- **Unregister.** `unregister` is refused with `InvalidState { state, expected: Stopped }` while the application is `Running`, `Starting` or `Stopping` (typed, so a gRPC caller gets the invalid-state code and not a generic failure); `Created`, `Stopped` and `Failed` may be unregistered.
- **`start_many` versus `start`.** `start_many` returns a `StartReport` with one typed outcome per application (`Started`, `SkippedRunning`, `Failed(cause)`, `RolledBack`, `RollbackFailed(reason)`, `NotAttempted(InvalidGroup | GroupFailed | ShuttingDown)`), grouped by dependency group; it skips a target that is already `Running` (it counts as satisfied) and waits, like for a dependency, for a target another batch is starting. A single `start` keeps returning its own error (`StartReport::into_single_result`) and refuses a running application (`InvalidState`).
- **Start timeout.** `ApplicationSpec.start_timeout` (release YAML `start_timeout_seconds`) limits one start; unset or 0 means `DEFAULT_START_TIMEOUT` (60 s); a negative value or one above `MAX_START_TIMEOUT` (3600 s) is a `ConfigError` when the application is registered. It applies to every start, plain starts included. When a start fails or times out the manager calls a best-effort `stop()` of that application (at most 10 s, its result only logged) so nothing the half-finished start created leaks, then marks it `Failed`; applications must accept `stop()` after a failed `start()`. The WASM `app-config.toml` reads `start_timeout_seconds` too (it reads no `shutdown_timeout`).
- **Batches are owned by the manager.** `start`, `start_many` and `stop` run their whole batch (plan, dependencies, rollback or cascade) in a task spawned by the manager; the caller awaits the result. A caller that is dropped or times out neither leaves a half-started batch nor skips the rollback or the cascade, and a panic in the task (an application panicking in `start()`) is returned as an error and leaves the application `Failed`. The same pattern as `Node::shutdown`.
- **Concurrent starts sharing a dependency.** A non-root plan entry that is already `Running` is success (and is not rolled back by the batch that did not start it); one that is `Starting` is awaited, bounded by its start timeout, through a change counter bumped when a start or stop settles (no polling); one that ends `Failed` or `Stopped` fails the waiting batch with `DependencyFailed`.
- **Rollback.** If an application fails, times out (`StartTimeout`) or is cancelled by shutdown, the applications this call started IN ITS DEPENDENCY GROUP are stopped again, last started first (30 s each, 60 s in all); other groups and other tenants are untouched. The failed one is cleaned up and `Failed`, those of its group not reached are `NotAttempted`, and a single `start` returns `StartAborted { application, cause, rolled_back, rollback_failed }` naming the failing application. `rollback_failed` lists started applications whose rollback stop failed, timed out, was refused because another batch's dependent is up, or was not attempted because the 60 s budget was used up: they may still be running. A start that covers one application returns its own error unchanged.
- **Stop.** `stop(ctx, name, timeout)` cascades: the running (or starting) applications that depend on the application, directly or through others, are stopped first, each before the applications it depends on, then the application itself. It returns the names it stopped, in order, so the caller sees the cascade (`UndeployApplicationResponse.stopped_applications` carries it; the dependents stay registered and `Stopped`). If one of them fails or times out, the cascade stops there with `StopAborted { application, cause, stopped }`: nothing is stopped under a dependent that is still up. A stop that covers one application returns its own error. The `timeout` applies to each application. The claim that moves an application to `Stopping` fails with `DependencyFailed` if a dependent is `Starting`, `Running` or `Stopping`, the mirror of the start check: a dependent that started after the cascade was planned keeps its dependency running, and a rollback never pulls a dependency out from under another batch.
- **Node shutdown** uses the same `stop`. The node builds its plan as before (the release in reverse, then the other running applications newest first, each with its own limit) and calls `ApplicationManagerImpl::order_for_stop`, which moves every application behind the applications that depend on it and keeps the rest of the order; every running application is in the plan, so each dependent is normally its own step with its own limit and is named if the grace period ends before it; the manager's cascade is the safety net for a dependent that started after the plan was built, which is then stopped under the limit of the step it triggered, and a timeout of such a dependent still counts as a stage timeout and is named. `stop_all`, `stop_running` and `running_application_keys` use the same order. Applications the release does not list stay planned by name.
- **Release auto-start** passes the enabled, registered `auto_start` applications of the release to one `start_many`. All-or-nothing applies to each dependency group, not to the batch: a dependency cycle, a missing dependency or a failing application affects only its group (the group starts nothing or is rolled back), and every other group starts. Each failure is logged with the failing application and its cause; the node keeps booting. An application that is already running counts as satisfied. A registered dependency that is not `auto_start` is started because something needs it. Rejected alternative: starting the applications one by one in release order and logging each failure (it ignores dependencies and lets an application run against one that failed). The `release_spec` read guard is held only while the batch is collected, not while it starts.
- **Apps-directory loader (WASM).** `deploy_all_from_directory` works in two phases: it registers every application found (`ApplicationServiceImpl::register_wasm_deployment`, same validation and registration as the deploy RPC but no start), then starts all of them in one `start_many` (`start_registered`), the path release auto-start uses. The order of the directory does not matter. An application that fails to register takes only its dependency group out of the start set (`NotAttempted`, with the registration failure as the reason); a cycle or missing dependency does the same for its group; every other group starts. The run returns a per-application `LoaderReport` (no dropped list), counts each outcome in `plexspaces_node_wasm_apps_loader_apps_total{tenant_id,namespace,outcome}` and, when applications are not running, makes the node report degraded health (see "Loader partial failure"). A second run is idempotent: an application that is already registered is a start candidate (a running one is `SkippedRunning`), not skipped silently and not registered twice. `app-config.toml` reads `dependencies = [...]`, and the file saved for API deployments keeps them.

**Decision: ordering lives in the manager, not in the node's release loop.** Applications deployed through the API, auto-started from a release and stopped at shutdown then share one rule and one implementation. Rejected: ordering in the node only (a deploy through the service would bypass it) and a separate name-keyed dependency controller (it would sit beside the manager and ignore tenants; the dependency tests drive the manager calls directly, in `application_manager/tests/dependencies.rs`).

**Decision: one depth-first walk, iterative, generic over the item type** (`post_order`): along "depends on" it gives the start order and finds cycles, along "is depended on by" the stop order. It visits roots and edges in the order given, so the result is deterministic and follows the caller's preference, touches only the applications reachable from the request (Kahn's algorithm over the whole table would touch every tenant's applications and gives an arbitrary order among independent ones), and uses no recursion, so a long chain cannot exhaust the stack. A cycle among running applications cannot occur (a start refuses it); should the stop walk meet one, it logs it and stops in the given order, because shutdown must always make progress.

**Decision: independent applications start sequentially.** Starting independent branches concurrently would save boot time, but the rollback order and which application "failed first" would depend on scheduling. A start is a boot or deploy path, not a request path. Rejected for now; it can be added behind the same plan.

**Decision: a stop cascades instead of refusing.** Stopping a database application stops the services using it rather than leaving them running against a dead dependency, and `undeploy` needs no second round trip. Rejected: refusing with an error that names the dependents. `UndeployApplicationResponse.stopped_applications` lists the cascaded applications, so a client sees what an undeploy took down.

**Decision: the start limit is per application, with a named default** (`ApplicationSpec.start_timeout`, field 16, same `Duration` convention as `shutdown_timeout`; default `DEFAULT_START_TIMEOUT`, maximum `MAX_START_TIMEOUT`, validated at registration). A start that never returns would hold every dependent and the node's boot forever, and a fast service and a large WASM module need different limits. It applies to every start, including a plain start. Rejected: one global constant (it cannot fit both).

**Decision: a start may begin from `Created`, `Stopped`, and `Failed` only after a start that cleaned up.** Otherwise a rollback would leave applications that can never start again, and a cascade or an undeploy of a dependency would permanently disable its dependents. A `Failed` application that failed in any other way may still hold resources, so it is not started again by itself ("Why an application is Failed"). Rejected: restarting every `Failed` application (it would start a second instance next to a half-stopped first) and a restart only through unregister and register.

**Decision: a failed or timed-out start is followed by a bounded best-effort `stop()`.** The half-finished start may have spawned actors or registrations; leaving them until an explicit undeploy leaks them. Rejected: marking `Failed` only. The stop is idempotent by contract and its failure is only logged, so it never hides the start's error.

**Decision: the manager owns the batch.** See "Batches are owned by the manager". Rejected: running the batch in the caller's future with drop guards (a drop cannot roll back, because rolling back awaits).

**Decision: the start and stop claims check the graph under the table lock** (dependencies `Running` for a start, no live dependent for a stop), and a start that finds a dependency `Starting` waits for it. Rejected: aborting and rolling back because a concurrent batch won the claim of a shared dependency (a spurious failure of two healthy batches), and trusting the plan (it is stale the moment the lock is released). Cost: the stop check scans the table, linear per stop and quadratic over a shutdown of N applications; a per-application dependent counter was rejected because every transition of every dependent would have to maintain it.

**Decision: one accessor, `Application::settings() -> ApplicationSettings<'_>`**, a small borrowed struct (`dependencies`, `start_timeout`, `shutdown_timeout`, `restart_policy`) built from the `ApplicationSpec` by `SpecApplication` and `WasmApplication` (an application without a spec returns the default: no dependencies, the default start limit, no own stop limit). The manager reads it once at registration into its table (like `version`), so planning never waits for an application's own lock. A new setting is a field of the struct, not a new method on every implementation. Rejected: a trait method per setting, and the manager downcasting to the two concrete types, or a second registration argument (every registration path would have to pass what the application already knows).

Cost: planning is one pass under the table's read lock, linear in the applications reachable from the request (a stop builds the reverse index of the running applications, linear in the table); nothing runs on a request path and no lock is held across an `await`.

#### Dependency groups

**Decision: rollback and validation are per dependency group.** A batch is split into connected groups: applications linked by dependency edges (a requested application, what it depends on, and any requested application sharing one of those), always inside one tenant (`connected_groups`, union-find over the edges). Each group is validated on its own and is all-or-nothing: a failure rolls back only the applications THIS group started, last started first; independent groups and other tenants keep running, and a group with a cycle or a missing dependency is reported (`GroupReport.invalid` names the cycle path or the missing pair) without stopping the healthy ones. Within a group a dependent must not run without its dependency, which is why a group stays all-or-nothing. Groups start sequentially in the order of their first requested application (concurrent groups would make logs and failures depend on scheduling on a boot path). Rejected: all-or-nothing for the whole batch (one broken application would stop every healthy one) and no rollback (a dependent running against a failed dependency).

#### Why an application is Failed

`FailureCause` is recorded with the state: `StartFailed` (the start failed or timed out and the cleanup `stop()` succeeded: restartable), `CleanupFailed` (the cleanup failed or timed out), `StopFailed`, `Abandoned` (a panic in the application or its task), `TreeFailed` (the supervision tree of a running application lost a child for good and no restart budget was left). Only `StartFailed` is started again by itself, also as a dependency; any other cause returns `NotRestartable { application, cause }` (as the cause inside `StartAborted` for a dependency). A waiter that finds a dependency it was waiting for `Failed` gets `DependencyFailed` and never retries the start itself.

#### Shutdown interaction

Once `request_shutdown` is called the claim of a start fails with `ShuttingDown`, groups not yet started are `NotAttempted(ShuttingDown)`, and a start in flight is cancelled: its application gets the cleanup `stop()` and ends `Failed` (`StartFailed`, restartable), and its group rolls back what it started. Node shutdown requests this in stage 0 and, at the beginning of the applications stage, waits for the batches in flight (`wait_for_batches`, within the grace period) before it plans the stops, so what a cancelled batch left running is stopped by the normal pass. Worst case of a batch without shutdown: for each of n applications its start limit plus the 10 s cleanup, then at most 60 s of rollback (n x (limit + 10) + 60 s); after shutdown is requested a batch ends within one cleanup and one rollback (about 70 s), longer than the default 25 s grace, so the node waits only as long as its grace allows and the batch task finishes in the background: it can start nothing new. Rejected: letting batches run to completion during shutdown (a start of minutes would hold the node past its bound) and dropping the batch future (no cleanup, no rollback).

#### Other bounds and gaps

- The application's own lock is part of the start and stop bound (`timeout_at` covers acquiring it). During a start the lock is held up to the start timeout (at most 3600 s): `with_application` of THAT application waits for it, the table and other applications do not. `health_check` is bounded at 5 s, lock wait included, and answers Unhealthy on expiry: a probe that hangs must not hold the lock and fail a later stop of a live application.
- A panic inside the batch code (not only inside an application) still rolls back what the panicking group started. `start_many` then returns the partial `StartReport`: the groups that finished, the panicking group's applications as `RolledBack`/`RollbackFailed`, and `abnormal` set to a description (the applications of later groups have no entry). A single `start` turns `abnormal` into `ApplicationError::Other`. The in-flight batch counter is released whatever happens. The batch runs in two tasks for this: the group task and the owned task that rolls back after a `JoinError`; the finished groups live in state shared between them.
- A running application that was not requested joins no group (two requested applications sharing a running dependency are separate groups, and an invalid group does not list it); ordering still lists it, as a leaf, so the report says it was already running.
- Time bound of a whole batch: the groups are started one after the other, so the worst case is the SUM over groups of n x (start limit + 10 s cleanup) + 60 s of rollback each, not the figure of one group. Consequence, stated on purpose: a slow or failing group delays the groups after it, including those of other tenants (head-of-line blocking at boot or deploy). Rejected: starting independent groups concurrently (failure order and logs would depend on scheduling).
- `unregister` removes the instance from the table under one write lock together with the state check, before it touches the object registry, and puts the instance back if the registry fails.
- Known gap: `register` writes the object-registry entry before the final duplicate check under the table lock, so two racing registrations of one name both write the (identical) entry before one is refused.

#### Loader partial failure

The apps-directory loader never fails the directory for one application. It reports every application (`LoaderReport`), counts outcomes in `plexspaces_node_wasm_apps_loader_apps_total` (labels `tenant_id`, `namespace`, `outcome` only; [metrics](metrics.md)) and, when any application is not running, the node reports DEGRADED health through the health reporter it already owns: a non-critical readiness checker named `wasm-apps-loader` fails with a COUNT only (`N application(s) not running`). Privacy decision: the message is read by probes that may be unauthenticated, so it carries no application, tenant or cause text (paths, module details, another tenant's error text); names and causes are in the logs. A failed or panicked loader run reports a fixed text. The loader task is supervised, so a panic in it is also recorded as degraded health and logged; without a health reporter the node logs at error level that the degraded state cannot be surfaced. Readiness stays true, so one broken application does not take a healthy node out of rotation. Rejected: failing readiness, and a new method on the reporter. The reporter caches dependency results for its probe age, so the degraded state appears at the next refresh.

#### Deploy status codes and request validation

A failed start returns one gRPC code through one mapping (`start_error_status`), whatever the deploy path: a dependency cycle, a missing dependency or an invalid setting is `INVALID_ARGUMENT`; a dependency that is not running, an application that may not be started again or one in the wrong state is `FAILED_PRECONDITION`; a node that is shutting down is `UNAVAILABLE`; a timeout is `DEADLINE_EXCEEDED`; an unknown application is `NOT_FOUND`; a name that is already registered is `ALREADY_EXISTS`; a child refused by the tenant's actor cap is `RESOURCE_EXHAUSTED`; the rest is `INTERNAL`. A failed batch (`StartAborted`) takes the code of its cause and names the failing application in the message. `ApplicationError::code()` is the application's proto code and has none of these distinctions, so it is not reused. `DeployApplication` also validates `dependencies` (at most 64 valid application names of at most 128 bytes) before the module is deployed. In `app-config.toml` a `dependencies` that is not an array of strings, or a `start_timeout_seconds` that is not a non-negative integer, is a load error naming the application and the key, not a silently dropped value.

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

### HTTP deploy routes

The HTTP deploy routes (`crates/node/src/http_routes/deploy_routes.rs`) accept a zip of a module, its `app-config.toml` and static files. Decisions:

- **Decompressed cap = upload limit (200 MiB).** An archive that is accepted at all can at most be stored uncompressed. Deflate reaches about 1000:1, so a larger cap let one upload demand hundreds of MiB per request. Rejected: a 500 MiB cap, above anything a legitimate application needs.
- **The cap is charged with the bytes actually inflated, never the declared sizes.** The zip crate does not stop inflating at the declared size, so a header that understates its entry would let every entry inflate to the per-entry limit while the running total stayed near zero (`static_files` keeps every buffer). Each read stops one byte past the remaining budget; the declared size is still checked first as an early exit. Unused entries are never inflated, but their names are still checked for traversal. Rejected: trusting the declared sizes and bounding only each entry (memory = entries x per-entry limit).
- **Entry buffers are allocated up front** by `entry_buffer_capacity` (declared size plus one, never above the remaining budget plus one): an honest header costs one exact allocation and a lying one is capped before it grows. Held memory is the cap plus allocator slack, not the cap alone. Rejected: a growing `Vec::new()`, whose doubling retained up to twice the bytes charged.
- **Entry count is checked from the central directory** (`MAX_ZIP_ENTRIES`) before any entry is read, because every entry costs a header parse and a name allocation even when never inflated. Rejected: counting while iterating.
- **`app-config.toml` has the 1 MiB limit of `load_app_spec_file`**, so one file is accepted or refused alike on every deploy path; a declared size over it is refused before anything is inflated. Rejected: the 200 MiB cap plus a size check after inflating, which parsed and held up to 200 MiB of TOML.
- **At most 4 deploys past the upload at once** (`MAX_CONCURRENT_DEPLOY_UNPACKS`): each holds its zip plus its unpacked files, so the limit bounds that memory; a request that finds no free slot is answered `503` with `Retry-After` immediately instead of queuing behind long inflates. The permit is an owned one kept until the whole deploy ends (`hold_slot_while`), because the unpacked buffers live through registration and the deploy call. Rejected: a `tower` limit layer (the features are not enabled for this crate), a limiter field on `DeployRouteState`, and moving the permit into the unpack closure (it freed the slot while the buffers were still held).
- **One `ApplicationServiceImpl` per node**, shared by the gRPC server and these routes, so the per-tenant metric-label bound counts every transport. Rejected: a second instance for HTTP (doubles the bound and a construction site).
- **Authorization comes from the gRPC policy table** through the shared gate (`policy_gate`), so the HTTP and gRPC entry points cannot drift. Rejected: a hard-coded `is_admin` test in the routes.
- **Static mounts are claimed atomically** (`claim_static_mount`): the conflict check and the insert share one write lock, so two tenants deploying the same id at once cannot both pass; the read-only check before the files are written only fails early.

### HTTP Request Handling

**AskReply Requests**:
1. Route `GET /api/v1/actors/{namespace}/{actor_type}` and `GET|POST|PUT /api/v1/actors/{namespace}/{actor_type}/ask` to `AskReply`
2. For `GET`, convert query parameters to a JSON payload
3. For `POST` and `PUT`, pass the request body through as payload
4. Set `message.uri_path` and `message.uri_method` from the HTTP request
5. Call `actor_ref.ask(&ctx, message, timeout)`
6. Return the actor reply in the HTTP response

**SendMessage Requests**:
1. Route `POST|PUT /api/v1/actors/{namespace}/{actor_type}` to `SendMessage`
2. Extract the request body as payload
3. Preserve HTTP headers and query parameters as message metadata
4. Set `message.uri_path` and `message.uri_method` from the HTTP request
5. Call `actor_ref.tell(&ctx, message)`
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
    ActorRegistrationParams {
        actor_id,
        sender: message_sender,
        actor_type: "counter".to_string(),
        config,
        instance,
        behavior_kind,
    },
).await?;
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

### Proto generation and gRPC transport

**Decision: buf is the only Rust generator.** The Rust types and services come from the community buf plugins pinned at v0.5.0 (`buf.gen.yaml`; prost and tonic 0.14 line, the generated services use `tonic_prost::ProstCodec`) and are checked in under `crates/proto/src/generated/plexspaces/`, one nested directory per package (`<package path>/<package>.rs`, for example `actor/v1/plexspaces.actor.v1.rs`). Each package directory holds `plexspaces.<package>.rs` and `plexspaces.<package>.tonic.rs`. `make proto-buf` runs `scripts/postprocess-proto.sh` once after buf: it removes the `Copy` derives prost adds (message types hold non-`Copy` fields), maps `::prost_types::Empty` to `()` and gates the tonic includes behind the `grpc` feature, so the committed code is exactly what is compiled. `crates/proto/build.rs` generates and rewrites nothing; it fails the build with "run `make proto`" when no generated code exists or a file was not post-processed. Rejected: post-processing inside `build.rs` (every build could rewrite committed sources, and a read-only or vendored checkout could not build). The workspace requires tonic 0.14.9 or later, the first release that bounds decompression: a frame longer than `max_decoding_message_size` (4 MiB unless a server raises it) is refused, and decompression stops at the same limit. The node's authentication layer additionally caps the request body per method (`Policy::max_request_bytes`: 129 MiB for the two admin-only module deploy methods, 5 MiB otherwise, counted per gRPC message in wire bytes, so a streaming call is not bounded in total; a message header that declares more ends the call before its payload is read) before the message is decoded. Tonic applies its decode and decompression limit per service, so the module-sized limit is registered only on single-purpose module services: `ApplicationDeployService` (the admin-only `DeployApplication`, a service of its own so `ApplicationService` stays at the standard limit) and `WasmRuntimeService` (only `DeployModule`); every other service, `ApplicationService` included, is registered with 5 MiB, and a compressed request cannot inflate past the limit of its service. One constant lists the module services next to the module methods in `grpc_auth`, the registration derives each service's limit from it, and a test fails when a module service hosts another method. Rejected: a per-method decode limit through a custom codec wrapper (a second decoding path to maintain). See "Large modules over gRPC" in [Architecture](architecture.md).

**Decision: `NodeTransportClient::ping` and `ping_req` return the gRPC code as a `tonic::Status` inside the boxed error.** Callers and tests read the code (for example `Unimplemented` from an intermediary that cannot probe), never the rendered text, whose wording changes between tonic releases. Rejected: a string-only error (callers would have to match text) and a new error enum on the trait (a second contract for a code the peer already sends).

**Decision: gRPC-Web has no CORS setting of its own.** `cors_allowed_origins` is the only CORS policy of the single-port server, so HTTP routes and gRPC-Web cannot disagree. Rejected: a separate gRPC-Web origin list (two lists to keep in step).

Route patterns use axum 0.8 syntax: `{param}` for a segment and `{*rest}` for the tail; the older `:param` and `*rest` forms are not accepted. Rejected: a second generator in `build.rs` (two generators can drift apart, so the checked-in code and the compiled code would differ), a flatten step in the Makefile (glue code that exists only to undo the plugin's layout), and local plugin binaries (extra tooling to install and keep at one version on every machine).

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
    node_service.clone(),
    &application,
    auth_disabled,
    jwt_key_pair.clone(),
    auth_state,
    ws_state,
    static_registry,
    tracing_service,
);

let (listener, app) = GrpcHttpServerBuilder::new(addr)
    .grpc_service(tonic_web::GrpcWebLayer::new().layer(ActorServiceServer::new(...)))
    // ... more grpc services ...
    .http_routes(http_routes)
    .build()
    .await?;

// Single select loop — one server for both gRPC and HTTP
tokio::select! {
    result = serve_connections(listener, app, limits, listener_stop) => { ... }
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

The HTTP gateway chooses the service from the route. The SDK-level `call` and `cast` message types are still used inside actor dispatch, but they are not inferred from a generic HTTP method mapping.

**Route tables.** A crate that registers HTTP routes declares them as a table of `plexspaces_common::RouteDecl` (method, registered path, `RouteAccess::{Public { reason }, Authenticated}`, handler, source file) next to the code that registers them: `DASHBOARD_HTTP_ROUTES`, `BLOB_HTTP_ROUTES` and the node's `NODE_PUBLIC_ROUTES`. The gateway skips authentication only for `Public` rows, so the table is the single definition of what is public. Tests compare each table with its source (`plexspaces_test_utils::route_scan`, a `syn` scan of production code) and with the live router. Rejected alternative: one central list in the gateway. See [Security: Route tables](security.md#route-tables).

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
    &ctx,                         // carries tenant_id + namespace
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
        let reply = actor_ref.ask(&ctx, message, timeout).await?;
        // Return reply as HTTP response
    }
    "cast" => {
        actor_ref.tell(&ctx, message).await?;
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
    &ctx,                         // tenant_id + namespace "default"
    ActorRegistrationParams {
        actor_id: actor_id.clone(),
        sender,
        actor_type: "counter".to_string(),
        config,
        instance,
        behavior_kind,
    },
).await?;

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

PlexSpaces provides sender-side and receiver-side flow control for high-fan-out messaging scenarios. The relay retries a failed delivery with `runtime.outbox.retry_policy`; unset, it uses 300 attempts with the delay doubling from 1 s to a 5 min cap (about 24 hours, `default_outbox_retry_policy`), then dead-letters. The outbox module (`plexspaces_channel::outbox`, feature `outbox` of `crates/channel/`) composes existing primitives (DB-backed channels, facets, GenServer actors) to deliver throttled, retryable messaging without external infrastructure like Kafka or SQS.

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
- Uses the shared `compute_backoff()` utility with bounded downward jitter (configurable `jitter_ratio`, 0 = deterministic, 1 = full jitter)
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
| `plexspaces_outbox_relay_lease_abandoned_total` | counter | Claimed messages left undelivered because the batch outlived its share of the lease |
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
- `RetryPolicy.initial_interval_ms` / `backoff_rate`: Control exponential backoff curve. Jitter is applied by `jitter_ratio` (0 when unset).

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
- **SQLite and PostgreSQL channel** (`crates/channel/src/sql.rs`, one implementation for both databases): `UPDATE channel_messages SET message=? WHERE <scope> AND idempotency_key=? AND claim_token=''`, i.e. only a queued message that no consumer has claimed is replaced. If a row was updated, it keeps its queue position (`created_at`); otherwise the message falls through to INSERT. The whole proto `Message` (payload, headers, routing fields, conflict policy, timestamp) lives in one `message` column (`BLOB` on SQLite, `BYTEA` on PostgreSQL; `db/migrations/*/008_channel_messages.up.sql`), so a queued message returns exactly as sent; only `idempotency_key` is repeated as a column for its index. The channel conformance suite (`send_then_receive_returns_the_whole_message`) checks this for every queued provider. The SQL channel statement itself does not compare sequence numbers.

**Proto definition**: `ConflictResolutionPolicy` enum in `proto/plexspaces/v1/common/idempotency.proto`.

### BackpressureStrategy (Consolidated)

The `BackpressureStrategy` enum is defined once in `proto/plexspaces/v1/common/common.proto` and used by both mailbox and channel configurations. Three strategies:

| Strategy | Wire value | Behavior |
|----------|-----------|----------|
| `ERROR` | 1 (default for bounded) | Return error immediately to the sender. No deadlock risk. |
| `DROP_OLDEST` | 2 | Drop the oldest message in the buffer to make room. |
| `DROP_NEWEST` | 3 | Drop the incoming message (silently accept but discard). |

The enum is defined once for `mailbox.proto` and `channel.proto`. There is no `BLOCK` strategy (sender waits for space), which would allow deadlocks in actor-to-actor messaging.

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
| `mailbox_capacity` | actor config | 10,000 | More buffer before backpressure; smooths bursts | Tighter admission; earlier `MailboxFull` → faster AIMD decrease |
| `initial_limit` | `ConcurrencyConfig` | 100 | Relay starts with more parallelism; faster ramp-up but may overshoot | Conservative start; slower ramp-up but fewer initial rejections |
| `min_limit` | `ConcurrencyConfig` | 1 | Floor for AIMD decrease; higher floor prevents starvation | Lower floor allows deeper backoff under sustained overload |
| `max_limit` | `ConcurrencyConfig` | 10,000 | Ceiling for AIMD increase; higher ceiling for high-capacity receivers | Lower ceiling caps throughput even when receiver has headroom |
| `relay_interval_ms` | `OutboxConfig` | 50 | Longer poll interval; lower CPU but higher delivery latency | Shorter interval; lower latency but more polling overhead |
| `relay_batch_size` | `OutboxConfig` | 100 | Larger batches; fewer DB round-trips but higher per-batch latency | Smaller batches; more round-trips but smoother delivery |
| `jitter_ratio` | `RetryPolicy` | 0.0 (no jitter) | More randomness in backoff; better thundering-herd prevention | Less randomness; more predictable but correlated retries |

**Rule of thumb**: Set `mailbox_capacity` to the sustainable burst size the actor can process without latency degradation. Set `initial_limit` to roughly `mailbox_capacity × 0.5`. Set `max_limit` to 2-5× `initial_limit`.

### When to Use What: `tell()` vs `OutboxRelay` vs `PartitionedOutboxRelay`

| Pattern | Use when | Durability | Backpressure | Ordering |
|---------|----------|------------|-------------|----------|
| `actor_ref.tell(ctx, msg)` | Low-latency fire-and-forget to a single known actor. Acceptable to lose messages on crash. | None (in-memory) | Bounded mailbox (`MailboxFull` → `DeliveryError::Capacity`) | Per-actor FIFO |
| `OutboxRelay` | Reliable delivery to one or more actors. Messages must survive crashes. Need retry + DLQ. | Channel-backed (SQLite/Postgres) | AIMD concurrency limiter + `visible_at` backoff | Channel FIFO (`created_at` ordering) |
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

`ActorContext` (`crates/actor/src/actor_context.rs`) is a cloneable struct that gives actors access to system services through the injected `ServiceLocator`:

```rust
pub struct ActorContext {
    pub node_id: String,
    pub tenant_id: String,   // empty when auth is disabled
    pub namespace: String,
    pub metadata: HashMap<String, String>,
    pub config: Option<ActorConfig>,
    pub service_locator: Arc<dyn ServiceLocator>,
    pub trap_exit: bool,
    pub self_ref: Option<ActorRef>,
    // ... side-effect recorder installed by the durability facet
}

impl ActorContext {
    pub fn actor_id(&self) -> &ActorId;
    pub fn self_ref(&self) -> Option<&ActorRef>;
    pub async fn send_reply(/* ... */);
    pub async fn get_actor_service(&self) -> Option<Arc<dyn ActorService>>;
    pub async fn get_channel_service(&self) -> Option<Arc<dyn ChannelService>>;
    pub async fn get_tuplespace(&self) -> Option<Arc<dyn TupleSpaceProvider>>;
    pub async fn run<F, Fut, E>(/* durable side effect, see Durability */);
}
```

Other services (object registry, process groups, facet registry) are reached through `service_locator`.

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
        // Build the event; deliver it with an ActorRef or the actor service from `ctx`
        let _event = cast_message(json!({ "event": "processed" }));

        Ok(json!({ "status": "ok" }))
    }
}
```

### ActorRef API

Lightweight handle for sending messages to actors:

```rust
impl ActorRef {
    // Fire-and-forget
    pub async fn tell(&self, ctx: &RequestContext, message: impl Into<Message>) -> Result<(), ActorRefError>;
    
    // Request-reply
    pub async fn ask(
        &self,
        ctx: &RequestContext,
        message: Message,
        timeout: Duration
    ) -> Result<Message, ActorRefError>;
    
    // Get actor ID
    pub fn id(&self) -> &ActorId;
    
    // Check if local or remote
    pub fn is_local(&self) -> bool;

    pub fn namespace(&self) -> &str;
    pub fn tenant_id(&self) -> &str;
}
```

### TupleSpace API

Linda-style coordination operations:

The in-process `TupleSpace` (`crates/tuplespace/src/space.rs`) offers these operations; none of them blocks, a miss is `None` or an empty `Vec`. Blocking reads with a timeout are the gRPC `Read`/`Take` RPCs (`ReadRequest.blocking`, `timeout`):

```rust
impl TupleSpace {
    pub async fn write(&self, tuple: Tuple) -> Result<(), TupleSpaceError>;
    pub async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<(), TupleSpaceError>; // all or nothing
    pub async fn read(&self, pattern: Pattern) -> Result<Option<Tuple>, TupleSpaceError>;
    pub async fn take(&self, pattern: Pattern) -> Result<Option<Tuple>, TupleSpaceError>;
    pub async fn read_all(&self, pattern: Pattern) -> Result<Vec<Tuple>, TupleSpaceError>;
    pub async fn take_all(&self, pattern: Pattern) -> Result<Vec<Tuple>, TupleSpaceError>;
    pub async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError>;
    pub async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError>;
    pub async fn watch(&self, pattern: Pattern) -> mpsc::Receiver<WatchEvent>;
    pub async fn stats(&self) -> Result<TupleSpaceStats, TupleSpaceError>;
    pub async fn clear(&self) -> Result<(), TupleSpaceError>;
}
```
**Decision: a batch write is all or nothing.** `TupleSpace::write_batch` (and `TupleService.Write`, which calls it through the required `TupleSpaceProvider::write_batch`) appends the whole batch under one lock in memory and commits one transaction in SQL and Redis, so a failed call leaves nothing behind and the caller retries it whole; watchers are told only after it succeeds. DynamoDB is NOT atomic: `BatchWriteItem` chunks of 25 are applied one after another, items can be written partially, and a failure leaves the written part behind. Rejected: a loop of single writes (a failure at tuple N leaves N-1 written) and a defaulted trait method that loops (a future provider would lose the guarantee without noticing).


### Workflow API

Durable workflow orchestration:

The node-level `WorkflowRunner` (`crates/workflow/src/runner.rs`, see [The node-level workflow runner](#the-node-level-workflow-runner)) is the API for starting and controlling executions:

```rust
impl WorkflowRunner {
    pub async fn start(&self, ctx: &RequestContext, definition_id: &str, definition_version: &str,
                       input: Value, labels: HashMap<String, String>) -> Result<String, RunnerError>;
    pub async fn resume(&self, ctx: &RequestContext, execution_id: &str) -> Result<(), RunnerError>;
    pub async fn cancel(&self, ctx: &RequestContext, execution_id: &str) -> Result<(), WorkflowError>;
    pub async fn status(&self, ctx: &RequestContext, execution_id: &str) -> Result<RunnerStatus, WorkflowError>;
}
```

The runner has no signal or query operations; those are handlers of the Workflow behavior (`#[signal_handler]`, `#[query_handler]`).

### Journaling API

Durable execution and event sourcing:

The storage trait is `JournalStorage` (`crates/service-traits/src/journal_storage.rs`); every method takes the caller's `RequestContext`. A subset:

```rust
pub trait JournalStorage: Send + Sync {
    async fn append_entry(&self, ctx: &RequestContext, entry: &JournalEntry) -> JournalResult<u64>;
    async fn replay_from(&self, ctx: &RequestContext, actor_id: &str, from_sequence: u64)
        -> JournalResult<Vec<JournalEntry>>;
    async fn get_latest_checkpoint(&self, ctx: &RequestContext, actor_id: &str) -> JournalResult<Checkpoint>;
    async fn save_checkpoint(&self, ctx: &RequestContext, checkpoint: &Checkpoint) -> JournalResult<()>;
    // also: append_batch, prune_checkpoints, truncate_to, purge_actor, purge_namespace,
    // event-sourcing and reminder methods
}
```

### Supervisor API

Fault tolerance and restart management:

`Supervisor` (`crates/actor/src/supervisor/`) is a struct:

```rust
impl Supervisor {
    pub async fn add_child(&self, spec: ChildSpec) -> Result<ActorRef, SupervisorError>;
    pub async fn remove_child(&self, id: &ActorId) -> Result<(), SupervisorError>;
    pub async fn restart_child(&mut self, child_id: &str) -> Result<(), SupervisorError>;
    pub async fn which_children(&self) -> Vec<ChildInfo>;
    pub async fn stats(&self) -> SupervisorStats;
    pub async fn shutdown(&mut self) -> Result<(), SupervisorError>;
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
`timeout-ms = 0` polls. `channel-ack` and `channel-nack` return a `not-supported` error:
`channel-receive` consumes the message (at-most-once), so there is nothing to settle.
`channel-subscribe` delivers topic messages to the subscribing actor's own mailbox, so the
guest handles them in `handle-message` under the publisher's message type (a pump task per
subscription, `crates/wasm-runtime/src/channel_subscriptions.rs`; both WASM worlds share it).
Decisions: at-most-once like the topic itself, a full mailbox drops the message (counted) instead
of blocking the topic's other subscribers (rejected: host-side buffering hides a slow actor); a
subscriber the channel service ends for lagging ends its pump and the guest resubscribes; the
table lives in the instance's host, so stop or restart ends every pump; 32 subscriptions per
actor; `filter` is empty, an exact type or a `*`-terminated prefix (a `*` elsewhere is refused).
A receipt-based ack/nack API (the trait would return a receipt id from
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
- **ACK/NACK**: Supported with delayed redelivery (`visible_at`, `delivery_count`)
- **Graceful Shutdown**: Stops accepting new, completes in-progress
- **Features**: Message recovery, WAL mode, file-based persistence, delayed redelivery via the `visible_at` column, per-message retry tracking via `delivery_count`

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
  - Nodes that use the same multicast address and port can communicate
  - Multicast TTL is fixed at 1 (local network only)
  - A message above the datagram limit (65,507 bytes) is refused

**UDP Channel Configuration**:
```rust
let udp_config = UdpConfig {
    multicast_address: "239.255.0.1".to_string(), // Multicast IP (224.0.0.0-239.255.255.255)
    multicast_port: 9999,
    bind_address: "0.0.0.0".to_string(), // Bind to all interfaces
    message_ttl_seconds: 60,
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
    // Lookup object (the scope comes from ctx; an object type is required)
    async fn lookup_full(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<Option<ObjectRegistration>, Error>;

    // Register object
    async fn register(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
    ) -> Result<(), Error>;

    // Discover objects (type, namespaces, paging in DiscoverOptions)
    async fn discover(
        &self,
        ctx: &RequestContext,
        opts: DiscoverOptions,
    ) -> Result<Vec<ObjectRegistration>, Error>;

    // also: lookup, unregister, heartbeat and listing methods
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

The host ABI is split into 10 namespaced WIT interfaces. Each maps directly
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
| `host-durability` | `journal-append`, `journal-append-batch`, `journal-read`, `journal-last-sequence`, `journal-compact`, `is-replaying`, `side-effect-lookup`, `side-effect-record`, `side-effect-record-failure` |
| `host-tasks` | `task-submit`, `task-get`, `task-cancel` (the calling actor's own scope; `task-get` returns an encoded `TaskRecord`) |

¹ Alarm functions are co-located in `host-kv` at the WIT level for implementation simplicity; SDK code uses the `host.alarm` / `host.Alarm()` namespace accessor for a clean API surface.

Additional standalone interfaces in the same WIT package:

| WIT Interface | Functions |
|---|---|
| `channels` | `channel-send`, `channel-send-with-options`, `channel-receive`, `channel-publish`, `channel-subscribe`, `channel-unsubscribe`, `channel-ack`, `channel-nack`, `channel-create`, `channel-delete`, `channel-depth` |
| `outbox` | `outbox-dispatch`, `outbox-status` (the dispatch result counts `accepted`, `queued` in the node outbox, and `rejected`) |
| `registry` | `register`, `unregister`, `lookup`, `lookup-by-alias`, `discover`, `heartbeat` |

There is no flat `interface host`: `host.wit` only points to the namespaced interfaces, and SDK
code uses the corresponding namespace accessors.

### State Preservation

A component actor keeps one Store for its life, so the guest holds its own state between
messages; `get_state`/`set_state` serve checkpoints, durable recovery and migration only. A guest
trap makes the instance unusable and the actor restarts (see
[wasm-deployment.md](wasm-deployment.md#actor-instance-lifecycle-wasmtime-component-model) and
[wasm-performance.md](wasm-performance.md)).

### Design Decisions

- **No `parent-id`**: The framework uses Erlang-style supervisor trees for hierarchy, not explicit parent/child tracking exposed to individual WASM actors.
- **No `cancel-timer`**: Timer/reminder management is handled by the framework's `TimerFacet`/`ReminderFacet` (actor facets). Actors can be stopped to cancel pending timers.
- **Durable alarms vs. `send-after`**: `alarm-set(timestamp_ms)` is a single durable per-actor alarm stored as the reserved reminder `__alarm__` and delivered, at least once, only by the node's `ReminderService` (which `alarm-set` wakes; it survives deactivation and restarts). The time is validated (rejected beyond year 9999). `send-after` is a non-durable in-process timer. When the alarm fires the runtime delivers a `"__alarm__"` message to the actor's `handle()` function. `alarm-delete` cancels it; `alarm-set` called again replaces the pending alarm atomically.
- **`kv-multi-get` / `kv-multi-put` WIT encoding**: TinyGo cannot pass WIT `list<string>` as host-import inputs, so both functions use `payload` (list<u8>) at the WIT boundary. The caller JSON-encodes the key list / entry map; the host parses JSON and delegates to the `KeyValueStore` trait. Binary values are base64-encoded within the JSON to preserve arbitrary bytes.
- **`send-after` with tracked JoinHandles**: Timer tasks are stored in `HostFunctions::timer_handles` for proper cleanup when the actor stops.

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

### Why Two Worlds Remain

The package keeps two worlds on purpose (owner decision 2026-12-18; tracker entry of the same date):

- **`plexspaces-actor`** (typed, `component_host.rs`): records, variants and typed `actor-error` codes (`resource-exhausted`, `timeout`, `actor-not-found`, ...) for guests that can bind them, so a Rust guest matches on a code instead of parsing text.
- **`actor-world`** (polyglot, `simple_component_host.rs`): JSON or protobuf bytes in strings and `list<u8>`, which every guest toolchain (componentize-py, jco/StarlingMonkey, TinyGo) can bind without generated records; failures are plain strings (a full mailbox reads `RESOURCE_EXHAUSTED: ...`, an ask failure `Ask failed: ...`), which the SDKs parse.

The two files are adapters over different `bindgen!` interfaces, not copies of each other: they define no helper twice (the polyglot file calls the typed file's `channel_error_code`), and every host call in both goes through the single `HostFunctions` layer (`host_functions.rs`), where tenant scoping, limits and the service calls live once. A shared layer over the two generated trait families would only wrap that glue, so none is added. The typed world maps the `SendErrorKind` of the node's `GuestSendError` to its `actor-error` code and never reads error text; the polyglot world passes the message text through unchanged (its guests cannot bind a kind), so a polyglot guest still tells a timeout from a missing actor by that text. Giving the polyglot string a code prefix from the kind is a possible follow-up. Rejected: dropping the typed world (Rust guests would lose typed error codes) and folding the polyglot world into the typed one (polyglot guests cannot bind its records).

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
| Go | `ActorRouter.Route(key, factory)` in `sdks/go/plexspaces/router.go` |
| TypeScript | `new ActorRouter({ key: factory, ... })` in `sdks/typescript/src/router.ts` |
| Python | `select_actor_class(config, class_map, default_class)` in `sdks/python/plexspaces/runtime.py` |

Dispatch priority in all three SDKs:
1. `config["actor_type"]` — exact match (the normal case)
2. `config["role"]` — exact match (same-class multi-instance only)
3. Go only: `config["role"]` — prefix match against the registered keys; then no match is an error. TypeScript: no match is an error. Python: the default class.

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
- **When**: When `auto_migrate` is set, service initialization calls `plexspaces_db::run_migrations(connection_string)` at startup before creating any store. File-based and PostgreSQL databases use this path only; without `auto_migrate` the schema is the operator's.
- **In-memory**: For SQLite `:memory:`, `run_migrations(connection_string)` does not migrate (each connection is a fresh DB, so a migration run from outside would reach another database). An in-memory store that opens its own pool runs the unified migrations through that pool (see the next item).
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
        int object_type PK
        text object_id PK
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
        text alias
        int max_heartbeat_failures
        int heartbeat_failure_count
        bigint failure_slot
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
        string tenant_id PK
        string namespace PK
        string request_id PK
        string status
        string requirements_proto_b64
        string selected_node_id
        string actor_id
        string error_message
        timestamp created_at
        timestamp scheduled_at
        timestamp completed_at
        timestamp updated_at
        jsonb metadata_json
    }

    channel_messages {
        string tenant_id PK
        string namespace PK
        string channel_name PK
        string id PK
        blob message
        string idempotency_key
        bool dead_lettered
        int delivery_count
        bigint visible_at
        string claim_token
        bigint created_at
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
        int resume_attempts
        timestamp not_before
        string metadata_json
        timestamp created_at
        timestamp started_at
        timestamp completed_at
        timestamp updated_at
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
        string tenant_id PK
        string namespace PK
        string id PK
        string actor_id
        bigint sequence
        timestamp timestamp
        string correlation_id
        string entry_type
        blob entry_data
    }

    checkpoints {
        string tenant_id PK
        string namespace PK
        string actor_id PK
        bigint sequence PK
        timestamp timestamp
        blob state_data
        int compression
        jsonb metadata
        int state_schema_version
    }

    actor_events {
        string tenant_id PK
        string namespace PK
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
        string tenant_id PK
        string namespace PK
        string actor_id PK
        string reminder_name PK
        bigint interval_seconds
        int interval_nanos
        bigint first_fire_time_seconds
        int first_fire_time_nanos
        blob callback_data
        int max_occurrences
        bigint last_fired_seconds
        int last_fired_nanos
        bigint next_fire_time_seconds
        int next_fire_time_nanos
        int fire_count
        int delivery_attempts
        bool is_active
        bigint created_at
        bigint updated_at
    }

    blob_metadata {
        string blob_id PK
        string tenant_id
        string namespace
        string name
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
        string tenant_id
        string namespace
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

`WsActorTransportClient` reads `WsRegistry::get_route(node_id)` (the session's sender and tenant together; `None` for a session already asked to end, see the closing flag below) first; if connected, it authorizes the delivery against the session's tenant (`authorize_delivery`), wraps the request in a `WsFrame` and sends it via the session's `mpsc::Sender`. If not connected, it delegates to `GrpcActorTransportClient`.

### WsRegistry

`WsRegistry` (`crates/node/src/ws_registry.rs`) tracks live WebSocket sessions in a `DashMap<String, WsSession>` keyed by node id (a shard lock per operation, never held across an await). Each `WsSession` holds:

| Field | Type | Purpose |
|-------|------|---------|
| `node_id` | `String` | Server-assigned ID (`thin:{tenant}:{client id}`) |
| `session_id` | `String` | ULID of this connection; distinguishes it from a later session with the same `node_id` |
| `user_id` | `Option<String>` | The authenticated `sub` (none with authentication off); only the same user replaces the session |
| `lifecycle` | `SessionLifecycle` | End signal (`watch`) and the notice that the session left the registry |
| `sender` | `mpsc::Sender<Vec<u8>>` | Channel of pre-encoded frames to the writer task for this connection |
| `role` | `NodeRole` | Always `NodeRoleThin` for WS connections |
| `tenant_id` | `String` | Extracted from JWT at upgrade time |
| `connected_at` | `Instant` | Session start time |
| `last_heartbeat` | `Instant` | Updated on each heartbeat frame |

The registry also admits sessions (`admit`: per-tenant and node-wide caps, [Security](security.md#thin-node-registration)).

Access via `ServiceLocator::get_ws_registry()` which returns `Option<Arc<dyn WsRegistryTrait>>`.

**Decision: the closing flag.** A session that was signalled to end (reaper or replacement) stays in the map until its close finishes, so the id stays held; `get_route` skips it, so no new ask is sent to a session that is leaving. Rejected: a second `cancel_for_node` after the removal (it could cancel the asks of the successor that already took the id).

**Decision: `register_or_replace(session, wait) -> Registration`.** The outcome is `Registered`, `IdHeld` or `DoesNotFitCaps(AdmissionRefusal)`, and `open_session` maps them to the ack, error code 9 (already exists) and error code 8 (resource exhausted, counted in `plexspaces_ws_upgrades_refused_total{reason}`). Rejected: a `bool` plus a second check by the caller (it races the registry and reported the wrong refusal). `wait` is `REPLACE_WAIT`: the close flush (5 s) + `ThinMembership::end` (25 s) + a 10 s margin, so a replacer outlasts the slowest legitimate close of the old session.

**Decision: a replacer clears only its own successor.** The replacer sets its permit slot as the successor of the session it replaces and a drop guard (`SuccessorClaim`) clears it on timeout or cancellation only while it is still `Arc::ptr_eq` with that slot, because a third concurrent replacer may have overwritten it. Rejected: clearing whatever successor is set (a timed-out replacer would take the slot of the one that still waits). Known limit: one successor is stored per session, so when replacer C overwrote B's slot and C is then cancelled, the slot is cleared while B still waits; B then has to fit the caps itself and, at a cap, is answered `DoesNotFitCaps` (code 8) although the old session left. A retry succeeds; rejected: a queue of successors (it holds slots for waiters that may never register).

### WS Route Handler

`crates/node/src/http_routes/ws_routes.rs`:

1. **Upgrade** — JWT validated at HTTP upgrade (`ws_upgrade_handler`); tenant extracted and stored in `WsRouteState`.
2. **Split** — Socket split into `(write, read)`. A writer task drains an `mpsc::Receiver<Vec<u8>>` into the socket (capacity 32).
3. **Handshake** — `await_registration()` waits up to 10s for the first binary frame to be `NodeRegister`. Returns `(node_id, role, registration, ack_request_id)` — **without sending the ack**.
4. **Register-before-ack** — `open_session` calls `ws_registry.register_or_replace(session, REPLACE_WAIT)` **before** sending `NodeRegisterAck` (outcome `Registered` -> ack, `IdHeld` -> error code 9, `DoesNotFitCaps` -> error code 8 and the refusal counter), so a client that has the ack finds its own session. The `NodeRegistry` registration is a per-session background task (`ThinMembership`) started after the ack.
5. **Message loop** — `dispatch_frame()` routes each subsequent frame to `handle_tell`, `handle_ask`, or the heartbeat handler.

**Decision: the upgrade validates `Origin` against `cors_allowed_origins`, after authentication.** Browsers always send `Origin` on a WebSocket upgrade and never preflight it, and the credential is a bearer or query token (cookies are refused), so without the check the token is the only defence against a foreign page that obtained one. A route layer inside the authentication layer (`require_allowed_origin`) allows a request with no `Origin` (CLI, other nodes), an `Origin` in the node's list (the same entries and the same exact comparison as the CORS layer, through `plexspaces_grpc_middleware::http_server::origin_is_allowed`) or an `Origin` whose host and port equal the request's `Host` (pages the node serves); anything else is a 403 with a fixed JSON body and no detail. The list is injected into `WsRouteState` at construction (no `ServiceLocator` member, no new trait). Rejected: token-only (one defence fewer for a leaked token), and a separate WebSocket origin list (two lists drift apart and one would silently admit what the other refuses).

### Session Cutoff

A session ends with the token that opened it. With authentication on, the upgrade handler fixes an absolute deadline from the token's `exp` (an instant on the node clock, so handshake time does not delay it). The session loop races every frame handler and every revocation lookup against that deadline, so a handler blocked on a full channel or a hung database cannot keep the session open past `exp`. At the deadline the node sends a close frame with code 1008 and reason `token expired`. A token with a `jti` (an API token) is rechecked against the revocation list every 60 seconds; a revoked token ends the session with code 1008 and reason `token revoked`. Every ending is counted in `plexspaces_ws_sessions_closed_total{reason}`. The node also ends a session itself with 1008: `stale session` (no heartbeat) and `session replaced` (another connection of the same user took the id). Clients reconnect on `token expired`, `token revoked` and `stale session`, not on `session replaced` or `registration refused`. Protocol detail: [WebSocket Transport: Session cutoff](websocket.md#session-cutoff); rationale, rejected alternatives and cost: [Security](security.md#websocket-upgrade-ws).

### Pending Ask Correlation

`WsPendingAsks` (`crates/node/src/ws_transport_client.rs`) holds two maps, `by_request` (request id to the waiting `oneshot::Sender<AskReplyResponse>` and its node id) and `by_node` (node id to its request ids):

- Entry inserted **before** the `WsFrame` is sent (prevents a race where the response arrives before the sender is registered).
- The WS receive loop calls `pending_asks.resolve(node_id, request_id, response)` when an `AskReplyResponse` frame arrives.
- On timeout, `pending_asks.remove(request_id)` cleans up.
- On disconnect, `pending_asks.cancel_for_node(node_id, error)` cancels only the asks for the disconnecting session.

### Thin Node and SWIM

**Decision: the thin-id helpers live in `plexspaces_common::node_address`.** Services, node and application all need to tell a thin id from a full one, and application cannot depend on services; common is the lowest crate all three share. Rejected: one copy per crate (the rule would drift) and moving them into actor (an unrelated home). `ClientsManager::application_service_client(ctx, node_id)` takes the caller's context so a tenant resolves only a registered full node; rejected: a second tenant-only method beside the context-free one (two doors, one forgotten). A full node id inside the thin namespace is refused at startup (`validate_full_node_id`), at registration (`require_may_register`) and when a stored system row names a thin id without an owner (`is_full_row_with_thin_id`: not adopted into the cache or SWIM). The route-scan allowlist names every registration kind per crate (not a path list): a new kind of registration fails the scan until a row or an allowlist entry says why it is acceptable. Rejected: scanning for `route` calls only, or for a list of paths (a `nest_service`, `merge` or `fallback_service` mount would pass unseen); see [Security: Route tables](security.md#route-tables).

**Decision: the `ServiceLocator` holds only the node's common services; everything else is injected.** The trait keeps the 20 shared services (actor service, key-value store, lock manager, actor factory, actor registry, virtual actor manager, channel service, tuple space factory, object registry, facet manager and registry, behavior registry, connection manager, WASM runtime, elastic pool, blob, service links, node registry, WebSocket registry, process-group registry) plus `get_clients_manager`, `get_scoped_purge`, `get_tracing_gate`, `get_secrets_provider` and the config, auth, shutdown and request-context helpers. Each service has its own typed slot on `ServiceLocatorImpl`; there is no name-keyed registry and no `InitializableServiceLocator` (the `register_*` methods are inherent, called at startup). Peer channels, transport clients and the outbound HTTP client live in `ClientsManager` (`plexspaces-actor`), built from the object registry, node registry and connection manager. Single-consumer dependencies are constructor arguments: `ActorFactoryImpl` takes the channel repository (idempotency stores are per actor, opt-in through `ActorConfig.mailbox.idempotency`); the services that admit a verified scope to the metrics service (tuple space, process group, application service) take a `MetricScopeAdmission`; the metrics readers (node routes, dashboard, node service) take a `MetricsServiceAccess`; WASM guests get the journal and the reminder wake handle through `ApplicationServiceImpl::with_durability(GuestDurability)`. `ApplicationManagerImpl` is built before the metrics service exists, so it takes its admission late through `set_metric_admission` (called once after service initialization). Security has one store, `RuntimeConfig.security`: registering a runtime config replaces it, so a later `register_runtime_config` must carry the security section. Rejected: keeping the getters "for convenience" (each is a hidden dependency that tests had to register), a service-name map (untyped lookups, no compile-time check), and building the metrics service in `Node::new` (the recorder is configured from the release spec, which is resolved later).

When a thin node registers:
- the node assigns the id `thin:{tenant}:{client id}` and the address `ws://{id}`; neither is the client's choice ([Security](security.md#thin-node-registration))
- `NodeRegistry::register_node()` is called with `NodeRoleThin`, by a context that owns that id
- SWIM metadata `node_type = "thin"` is mirrored into `SwimMember.metadata`
- `select_indirect_targets()` in `swim/protocol.rs` filters out members with `node_type = "thin"` (they have no inbound gRPC to relay pings through)
- the client id is validated (`validate_node_client_id`), the id is claimed atomically (`WsRegistry::register_or_replace`), and one task per session registers and later unregisters the node in order; delivery to the session is refused for another tenant (`WsActorTransportClient`); the stale-heartbeat scan skips `thin:` ids ([Security](security.md#thin-node-registration))
- the row records `owner_node_id` (the full node holding the socket); at start a node removes the thin rows it owned before a restart and those of owners that are not live nodes, before it serves ([Security](security.md#thin-node-registration))
- the canonical node address key (`canonical_node_address_key`) strips any `scheme://`, so `ws://thin:a:c1` and `ws://thin:a:c2` are different keys

**Decision: membership changes wake subscribers; nobody polls.** `SwimProtocol::subscribe_changes` returns a `watch` receiver whose counter is bumped after a peer is reconciled into the cache, declared dead or removed (after the change is visible to every reader); a member learned only from gossip and a suspicion do not wake it. A waiter re-reads the state after waking; the counter never queues or lags. Rejected: polling on a timer (slow or flaky tests and callers) and an event stream (a waiter only needs "look again").

**Decision: the node runs the SWIM probe loop for as long as it runs, probing each member on its own schedule with backoff and jitter.** Registries are per node (no shared database is needed): a peer's registration on this node is refreshed only by this node's probes, because a probe answer refreshes the peer's row under the peer's id. The node starts the loop (`NodeRegistry::start_gossip_protocol`) once it listens, next to the seed connection, and stops it in the `prepare` stage of shutdown. Each protocol period (`protocol_period_ms`, jittered by 20%) probes every member whose next probe is due (the longest waiting first, in concurrent batches of 32), so a node with many peers keeps every registration inside the staleness window. A member that answers is due again after `probe_interval_ms` (default 5 s, jittered), which keeps the registration inside the heartbeat staleness window (3 heartbeat intervals). A member that does not answer waits a random time between that interval and the interval doubled per failure in a row, up to `probe_backoff_max_ms` (default 60 s), so a seed that is down is not probed every second. Dead members and unanswered seed placeholders (`_unknown_*`, SWIM probe targets that are never in the node cache or the ObjectRegistry) stay in the schedule at the cap rate, and placeholders are never reaped, so a node that starts or restarts later is found without operator action. A direct answer revives a suspect or dead member to alive (peers report incarnation 0, so no incarnation would ever do it) and, when the member was not alive, publishes the reachable event. A member that is alive or suspect and did not answer is probed again within one period (not after the backoff), so suspicion gets its chance to be refuted before the suspicion timeout declares the member dead; the backoff applies once it is dead. A member that was unregistered on purpose is `Left`: it is never probed until a registration or an answer from it revives it, and neither a probe that was already in flight when it left nor a heartbeat can bring it back (a heartbeat does revive a suspect or dead member, and wakes subscribers for it). A probe answer refreshes the peer's heartbeat in its cache entry and, for a peer that has a row, in the registry through the registry's single targeted `heartbeat` update (stamped with this node's clock, creating nothing, no table scan); the first answer of a peer writes its full registration, and a row written for a member that left meanwhile is removed again. The peer keeps the capabilities it registered with; a registration under a new address moves the probe to that address. `stop_gossip_protocol` is async: it signals the loop, which wakes at once; a round in flight stops starting probes and lets the running ones finish (each bounded by `probe_timeout`), and the call waits for the task, aborting it after four probe timeouts. A second concurrent stop returns at once, and the probes started once at connect time are not part of the loop. In shared-database mode every node writes every peer's row, so registry writes grow with the square of the cluster size. A probe answered by a different node id than the probed one is a failed probe. Rejected: one probe per period (a cluster of more than about 30 peers could not keep its registrations fresh); jitter only (a down seed is as noisy as a live one and a dead node is never rediscovered); a shared database for liveness (couples the nodes and is not available with the default per-node SQLite). Known limit: a real node dead for longer than `dead_node_reap_seconds` is forgotten by this node's SWIM table and is found again only when this node connects to it (seed list or deploy `seed_nodes`).

**Decision: SWIM identity is set by the prober, never by the peer.** A ping reply keeps the probed address; its node id is taken only for an `_unknown_*` placeholder, and never when it is a thin id, this node's id, or an id already known at another address. A refused claim is counted in `plexspaces_swim_peer_identity_rejected_total`. Thin nodes join only by registration over `/ws`; a thin id in gossip is ignored and counted in `plexspaces_swim_gossiped_thin_refused_total`. Rejected: trusting the reported id (a peer could take over another member's row) and merging thin ids from gossip (a peer could invent sessions it does not hold). There is no anti-entropy or `SyncMembership` RPC, and `PingReq` answers gRPC `Unimplemented` (see [Services](services.md)). See [Security](security.md#namespaces-confine-api-callers-and-deployed-code).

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

`Mailbox::new()` returns `(Mailbox, MailboxReceiver)`. The split needs no `tokio::sync::Mutex` per dequeue: the receiver is owned by the actor task alone.

```rust
// Split on construction (config, mailbox id, tenant, namespace, idempotency store, injected channel)
let (mailbox, mut receiver) = Mailbox::new(
    config,
    "actor-1".to_string(),
    "tenant-1".to_string(),
    "default".to_string(),
    None, // IdempotencyStore (None: no deduplication, the default; opt-in per actor)
    None, // injected durable Channel (None: in-memory, or one created from config)
).await?;
// receiver is !Clone, !Sync — owned by the actor task, no locking needed
let message = receiver.dequeue().await;
```

`MailboxBuilder::new().with_scope("tenant-1", "default").with_sqlite(path).build(id)` is the fluent form.

The control lane is an unbounded Tokio channel of `Box<ProtoMessage>`: Tokio allocates a 32-slot block per channel up front, so boxing keeps that block at 32 pointers for the (common) actor that never receives a control message. The allocator in the `plexspaces` binary is jemalloc (default-on `jemalloc` feature of `plexspaces-cli`; build with `--no-default-features` for the system allocator).

The actor loop uses a single flat `tokio::select! { biased; ctrl.recv() | data.recv() }` — no nested select state machines.

**Durable path**: `enqueue` stages the message; a writer task persists it with `Channel::send` (retrying transient failures with bounded backoff) and wakes a pump task, which claims it with `Channel::try_receive` and feeds the actor through a bounded lane. The pump waits on a wake-up (writer persisted, `nack_message` requeued) and otherwise re-reads on a jittered idle timer that backs off to half the visibility timeout, so idle durable actors cost a few reads a minute. A channel lent to the mailbox (the repository's per-actor channel) is not closed on `graceful_shutdown`; the next incarnation reuses it. Idempotency keys are stored per mailbox (`idempotency_store_key(mailbox_id, key)`). See [Durability](durability.md) and the [channel crate README](../crates/channel/README.md#mailbox-feature-mailbox).

### Actor Loop: Cooperative Scheduling

Each actor maintains a `YieldBudget` counter (`YIELD_EVERY` = 32). After processing 32 consecutive messages, it calls `tokio::task::yield_now()` to give other tasks on the same worker thread a turn. This mirrors Erlang's reduction counting and prevents burst-heavy actors from monopolizing a thread.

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

Callers encode protobuf frames before sending, so encoding is not serialized in the WS writer task:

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

### Per-Actor Memory: What an Idle Actor Costs

An idle actor (spawned, empty mailbox) costs about **16.3 KB** (jemalloc, measured by `actor_bench --sections footprint`; see the [load-test README](../load-test/README.md)). The allocator is ~7 % of that. The two Tokio task futures every actor owns (the message loop and the termination watcher) were the largest items, so the design keeps them small:

- **Cold paths are boxed.** A future's size is the maximum over everything it can `.await` across, so a rarely-run branch inlined into the loop enlarges every live actor. The facet-reply, rejection, barrier-ack and ping-reply paths (`process_message.rs`, `message_loop.rs`) and the teardown call in the watcher (`termination_watch.rs`) are `Box::pin`ned: they allocate only when they run. Result: loop task 10.9 to 5.8 KB, watcher task 5.1 to 1.0 KB. The hot dispatch path stays inline, so a plain `tell`/`ask` is unchanged (verified with the `ask-regular` ladder, 3 repetitions, no significant change).
- **`ActorContext.config` is `Option<Arc<ActorConfig>>`.** The proto is 1.4 KB, almost always unset, and the context is cloned per facet and child; sharing it makes a clone a refcount bump (-1.5 KB per actor).
- **Not done, on purpose.** Measured savings of the remaining non-structural items (shutdown channel to a oneshot ~0.95 KB, per-actor map entries, lazy metrics, merged instance cells, lazy facet container: each 0.3-0.95 KB) are small against the cost of a second design each, and all of them sit inside the structural redesign the 2 KB goal needs anyway (no task per idle actor). Mailbox capacity allocates nothing up front, so shrinking it saves no bytes.

Regression guard: `actor_bench --assert-bytes-per-actor N` exits non-zero above `N` bytes per actor.


Reproduce and compare to the committed baseline: `load-test/README.md`, "Verifying the performance work" (`check_baseline.py`).

### Atomic Stats (No Mutex)

`RedisOperationStats` and `SqlOperationStats` use `AtomicU64` with `Ordering::Relaxed` for all counters, instead of `Arc<Mutex<Stats>>`. `record_operation` is a single `fetch_add` with no lock acquisition.

## See Also

- [Architecture](architecture.md): High-level overview
- [WebSocket Transport](websocket.md): Protocol reference, client examples
- [Getting Started](getting-started.md): Quick start guide
- [Use Cases](use-cases.md): Real-world applications
- [API Reference](https://docs.rs/plexspaces/): Full API documentation

### Accept loop and request-head bound

**Decision: the node runs its own accept loop on hyper-util (`crates/node/src/http_serve.rs`) for the main port and the blob REST port, not `axum::serve`.** `axum::serve` cannot bound how long a client takes to send its request head, so a client sending one header byte at a time holds a connection and a descriptor forever (slow-loris). The loop serves HTTP/1 with upgrades (WebSocket), cleartext HTTP/2 (gRPC, h2 WebSocket) and puts `ConnectInfo<SocketAddr>` on every request for the failed-auth limiter. What it bounds, and why each bound sits where it does:

- **Head, 10 s.** hyper's `header_read_timeout` covers HTTP/1; a deadline on the first bytes covers the protocol detection (hyper-util waits without a limit while the bytes still match the 24-byte HTTP/2 preface, so `P` followed by silence would otherwise hold the connection). The deadline is dropped once a byte leaves the preface or all 24 matched, so established connections pay nothing. The limit is fixed: a head is a few KB, and a knob only invites values that reopen the hole. An idle HTTP/1 keep-alive connection is closed by the same timer; a pooled client that reuses the connection at that moment retries (idempotent requests) or reconnects.
- **HTTP/2 silence.** PING keep-alive with the existing `runtime.grpc.keepalive_interval_seconds` (default 30) and a fixed 20 s ack timeout; tonic and browsers ack automatically. Rejected: a head timeout for h2 (streams are multiplexed; a stalled stream does not hold the connection by itself).
- **Request body, 30 s between frames,** by `limit_body_idle` (tower-http `RequestBodyTimeoutLayer`) on the REST and blob routes only. gRPC client streams and WebSocket sessions legitimately idle, so they are not wrapped. Rejected: one global body timeout (it would cut those streams or need a value too long to protect anything).
- **Connections, `runtime.grpc.max_connections` per listener (default 10000).** A semaphore permit is held for the life of a connection and the loop does not call `accept` without one, so surplus clients queue in the kernel backlog; a warn and `plexspaces_http_connection_limit_reached_total` mark each pause. Rejected: accepting and closing the surplus (a burst becomes failed requests) and no cap (descriptor exhaustion also fails peer calls and health checks).

- **TLS.** With `runtime.security.mtls.inbound_tls` set to `tls` or `mtls` the loop completes a rustls handshake on each accepted socket before serving it, sharing one 10 s budget with the request head (the handshake gets the whole budget, the head what is left of it), and at most 256 handshakes run at once per listener so a flood of them cannot starve the connections already served. The decrypted stream is served exactly like a plain one, ALPN offers `h2` and `http/1.1`, and the semaphore permit is held across the handshake. The certificate paths are the outbound mTLS paths. Reload: `TlsReloader` (node `tls_reload.rs`) polls the file contents and publishes a new acceptor on a watch channel (`ReloadableAcceptor`); each connection takes the acceptor current when it is accepted, so open connections finish on the old certificate. Rejected: a filesystem watcher (new dependency, platform differences, Kubernetes symlink swaps) and reload on SIGHUP only (renewals get forgotten). Revocation: PEM CRL files given to rustls' client verifier with unknown status denied and expiry enforced; rejected: OCSP or CRL fetching inside the handshake path. Rejected: terminating TLS in a wrapper around `serve_connections` (the deadline, the permit and the graceful drain must see the handshake) and a client certificate as an identity source (calls keep authenticating with JWT or node tokens).

Accept errors never end the loop; an error that is not about one client (descriptor exhaustion) backs off 1 s, like axum. Shutdown uses hyper-util's `GracefulShutdown`: when the stop future completes the listener closes, open connections finish their requests and are waited for; an upgraded WebSocket leaves the graceful watch at the upgrade, as with axum, so only in-flight HTTP requests are drained. Both listeners share one stop future and one in-flight counter: the blob REST port stops accepting at quiesce and its requests are counted by the shutdown drain like every other request. Dropping the serve future at the end of the sequence does not abort the detached connection tasks; the process exit ends them.

### Storage error classes

**Decision: workflow storage failures are split at the one place each backend turns a driver error into a `WorkflowError`** (`storage/transient.rs`): a retryable cause is `WorkflowError::StorageUnavailable` (proto `WORKFLOW_ERROR_STORAGE_UNAVAILABLE`), everything else stays `Storage`. Retryable: SQL pool timeout, I/O loss, SQLite BUSY/LOCKED (primary code 5/6 including extended codes; read only for SQLite errors, because a digit-only Postgres SQLSTATE such as `42501` would collide), Postgres serialization failure, deadlock, lock timeout, too many connections, cannot connect now, admin/crash shutdown (`40001`, `40P01`, `55P03`, `53300`, `57P03`, `57P01`, `57P02`) and the connection class `08*`, and for DynamoDB timeouts, undispatchable requests, 5xx answers, the throttling/conflict codes and a cancelled transaction whose reasons include throttling, conflict or exhausted throughput. The gRPC service answers `UNAVAILABLE` for the first class and `INTERNAL` for the second, so client libraries retry the transient case with backoff and never retry a constraint violation or a missing table. The driver error is logged with its class before it is flattened to text. Rejected: a text prefix on `Storage` (clients would parse text and retry policies would never fire). The executor does not retry on it itself: a step retry policy covers step dispatch, a failed storage write ends the run for the caller to retry or for the stale-execution takeover, and the heartbeat absorbs a transient failure by trying again at its next interval. The dashboard answers `UNAVAILABLE` for it too.


### Mobility (design, not implemented)

`BuiltInFacetType::MOBILITY` fails with `FacetError::NotImplemented` today. Nothing drives a move: `ActorState::Migrating` exists but no code sets it, there is no migrate RPC and no state transfer for an actor's behavior state. A half-built move can lose actor state, so the feature is designed here and built as one piece (tracker: "NW-30b Mobility").

**Goal.** Move one actor, with its state and facets, from node A to node B inside one tenant and namespace, without losing a message that was acknowledged and without two live copies.

**Design.**
1. *Contract.* New proto `ActorService.MigrateActor(actor_id, target_node, reason)` (admin or the owning tenant), typed errors in an enum (`NOT_MIGRATABLE`, `TARGET_UNAVAILABLE`, `ALREADY_MIGRATING`, `STATE_TRANSFER_FAILED`). The `mobility` facet config is only policy (`allow: true`, `max_state_bytes`); the move is a node operation, not facet code.
2. *Single owner.* The virtual-actor manager's `try_acquire_activation(ctx, actor_id)` guard is taken on the target before the source stops, so two nodes never run the actor; the source moves to `Migrating`, stops dequeuing, and drains the one in-flight message.
3. *State.* Only actors with the durability facet are migratable: the transfer is the latest journal checkpoint plus the journal tail after it (the existing `CheckpointManager` path), and each facet's `get_state`/`set_state` for facet state. An actor without a state loader is `NOT_MIGRATABLE` (never "best effort").
4. *Handover.* Target spawns the actor by the same `SpawnActor` path with the transferred state, replays the tail, registers in the object registry (compare-and-set on the registration so a stale source cannot win), then the source forwards queued messages to the target and deletes itself. Senders keep resolving through the registry (location transparency).
5. *Placement.* The caller names the target, or the scheduler's `select_node` picks one from labels and capacity (a later `rebalance` job can call the same operation).
6. *Failure.* Any failure before the registry switch rolls back: the source resumes from `Migrating` and the target copy is deleted. After the switch the target is authoritative and the source only forwards and deletes.
7. *WASM.* A WASM actor's state-only transfer (code is cached by module hash) may replace steps 3 and 4 for guests; decided when the first WASM migration use case exists.

**Not decided here.** Whether in-flight asks to the moving actor are redirected or failed with a retryable error (default: retryable error with the new location in the status details).
