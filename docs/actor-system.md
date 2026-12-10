# PlexSpaces Unified Actor System

## Table of Contents

1. [Overview](#overview)
2. [Core Concepts](#core-concepts)
3. [Actor Lifecycle](#actor-lifecycle)
4. [Supervision System](#supervision-system)
5. [Applications](#applications)
6. [Behaviors](#behaviors)
7. [Facets](#facets)
8. [Facet Execution Order](#facet-execution-order)
9. [Virtual Actor Activation Details](#virtual-actor-activation-details)
10. [Message Routing Details](#message-routing-details)
11. [Supervision Tree Building](#supervision-tree-building)
12. [State Transition Rules](#state-transition-rules)
13. [Linking and Monitoring](#linking-and-monitoring)
14. [Message Passing](#message-passing)
15. [ActorRegistry Registration](#actorregistry-registration)
16. [Observability](#observability)
17. [Examples](#examples)
18. [Best Practices](#best-practices)
19. [Summary](#summary)

---

## Overview

PlexSpaces implements a **unified actor system** that combines the best patterns from Erlang/OTP, Orleans, Temporal, and modern serverless architectures. The system follows a "one powerful abstraction" philosophy: **one actor type with composable capabilities** instead of multiple specialized types.

### Design Principles

1. **Unified Actor Model**: All actors share the same core structure; differences come from attached facets
2. **Location Transparency**: Same API for local and remote actors
3. **Fault Tolerance**: "Let it crash" philosophy with automatic recovery
4. **Composable Capabilities**: Dynamic facets enable capabilities without creating new actor types
5. **Proto-First**: All contracts defined in Protocol Buffers for cross-language compatibility

### Architecture Diagram

```mermaid
graph TB
    subgraph "PlexSpaces Node"
        AM[ApplicationManager]
        subgraph "Application"
            AS[ApplicationSpec]
            RS[Root Supervisor]
            subgraph "Supervision Tree"
                S1[Supervisor 1]
                S2[Supervisor 2]
                A1[Actor 1]
                A2[Actor 2]
                A3[Actor 3]
            end
        end
        AR[ActorRegistry]
        AF[ActorFactory]
        SL[ServiceLocator]
    end
    
    AM --> AS
    AS --> RS
    RS --> S1
    RS --> S2
    S1 --> A1
    S1 --> A2
    S2 --> A3
    
    AF --> AR
    AR --> SL
    
    style AM fill:#FF6B6B,stroke:#C92A2A,stroke-width:3px,color:#fff
    style AS fill:#4ECDC4,stroke:#2D9CDB,stroke-width:2px,color:#fff
    style RS fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style S1 fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
    style S2 fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
    style A1 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style A2 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style A3 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style AR fill:#6C5CE7,stroke:#4834D4,stroke-width:2px,color:#fff
    style AF fill:#6C5CE7,stroke:#4834D4,stroke-width:2px,color:#fff
```

---

## Core Concepts

### Actor

An **Actor** is the fundamental unit of computation in PlexSpaces. Every actor has:

- **Identity**: Unique structured ID with canonical form `name//actor_type::namespace@node_id` (e.g., `counter//gen_server::default@node1`). The full format is always used internally and at storage boundaries.
- **Client-supplied name**: Client code supplies the actor `name` only. That name must be unique for the actor within the namespace and node where it is created. The runtime fills in `actor_type`, `namespace`, and `node_id` to construct the canonical `ActorId`.
- **State**: Private mutable state (no shared state between actors)
- **Behavior**: Message handling logic (implemented via behaviors)
- **Delivery Runtime**: Local execution path that serializes incoming messages
- **Facets**: Composable runtime capabilities (virtual actor, durability, timers, etc.)
- **Lifecycle**: State machine tracking actor lifecycle

```rust
pub struct Actor {
    id: ActorId,                                    // "name//actor_type::namespace@node_id"
    state: ActorState,                              // Creating, Inactive, Active, Terminated, Failed
    behavior: Box<dyn Actor>,                       // Message handling logic
    mailbox: Arc<Mailbox>,                          // Internal delivery queue
    facets: Arc<RwLock<FacetContainer>>,          // Composable capabilities
    context: Arc<ActorContext>,                    // Service access
    // ... other fields
}
```

### ActorRef

**ActorRef** is a lightweight, location-transparent handle to an actor. It provides:

- **Location Transparency**: Same API for local and remote actors
- **Cloneable**: Share references safely across threads
- **Message Passing**: `tell()` (fire-and-forget) and `ask()` (request-reply)
- **Automatic Routing**: Handles local vs remote communication automatically

### Actor Name vs ActorId

- **Actor name**: The logical identifier that client code provides to builders and SDK helpers such as `with_name("counter")`.
- **Canonical ActorId**: The runtime-owned identity `name//actor_type::namespace@node_id` used for routing, storage, observability, and APIs that cross process or network boundaries.
- **Uniqueness rule**: Reusing the same name for different actors in the same namespace/node scope is a bug unless you intentionally mean to address the same actor identity.
- **Boundary rule**: Inside the runtime we prefer typed `ActorId`. At string boundaries such as gRPC, HTTP, persistence, and logs, we use the canonical string form.

```rust
use plexspaces_sdk::{spawn, call_message, cast_message, json, RequestContext};
use std::time::Duration;

// Spawn actor using SDK (recommended for examples)
let ctx = RequestContext::new_without_auth("tenant".to_string(), "namespace".to_string());
let actor_ref = spawn(&ctx, service_locator, actor_id, "namespace", MyActor::new()).await?;

// Fire-and-forget (tell) - use cast_message()
let event = cast_message(json!({ "event": "user_login" }));
actor_ref.tell(&ctx, event).await?;

// Request-reply (ask) - use call_message()
let request = call_message(json!({ "action": "get_balance" }));
let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
```

**Note**: For examples and user code, use SDK patterns (`spawn`, `call_message`, `cast_message`). `ActorFactory` is for framework code only.

### ActorContext

**ActorContext** provides actors with access to system services via ServiceLocator:

- `ActorService` - Spawn actors, send messages
- `ObjectRegistry` - Service discovery
- `TupleSpaceProvider` - Coordination
- `ChannelService` - Pub/sub
- `ProcessGroupService` - Actor groups
- `Journal` - Event sourcing and durability

```rust
pub struct ActorContext {
    pub node_id: String,
    pub tenant_id: String,
    pub namespace: String,
    pub service_locator: Arc<ServiceLocator>,
    // ... other fields
}
```

---

## Actor Lifecycle

### State Machine

Actors follow a well-defined state machine with detailed state transitions:

```mermaid
stateDiagram-v2
    [*] --> Creating: spawn_actor
    Creating --> Activating: init succeeds
    Creating --> Failed: init fails
    Activating --> Active: activation complete
    Activating --> Failed: activation fails
    Active --> Deactivating: idle timeout
    Active --> Stopping: stop called
    Active --> Migrating: migration started
    Active --> Failed: error crash
    Deactivating --> Inactive: deactivation complete
    Inactive --> Activating: first message
    Stopping --> Terminated: shutdown complete
    Migrating --> Active: migration complete
    Failed --> Active: supervisor restart
    Failed --> Terminated: permanent failure
    Terminated --> [*]
```

**States**:
- **Creating**: Actor is being initialized, cannot receive messages
- **Activating**: Loading state, running `on_activate()`, cannot receive messages
- **Active**: Actor is processing messages normally
- **Deactivating**: Saving state, running `on_deactivate()`, cannot receive messages
- **Inactive**: Actor is inactive (virtual actors, Orleans-style), can be activated on demand
- **Stopping**: Shutdown in progress, processing remaining messages
- **Migrating**: Moving to another node, state transfer in progress
- **Terminated**: Actor has stopped gracefully, cannot be restarted
- **Failed**: Actor has crashed with error, supervisor will restart if policy allows

### Starting Actors

Actors can be started in several ways:

#### 1. Direct Spawning (SDK - Recommended)

```rust
use plexspaces_sdk::{
    gen_server_actor, plexspaces_handlers, handler,
    spawn_with_facets, RequestContext, ActorId, json,
};

// Define actor with SDK annotations
#[gen_server_actor]
struct Counter { count: i32 }

#[plexspaces_handlers]
impl Counter {
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &plexspaces_sdk::ActorContext, msg: &plexspaces_sdk::Message) 
        -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }
}

// Spawn using SDK helper (NEVER use RequestContext::internal())
let ctx = RequestContext::new_without_auth("my-tenant".into(), "default".into());
let actor_ref = spawn_with_facets(
    &ctx,
    service_locator.clone(),
    "counter",
    "default",
    Counter { count: 0 },
    vec![],  // facets
).await?;
```

#### 2. Application-Based (Declarative)

Actors are defined in `ApplicationSpec` and spawned automatically. Applications can be:

**Native Rust Applications (Embedded):**
- Actor type is `ChildSpec.actor_identity.actor_type`
- Behaviors must be **explicitly registered** in `BehaviorRegistry` before spawning
- Registration pattern:
  ```rust
  use plexspaces_actor::ServiceLocator;

  // The service locator owns the node's one registry; register the class in the
  // tenant and namespace (the application name) the children spawn in.
  let behavior_registry = node.service_locator().get_behavior_registry().await.unwrap();
  behavior_registry.register_simple(&scope, "my-app", "worker", || async {
      Ok(Box::new(WorkerActor::new()) as Box<dyn Actor>)
  }).await?;
  ```
- `BehaviorRegistry` is used by the framework (and Node) when spawning by actor type name
- If a child's class is not registered, `spawn_actor` and the application start fail with an error naming the class
- Native applications that spawn their actors directly use a spec without children
- Use SDK helper `spawn_with_behavior_type()` with an actor name; the runtime constructs the canonical `ActorId`

**WASM Applications:**
- WASM module is deployed at the **application level** via `DeployApplicationRequest.wasm_module`
- All actors in the supervision tree use the same deployed WASM module
- The **behavior-class** segment comes from **`ChildSpec.actor_identity.actor_type`** (registry / `BehaviorRegistry` key), not from OTP `behavior_kind`
- Instance **name** comes from **`actor_identity.name`**; together with namespace + node they form the canonical **`ActorId`**
- Actors are instantiated from the deployed WASM module using `module_hash`
- Behaviors are **automatically registered** from supervisor tree during `start()` using those **`actor_type`** slugs
- A child with `ChildSpec.supervisor` set is a nested supervisor; every other child is a worker. Neither is the registry key

```protobuf
// Deploy WASM application
message DeployApplicationRequest {
  string application_id = 1;
  string name = 2;
  string version = 3;
  optional WasmModule wasm_module = 4;  // WASM module deployed at application level
  ApplicationSpec config = 5;           // Supervision tree definition
}

message ApplicationSpec {
  string name = 1;
  optional SupervisorSpec supervisor = 2;  // Root supervisor tree
}

message SupervisorSpec {
  SupervisionStrategy strategy = 1;
  repeated ChildSpec children = 2;
}

message ChildSpec {
  // Declaration-time identity: instance name + behavior-class slug (→ ActorId at deploy).
  plexspaces.common.v1.ActorIdentity actor_identity = 1;
  string role = 2;
  map<string, string> args = 3;
  RestartPolicy restart = 4;
  google.protobuf.Duration shutdown_timeout = 5;
  optional SupervisorSpec supervisor = 6;
  repeated plexspaces.common.v1.Facet facets = 7;
  optional string behavior_kind = 8; // OTP model (GenServer, …) — observability only
}
```

#### 3. Virtual Actors (Orleans-Style)

Virtual actors are activated automatically on first message:

```rust
// Create virtual actor facet
let virtual_facet = Box::new(VirtualActorFacet::new(
    serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "lazy"
    }),
    100, // priority
)?);

// Spawn actor using SDK (recommended)
use plexspaces_sdk::{spawn_with_facets, VirtualActorFacet};
#[gen_server_actor(facets = ["virtual_actor"])]
struct UserSession { /* ... */ }

let actor_ref = spawn_with_facets(
    &ctx,
    service_locator,
    "user-123",
    "namespace",
    UserSession::new(),
    vec![Box::new(virtual_facet)],
).await?;

// Actor is addressable but not yet active
// First message triggers activation
let event = cast_message(json!({ "event": "activate" }));
actor_ref.tell(&ctx, event).await?;  // Activates actor automatically
```

### Graceful Shutdown

Actors support graceful shutdown:

1. **Stop Accepting New Messages**: the mailbox is closed to new data messages; a sender gets the message back as `ActorRefError::ActorStopping` (control messages such as `__PING__` are still accepted)
2. **Process Remaining Messages**: the actor handles the message in flight and then everything already queued, for at most the drain timeout (5 s)
3. **Call Terminate Hook**: `terminate()` lifecycle hook is called
4. **Cleanup Resources**: Facets are detached, resources are freed
5. **State Transition**: Actor transitions to `Terminated` state

```rust
// Graceful shutdown
actor.stop().await?;

// Or via supervisor
supervisor.stop_child(&actor_id).await?;
```

**Drain timeout**: messages still queued after the 5 s drain deadline are dropped, logged and counted in `plexspaces_actor_drain_dropped_total`, and a handler still running then is cancelled after another 5 s (its message nacked; an in-memory mailbox cannot redeliver it, so it is counted as dropped too). The asks waiting on the dropped in-memory messages fail at once with `ActorStopped` (not at their own timeout). A durable mailbox keeps both for the next incarnation. An actor whose owner handle is dropped without a stop tears itself down and tells its links `ExitReason::Error("owner dropped")`, so a supervisor applies its restart rules. Crashes, EXIT-signal terminations and supervisor `BrutalKill` do not drain.

**The teardown is cancel-safe**: the sequence above runs in a task of its own, so a caller that times out only stops waiting, and a second stop of an actor that is already being torn down joins the running teardown instead of starting another (`terminate()` runs once).

**Virtual actors** are stopped this way when the pool is full (LRU eviction) and when they are idle (passivation). A message that arrives while the victim drains is not lost: the registry puts it on the instance's bounded successor queue (FIFO) and returns at once, and one task per instance delivers the queue to a freshly activated incarnation after the old one has finished, so a caller cannot tell the actor was evicted and a handler that messages its own draining actor cannot deadlock against the teardown. A full queue fails the send; mail that cannot be delivered is dropped and counted (see [metrics](metrics.md)). Idle passivation stops at most 16 instances at a time and checks idleness again under the activation guard, which it releases before the stop. See [detailed design: virtual actors](detailed-design.md) and the actor crate README, "Draining on a graceful stop".

---

## Supervision System

### Supervision Tree

Supervisors form a hierarchical tree structure:

```mermaid
graph TD
    App[Application]
    RS[Root Supervisor]
    S1[Supervisor 1]
    S2[Supervisor 2]
    A1[Actor 1]
    A2[Actor 2]
    A3[Actor 3]
    A4[Actor 4]
    
    App --> RS
    RS --> S1
    RS --> S2
    S1 --> A1
    S1 --> A2
    S2 --> A3
    S2 --> A4
    
    style App fill:#FF6B6B,stroke:#C92A2A,stroke-width:3px,color:#fff
    style RS fill:#4ECDC4,stroke:#2D9CDB,stroke-width:2px,color:#fff
    style S1 fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
    style S2 fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
    style A1 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style A2 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style A3 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style A4 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
```

### Supervision Strategies

Supervisors use different strategies for handling child failures:

#### OneForOne (Default)

Only the failed child is restarted:

```mermaid
graph LR
    S[Supervisor]
    A1[Actor 1]
    A2[Actor 2 - FAILED]
    A3[Actor 3]
    
    S --> A1
    S --> A2
    S --> A3
    
    A2 -.->|restart| A2R[Actor 2 Restarted]
    
    style A2 fill:#FF6B6B,stroke:#C92A2A,stroke-width:2px,color:#fff
    style A2R fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
```

#### OneForAll

All children are restarted if one fails. The whole group is stopped first, last started first, and only then started again in start order, so a restarted child never runs next to an old-generation sibling it depends on (the budget is charged to the failing child; a temporary sibling is stopped and not restarted):

```mermaid
graph LR
    S[Supervisor]
    A1[Actor 1]
    A2[Actor 2 - FAILED]
    A3[Actor 3]
    
    S --> A1
    S --> A2
    S --> A3
    
    A2 -.->|triggers| A1R[Actor 1 Restarted]
    A2 -.->|triggers| A2R[Actor 2 Restarted]
    A2 -.->|triggers| A3R[Actor 3 Restarted]
    
    style A2 fill:#FF6B6B,stroke:#C92A2A,stroke-width:2px,color:#fff
    style A1R fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style A2R fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style A3R fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
```

#### RestForOne

The failed child and all children started after it are restarted:

```mermaid
graph LR
    S[Supervisor]
    A1[Actor 1]
    A2[Actor 2 - FAILED]
    A3[Actor 3]
    
    S --> A1
    S --> A2
    S --> A3
    
    A2 -.->|triggers| A2R[Actor 2 Restarted]
    A2 -.->|triggers| A3R[Actor 3 Restarted]
    
    style A2 fill:#FF6B6B,stroke:#C92A2A,stroke-width:2px,color:#fff
    style A2R fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style A3R fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
```

### Restart Policies

Each child has a restart policy:

- **Permanent**: Always restart (default for critical actors)
- **Transient**: Restart only on abnormal exit (not on normal termination)
- **Temporary**: Never restart (one-shot actors)

### Restart Intensity

Supervisors track restart intensity to prevent restart loops:

- **Max Restarts**: Maximum number of restarts allowed
- **Max Restart Window**: Time window for counting restarts
- **Exponential Backoff**: A child with the `EXPONENTIAL_BACKOFF` restart policy waits `initial_delay * factor^n` (capped at `max_delay`) before each restart, where `n` is the number of its restarts inside the restart window. The wait uses the tokio clock and does not hold up the restarts of other children
- **Serialized decisions**: A supervisor handles one child failure at a time. When two children of a one-for-all group crash together, the second exit report is recognised as stale after the group was restarted, so the group restarts once
- **Escalation**: When a child supervisor exhausts its budget, its parent restarts that child supervisor within the parent's own budget; when the parent's budget is spent too, the exhaustion is reported to the grandparent, up the tree

```rust
// The first argument is the supervisor's own `ActorId`; it must not equal the id of any of its
// children. The registries come from the node.
let (supervisor, events) = Supervisor::new(
    root_supervisor_id,
    SupervisionStrategy::OneForOne {
        max_restarts: 5,
        within_seconds: 60,
    },
    actor_registry,
    facet_registry,
);
```

---

## Applications

### Application Types

Applications can be:

1. **Library**: Just modules, no processes
2. **Active**: Has supervision tree and processes

### Application Lifecycle

```mermaid
sequenceDiagram
    participant Client
    participant Node
    participant AppManager
    participant App
    participant Supervisor
    
    Client->>Node: Deploy ApplicationSpec
    Node->>AppManager: register_application()
    AppManager->>App: start()
    App->>Supervisor: initialize_supervisor_tree()
    Supervisor->>Supervisor: spawn_children()
    Supervisor-->>App: children spawned
    App-->>Node: application started
    
    Note over Client,Supervisor: Application running...
    
    Client->>Node: Undeploy application
    Node->>AppManager: undeploy_application()
    AppManager->>App: stop()
    App->>Supervisor: shutdown_children()
    Supervisor->>Supervisor: graceful_shutdown()
    Supervisor-->>App: children stopped
    App-->>Node: application stopped
```

#### Applications are named per tenant

`ApplicationManager` keys applications by `(tenant, name)`. Two tenants may deploy the same name and each starts, stops, health-checks and undeploys its own independently. Every operation that names an application (`start`, `stop`, `health_check`, `unregister`, `update_metrics`, `merge_metrics`, `update_actor_count`, `update_supervisor_count`, `with_application`, `get_state`, `get_application_info`, `get_application_metrics`, `list_applications`, ...) takes the caller's `RequestContext` and looks the name up under that context's tenant only; an application of another tenant is `NotFound` (the error carries only the name asked for, never the owning tenant; `get_application_metrics` of such a name answers `Application 'x' not found`), and a context without a tenant, including the system scope, reaches no application. Node-internal paths use the tenant their source names: the release config uses the `tenant_id` of the application spec (or the no-auth tenant when authentication is disabled, the rule a startup deploy registers under), and node shutdown stops every tenant's running applications by their stored keys. The detailed layout is in the [`plexspaces-application` README](../crates/application/README.md).

### ApplicationSpec Example

```protobuf
message ApplicationSpec {
  string name = "my-app";
  string version = "1.0.0";
  ApplicationType type = APPLICATION_TYPE_ACTIVE;
  
  optional SupervisorSpec supervisor = {
    strategy: SUPERVISION_STRATEGY_ONE_FOR_ONE;
    max_restarts: 5;
    max_restart_window: { seconds: 60 };
    
    children: [
      {
        actor_identity: { name: "worker-1", actor_type: "my_worker" };
        restart: RESTART_POLICY_PERMANENT;
        facets: [
          {
            type: "virtual_actor";
            config: { "idle_timeout": "5m" };
            priority: 100;
          }
        ];
      },
      {
        actor_identity: { name: "supervisor-1", actor_type: "supervisor" };
        supervisor: {
          strategy: SUPERVISION_STRATEGY_ONE_FOR_ALL;
          children: [
            {
              actor_identity: { name: "child-1", actor_type: "my_worker" };
            }
          ];
        };
      }
    ];
  };
}
```

---

## Behaviors

**Behaviors** define how actors process messages. They are compile-time traits (zero overhead):

### GenServer Behavior

Erlang/OTP-style request/reply pattern:

The trait is `plexspaces_actor::behavior::GenServer` (`crates/actor/src/behavior/genserver.rs`); use the SDK annotation instead of implementing it by hand:

```rust
use plexspaces_sdk::{gen_server_actor, plexspaces_handlers, handler, json};

#[gen_server_actor]
struct Counter {
    count: i32,
}

#[plexspaces_handlers]
impl Counter {
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &plexspaces_sdk::ActorContext, _msg: &plexspaces_sdk::Message)
        -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        self.count += 1;
        Ok(json!({ "status": "ok" }))
    }

    #[handler("get")]
    async fn get(&mut self, _ctx: &plexspaces_sdk::ActorContext, _msg: &plexspaces_sdk::Message)
        -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        Ok(json!({ "count": self.count }))
    }
}
```

### GenFSM Behavior

Finite state machine (`GenStateMachineBehavior<S, E>` and the `StateHandler<S, E>` trait in `crates/actor/src/behavior/genfsm.rs`); declare it with the SDK annotation:

```rust
#[fsm_actor(states = ["idle", "processing", "done"], initial = "idle")]
struct Processor { /* ... */ }
```

### Behavior Registration

Behaviors must be registered in `BehaviorRegistry` before actors can be spawned using `actor_type` strings. This enables `ActorFactory` to create behaviors dynamically.

#### Embedded Applications (Explicit Registration)

Native Rust applications must explicitly register behaviors:

```rust
use plexspaces_actor::ServiceLocator;

// The service locator owns the node's one registry (required for spawn by type name)
let behavior_registry = node.service_locator().get_behavior_registry().await.unwrap();
behavior_registry.register_simple(&scope, "my-app", "worker", || async {
    Ok(Box::new(WorkerActor::new()) as Box<dyn Actor>)
}).await?;

// In examples and app code, use Node and SDK spawn helpers (spawn, spawn_with_facets).
// Framework code may use ActorFactory for type-name spawn when servicing gRPC spawn requests.
```

#### WASM Applications (Automatic Registration)

WASM applications automatically register behaviors from their supervisor tree during `start()`:

1. Application walks each child’s **`actor_identity`** (`name` + **`actor_type`** behavior class)
2. Each distinct **`actor_type`** slug is registered as a **behavior class** key (alongside virtual metadata when applicable)
3. Behavior constructor creates `WasmActorBehavior` wrapping a WASM instance; **`behavior_kind`** is set separately for OTP observability
4. **`ShardGroups`** and other callers address actors by canonical **`ActorId`** built from identity + deploy context

```protobuf
// ApplicationSpec with supervisor tree (illustrative — see application.proto for full fields)
supervisor: {
  children: [
    {
      actor_identity: { name: "worker-1", actor_type: "my_worker" }
    },
    {
      actor_identity: { name: "processor-1", actor_type: "stream_processor" }
    }
  ]
}
```

After deployment, behavior factories are keyed by **`my_worker`**, **`stream_processor`**, etc., not by conflating **`behavior_kind`** with **`actor_type`**.

#### BehaviorRegistry API

```rust
// `scope` is a RequestContext (tenant + namespace); `owner` is the application that owns the entry.

// Register simple behavior (no arguments)
registry.register_simple(&scope, "my-app", "my_actor", || async {
    Ok(Box::new(MyActor::new()) as Box<dyn Actor>)
}).await?;

// Register behavior with arguments; the constructor also receives the spawn scope
registry.register(&scope, "my-app", "my_actor", |_scope, args: &[u8]| {
    let config: MyConfig = deserialize(args);
    async move { Ok(Box::new(MyActor::new(config?)) as Box<dyn Actor>) }
}).await?;

// Check if behavior is registered in this scope (BehaviorFactory)
if registry.is_registered(&scope, "my_actor").await {
    // Behavior exists
}

// Create behavior instance (BehaviorFactory)
let behavior = registry.create(&scope, "my_actor", &[]).await?;

// List the behaviors registered in this scope
let modules = registry.registered_modules(&scope).await;

// Remove every entry an application registered in this scope (undeploy)
registry.unregister_owner(&scope, "my-app").await;
```

An entry belongs to the first `owner` that registers its (tenant, namespace, class) key; the same owner replaces it and another owner gets `BehaviorFactoryError::AlreadyRegistered`. The `ServiceLocator` owns the node's one registry (`get_behavior_registry()`), so every application registers into it.

**Note**: `BehaviorRegistry` uses interior mutability (`Arc<RwLock<HashMap>>`), so methods take `&self` (not `&mut self`), enabling sharing via `Arc`.

### GenEvent Behavior

Event-driven processing:

```rust
#[event_actor]
struct AuditLogger { /* ... */ }

#[plexspaces_handlers(event)]
impl AuditLogger {
    #[handler("log", cast)]
    async fn handle_log(&mut self, _ctx: &plexspaces_sdk::ActorContext, _msg: &plexspaces_sdk::Message)
        -> Result<(), plexspaces_sdk::BehaviorError> {
        // Process event (fire-and-forget)
        Ok(())
    }
}
```

**WASM**: Event-handler actors deploy with `behavior_kind=GenEvent` and appear in logs as `EventHandler`. See [WASM Deployment](wasm-deployment.md).

---

## Facets

**Facets** are composable runtime capabilities attached to actors. They enable the "one powerful actor" philosophy:

```
Virtual Actor = Actor + VirtualActorFacet
Durable Workflow = Actor (Workflow behavior) + DurabilityFacet
Timer-Based Actor = Actor + TimerFacet
```

### Facet Execution Order

Facets execute in priority order (higher priority = runs first); the default priorities are listed under [Facet Execution Order](#default-priorities):

```mermaid
graph LR
    M[Message] --> F1[Logging Facet<br/>Priority: 900]
    F1 --> F2[Metrics Facet<br/>Priority: 800]
    F2 --> F3[Virtual Actor Facet<br/>Priority: 100]
    F3 --> F4[Durability Facet<br/>Priority: 90]
    F4 --> F5[Timer / Reminder Facets<br/>Priority: 50]
    F5 --> A[Actor Behavior]
    
    style F1 fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
    style F2 fill:#4ECDC4,stroke:#2D9CDB,stroke-width:2px,color:#fff
    style F3 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style F4 fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style F5 fill:#74B9FF,stroke:#0984E3,stroke-width:2px,color:#000
```

### Virtual Actor Facet

Orleans-style automatic activation/deactivation:

**Features**:
- Always addressable (actor ID never changes)
- Automatic activation on first message
- Automatic deactivation after idle timeout
- State preservation during deactivation

**Configuration**:
```json
{
  "idle_timeout": "5m",  // or "300s", defaults to RuntimeConfig.default_virtual_actor_config.idle_timeout
  "activation_strategy": "lazy"  // or "eager", "prewarm", defaults to RuntimeConfig.default_virtual_actor_config.activation_strategy
}
```

**Default Configuration**:
Defaults are provided via `RuntimeConfig.default_virtual_actor_config`:
- `idle_timeout`: 5 minutes (300 seconds) if not specified
- `max_pool_per_actor_type`: 100 instances per actor type (LRU eviction when exceeded)
- `activation_strategy`: `lazy` if not specified

These defaults are applied automatically when creating virtual actors if not explicitly provided.

**Example**:
```rust
use plexspaces_sdk::{spawn_with_facets, VirtualActorFacet, RequestContext};

let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());

// Create virtual actor facet (uses defaults from RuntimeConfig if not specified)
let virtual_facet = Box::new(VirtualActorFacet::new(
    serde_json::json!({
        "idle_timeout": "5m",  // Optional: defaults to RuntimeConfig.default_virtual_actor_config.idle_timeout
        "activation_strategy": "lazy"  // Optional: defaults to RuntimeConfig.default_virtual_actor_config.activation_strategy
    }),
    100, // priority
)?);

// Spawn actor using SDK (recommended)
let actor_ref = spawn_with_facets(
    &ctx,
    service_locator,
    "user-123",
    "namespace",
    UserSession::new(),
    vec![Box::new(virtual_facet)],
).await?;

// Actor is addressable but not yet active
// First message triggers activation
let event = cast_message(json!({ "event": "activate" }));
actor_ref.tell(&ctx, event).await?;  // Activates automatically
```

### Durability Facet

Automatic persistence and recovery (Restate-inspired):

**Features**:
- Event sourcing (complete audit trail)
- Periodic snapshots for fast recovery
- Automatic recovery from failures
- Deterministic replay from any point
- `ctx.run` side effects journaled per step and not repeated on replay (the message in flight at a crash is delivered again)
- Time-travel debugging

**Configuration** (full table in [Durability](durability.md#durabilityconfig)):
```json
{
  "replay_on_activation": true,
  "checkpoint_interval": 1000,
  "cache_side_effects": true,
  "checkpoint_retention_count": 2,
  "auto_truncate": false
}
```

**Example**:
```rust
let durability_facet = Box::new(DurabilityFacet::new(
    journal,
    serde_json::json!({
        "replay_on_activation": true,
        "checkpoint_interval": 1000
    }),
    50, // priority (runs after business logic)
));

// Spawn actor using SDK (recommended)
use plexspaces_sdk::{spawn_with_facets, DurabilityFacet};
#[workflow_actor(facets = ["durability"])]
struct WorkflowActor { /* ... */ }

let actor_ref = spawn_with_facets(
    &ctx,
    service_locator,
    "workflow-1",
    "namespace",
    WorkflowActor::new(),
    vec![Box::new(durability_facet)],
).await?;
```

### Timer Facet

Non-durable, in-memory timers (like `setInterval`):

**Features**:
- Fast (no I/O)
- Lost on actor deactivation
- Millisecond precision
- Use for heartbeats, polling

**Example**:
```rust
// TimerFacet delivers TimerFired messages through the node's ActorService.
let actor_service = service_locator.get_actor_service().await.expect("node registers an ActorService");
let timer_facet = TimerFacet::new(serde_json::json!({}), 200, actor_service);

// Once attached to an actor, register timers on the facet:
timer_facet.register_once("idle_timeout", Duration::from_secs(30)).await?;   // fires once, 30s from now
timer_facet.register_periodic("heartbeat", Duration::from_secs(1)).await?;   // first fire after 1s, then every 1s
timer_facet.unregister_timer("heartbeat").await?;

// A fired timer sends a TimerFired message to the actor. A one-shot timer removes itself
// when it fires, so its name can be registered again.
```

Timers are held in the facet's memory and are cancelled when the facet is detached or the actor
receives an EXIT signal. Declare `timer` in `app-config.toml` to have the node's
`TimerFacetFactory` build the facet.

### Reminder Facet

Durable, persistent reminders (like cron jobs):

**Features**:
- Always durable: stored in the node's journal storage, scoped to the actor's tenant and namespace
- Owned by the node: one node-level dispatcher delivers them, so they fire after the actor (or
  the facet) is gone and wake a deactivated virtual actor
- Delivered at least once: the dispatcher leases a due reminder (30 s) before sending, a failed
  send is retried when the lease expires, so keep `ReminderFired` handlers idempotent
- Use for billing, SLA, cron jobs

**Example**:
```rust
// The node's facet registry builds the facet over the node's journal storage and wires it to
// the node's reminder dispatcher.
let registry = service_locator.get_facet_registry().await?.inner_clone();
let reminder_facet = registry.create_facet("reminder", serde_json::json!({})).await?;

// Reminders are registered on the attached facet (`register_reminder`); a fired reminder sends
// a ReminderFired message to the actor, activating it first if it is inactive.
```

See [Durability](durability.md#reminders) for the lease and delivery semantics.

### Workflows

There is no workflow facet. Durable workflows are actors with the Workflow behavior (`#[workflow_actor]`) plus `DurabilityFacet`, run by the node's `WorkflowRunner`; see [Detailed Design](detailed-design.md) and [Durability](durability.md).

### Capability Facets (Message Interception Pattern)

Capability facets (LockFacet, ProcessGroupFacet, RegistryFacet) use **message interception** to provide capabilities to actors. They intercept messages with specific types and handle them using real backend services from ServiceLocator.

#### LockFacet

Distributed lock coordination for task queues, resource coordination, and leader election.

**Message Types Intercepted**:
- `"acquire_lock"`: Acquire lock with lease duration
- `"release_lock"`: Release lock (requires version)
- `"renew_lock"`: Renew lock lease (heartbeat)
- `"try_acquire_lock"`: Non-blocking lock attempt
- `"get_lock"`: Get current lock state

**Backend**: Uses LockManager from ServiceLocator (configured via node-config/runtimeconfig, not hardcoded)
- MemoryLockManager (single node, testing)
- SqlLockManager (SQLite or PostgreSQL)
- DynamoDBLockManager (distributed)
- RedisLockManager (distributed)

Locks are scoped to the tenant and namespace the actor was spawned with.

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
use plexspaces_sdk::{json, new_message};

let msg = new_message("acquire_lock", json!({
    "lock_key": "job:job-123",
    "holder_id": "worker-1",
    "lease_duration_secs": 300
}));

let reply = actor_ref.ask(&ctx, msg, Duration::from_secs(5)).await?;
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
use plexspaces_sdk::{json, new_message};

let msg = new_message("join_group", json!({
    "group_name": "chat-room-1",
    "actor_id": "user-123",
    "topics": ["general", "announcements"]
}));

let reply = actor_ref.ask(&ctx, msg, Duration::from_secs(5)).await?;
// ProcessGroupFacet handled the operation
```

#### RegistryFacet

Service discovery and object registration.

**Message Types Intercepted**:
- `"register_object"`: Register an object in the registry
- `"unregister_object"`: Unregister an object
- `"lookup_object"`: Lookup an object by ID
- `"discover_objects"`: Discover objects with filters (JSON: `offset`, then `limit`)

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
use plexspaces_sdk::{json, new_message};

let msg = new_message("register_object", json!({
    "object_id": "payment-service",
    "object_type": "Service",
    "grpc_address": "http://payment-service:50051"
}));

let reply = actor_ref.ask(&ctx, msg, Duration::from_secs(5)).await?;
// RegistryFacet handled the operation
```

**Design Pattern**:
- Facets intercept messages in `before_method()` hook
- Return `InterceptResult::ShortCircuit(data)` to handle operation
- Actor's `handle()` method is never called for intercepted messages
- Works for both Rust and WASM actors (they all send messages)

---

## Linking and Monitoring

### Monitoring (One-Way)

Supervisor monitors child. When child dies, supervisor is notified (but doesn't die):

```mermaid
sequenceDiagram
    participant Supervisor
    participant Child
    participant Registry
    
    Supervisor->>Registry: monitor(ctx, child_id, supervisor_id)
    Registry-->>Supervisor: MonitorRef
    
    Note over Supervisor,Child: Child running...
    
    Child->>Child: crashes
    Registry->>Supervisor: TerminationNotification
```

**Characteristics**:
- One-way: Child dies → Supervisor notified
- Supervisor doesn't die if child dies
- Multiple supervisors can monitor the same actor

### Multi-node monitoring

- **Where state lives:** Monitor entries are stored on the **node that hosts the monitored actor** (`actor_id`). `Node::monitor` (or gRPC `MonitorActor` against that node) registers `supervisor_id` there.
- **How `__DOWN__` is delivered:** When that node runs `ActorRegistry::handle_actor_termination`, it sends a **`__DOWN__` mailbox message** to each monitoring actor’s canonical `ActorId` via `ActorRegistry::tell`. For a supervisor on another node, `tell` routes over **gRPC** (`ActorService` / `SendMessage`), same family of path as remote `ActorRef::tell`.
- **RequestContext flow:** The monitor registration stores the caller’s `RequestContext`. On remote `__DOWN__` delivery, the framework reuses that stored context so **tenant_id** remains the one derived from the verified JWT at the original API boundary and **namespace** remains the one supplied by the gRPC request when the monitor was established.
- **Demonitor:** `DemonitorActor` (or local `demonitor`) runs on the **monitored actor’s host** and removes the entry; the caller must pass the `monitor_ref` returned from `MonitorActor`.
- **Proto `supervisor_callback`:** Required on the wire; the Rust server does not use it for DOWN delivery (DOWN goes to `supervisor_id`’s mailbox). See `MonitorActorRequest` in `actor_runtime.proto`.

### Linking (Two-Way)

Bidirectional link. If one actor dies abnormally, the other dies too:

```mermaid
sequenceDiagram
    participant Actor1
    participant Actor2
    participant Registry
    
    Actor1->>Registry: link(ctx, actor1_id, actor2_id)
    Registry->>Registry: Create bidirectional link
    
    Note over Actor1,Actor2: Both actors running...
    
    Actor1->>Actor1: crashes abnormally
    Registry->>Actor2: Exit signal abnormal
    Actor2->>Actor2: terminates
```

**Characteristics**:
- Bidirectional: If A links to B, B is linked to A
- Cascading: If A dies abnormally, B dies; if B dies abnormally, A dies
- Only propagates abnormal deaths (not "normal" shutdowns)
- Used internally by supervision (parent-child relationships)

**Cross-node `link`:** `Node::link` may contact **both** hosts via `ActorService`. Each node’s `NodeRegistry` must register **itself** and **peers** so RPC addresses resolve (integration tests mirror this).

**Example** (high-level API; `RequestContext` is always first after `&self`, same as `monitor` / `demonitor`):

```rust
use plexspaces_actor::{ActorId, RequestContext};
// `node` is the PlexSpaces `Node` where the call is made (location-transparent routing).
let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
node
    .link(
        &ctx,
        &ActorId::from_canonical("actor1//gen_server::default@node1")?,
        &ActorId::from_canonical("actor2//gen_server::default@node2")?,
    )
    .await?;

// If actor1 dies abnormally, actor2 also dies (and vice versa for abnormal exits).
```

`ActorRegistry::link`, `unlink`, `monitor`, and `demonitor` take the same `&RequestContext` first (then actor ids) and route locally or via `ActorService` gRPC like `tell` / `ask`. For **same-node** tests you may call `actor_registry.local_link` / `local_monitor` when you intentionally bypass remote routing.

---

## Message Passing

### Tell Pattern (Fire-and-Forget)

Async, non-blocking message sending:

```rust
use plexspaces_sdk::{spawn, cast_message, json};

let actor_ref = spawn(&ctx, service_locator, actor_id, "namespace", Counter::new()).await?;
let event = cast_message(json!({ "action": "increment" }));
actor_ref.tell(&ctx, event).await?;
```

**Characteristics**:
- Async, non-blocking
- No response expected
- Best-effort delivery

### Ask Pattern (Request-Reply)

Async, but waits for response:

```rust
use plexspaces_sdk::{call_message, json};

let request = call_message(json!({ "action": "get_count" }));
let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
```

**Characteristics**:
- Async, but waits for response
- Timeout-based
- Uses correlation IDs for reply matching

#### Ask Implementations

There are two distinct `ask()` implementations in the system, each serving a different layer:

**1. `core::MessageSender::ask()` (Framework-Level)**

Used by `ActorRef` for framework-level request-reply. This is the primary ask implementation that handles correlation ID creation, oneshot channel setup for reply matching, and timeout enforcement. All internal actor-to-actor communication uses this path.

```rust
// ActorRef uses core::MessageSender::ask() internally
let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
```

**2. `wasm_runtime::GuestMessageSender::ask()` (WASM Host Functions)**

Used by WASM host functions to provide JSON-in/JSON-out ask semantics. When a WASM actor calls the `ask` host function, this implementation:
1. Accepts a JSON request from the WASM guest
2. Reconstructs `RequestContext` from the registered sender actor so routing keeps the actor’s tenant/namespace scope
3. Routes the local request through `ActorRegistry::ask()`
4. Lets the registry activate virtual actors on demand before delivering to the target runtime
5. Returns the JSON response back to the WASM guest

```rust
// WASM guest calls host function: ask(target_actor_id, json_payload)
// Internally, the host routes local delivery through ActorRegistry::ask()
// so activation and reply handling stay centralized.
```

This two-layer design keeps the core ask pattern clean while allowing WASM actors to use a simplified JSON-based interface without needing direct `ActorRef` handles.

#### Configurable Timeout

HTTP ask operations (via the REST API) support a configurable timeout through the `?timeout=<seconds>` query parameter:

- **Default**: 5 seconds
- **Maximum**: 3600 seconds (1 hour)
- **Usage**: `POST /api/v1/actors/{namespace}/{actor_type}/ask?timeout=30`

```bash
# Ask with default 5-second timeout
curl -X POST http://localhost:8000/api/v1/actors/default/counter/ask \
  -H "Content-Type: application/json" \
  -d '{"action": "get_count"}'

# Ask with custom 30-second timeout
curl -X POST "http://localhost:8000/api/v1/actors/default/counter/ask?timeout=30" \
  -H "Content-Type: application/json" \
  -d '{"action": "get_count"}'
```

### Message Routing

Messages are routed automatically based on actor location:

```mermaid
graph TB
    Sender[ActorRef]
    Route[Routing Layer]
    AR[ActorRegistry]
    RS["Remote Service"]
    
    Sender -->|tell/ask| Route
    Route --> Local{Local Node?}
    
    Local -->|Yes| AR
    Local -->|No| RS
    AR -->|activate if needed| MB[Mailbox]
    RS -->|node registry lookup| GRPC[gRPC Client]
    MB --> Actor[Actor]
    GRPC --> Remote[Remote Node]
    Remote --> RemoteActor[Remote Actor]
    
    style Sender fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style Route fill:#74B9FF,stroke:#0984E3,stroke-width:2px,color:#000
    style AR fill:#6C5CE7,stroke:#4834D4,stroke-width:2px,color:#fff
    style MB fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style GRPC fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
```

**Routing Details**:
- **Local Actors**: Direct local-runtime delivery through the registered `ActorRef`
- **Remote Actors**: gRPC via ActorService (location-transparent)
- **Connection Pooling**: `GrpcConnectionManager` keeps a bounded pool of lazily connected channels per service type and node, handed out round-robin (default 2 channels)
- **Failure Handling**: A failed remote hop returns `RemoteNodeUnavailable` to the caller; the routing layer does not retry (retry and backoff are the caller's policy)

---

## ActorRegistry Registration

### Registration During Supervision

Actors are registered in the `ActorRegistry` during `supervisor.add_child()`. Registration stores a scope-aware `ActorRef` entry keyed by `(tenant_id, namespace, actor_id)`. For local actors, the same registered `ActorRef` is enriched with an internal runtime state handle so lifecycle/state operations do not require a separate instance map. This registration is what enables `ActorRegistry::tell()` and `ActorRegistry::ask()` to resolve local delivery and virtual activation consistently.

```rust
// During supervisor.add_child(), the actor is registered:
// 1. Actor ID "worker//worker::my-app@node1" is parsed
// 2. Namespace "my-app" is read from the structured ID
// 3. ActorRef is registered in ActorRegistry under scope (tenant, namespace, actor_id)
// 4. ActorRegistry::tell()/ask() can now route to "worker//worker::my-app@node1"

supervisor.add_child(child_spec).await?;
// Actor is now registered and routable via ActorRegistry
```

### Namespace Isolation

Namespace is a fundamental isolation boundary in the actor system. It is extracted from the canonical actor ID format (`name//actor_type::namespace@node_id`) and stored as part of the scope key for each registered actor entry.

**Key behaviors**:

- **WASM actors** always include namespace in their actor ID (e.g., `worker//worker::my-wasm-app@node1`)
- **Namespace extraction** happens at registration time during `supervisor.add_child()`
- **Stop operations** validate namespace boundaries -- an actor can only be stopped by operations within the same namespace
- **Undeploy operations** validate namespace boundaries -- undeploying an application only affects actors within that application's namespace
- **Lookup operations** can filter by namespace to scope actor discovery

```rust
// Namespace is extracted from actor ID and used in the registry scope key
// Actor ID: "worker//worker::my-app@node1"
//   name:       "worker"
//   actor_type: "worker"
//   namespace:  "my-app"
//   node_id:    "node1"

// Stop/undeploy operations enforce namespace boundaries:
// - stop_actor("worker//worker::my-app@node1") validates the caller's namespace matches "my-app"
// - undeploy_application("my-app") only stops actors with namespace "my-app"
```

This ensures that multi-tenant deployments maintain strict isolation -- actors in one namespace cannot interfere with actors in another namespace.

---

## Observability

### Metrics

PlexSpaces exposes comprehensive metrics in Prometheus format:

#### Unified collection

Counters and gauges are recorded with the in-process `metrics` crate and rendered as Prometheus text from a single process-wide handle installed via `metrics_service::install_metrics_recorder` (see [Metrics and Prometheus export](metrics.md)). `MetricsService` and every in-process reader (through `MetricsServiceAccess`, injected by the node) share that handle. Node and actor aggregates for the dashboard and `NodeService.GetMetrics` are derived from that exposition (plus sysinfo for host resources), not from a second in-memory metrics store. Actor registry updates Prometheus counters for spawn/active alongside mailbox lifecycle.

#### Actor Metrics

- `plexspaces_actor_spawn_total` (counter) - Actors created
- `plexspaces_actor_active` (gauge) - Currently active actors
- `plexspaces_actor_messages_received_total` / `plexspaces_actor_messages_processed_total{outcome}` (counters) - Messages received and handler results, by bounded `message_type`
- `plexspaces_actor_message_processing_duration_seconds` (histogram) - Handler latency
- `plexspaces_actor_message_processing_errors_total{reason}` (counter) - Handler failures by error variant

All carry `tenant_id` and `namespace`; the actor id and type are never labels. The full catalog is in [Metrics](metrics.md).

#### Supervision Metrics

- `plexspaces_supervisor_child_started_total`, `plexspaces_supervisor_child_restarted_total`, `plexspaces_supervisor_child_shutdown_total` (counters) - Child starts, restarts and shutdowns, labelled by `tenant_id` and `namespace` (the supervisor and child ids are never labels)
- `SupervisorStats.failure_patterns` - Failures by exit-reason kind (a closed set), not by message text

#### Routing Metrics

- `plexspaces_actor_messages_routed_total`, `plexspaces_actor_message_routing_duration_seconds` - Messages routed (local or remote) and their latency, per tenant and target namespace
- `plexspaces_actor_registry_tell_total{outcome}`, `plexspaces_actor_ref_ask_total{outcome}`, `plexspaces_actor_ask_errors_total{reason}`, `plexspaces_actor_tell_reliable_total{outcome}` - Tell and ask outcomes with closed-set labels
- Scopes without a registered actor share one `other` series set, so a caller cannot create series by naming namespaces

### Prometheus Export

```bash
# Scrape metrics (authentication off; with authentication on add
# -H "Authorization: Bearer $PLEXSPACES_TOKEN", see docs/metrics.md)
curl http://localhost:8000/metrics

# Prometheus configuration
scrape_configs:
  - job_name: 'plexspaces'
    static_configs:
      - targets: ['localhost:8000']
```

### Logging

Structured logging using `tracing`:

```rust
use tracing::{info, error, warn, debug};

info!(actor_id = %actor_id, "Actor spawned");
error!(actor_id = %actor_id, error = %e, "Actor failed");
warn!(actor_id = %actor_id, "Actor restarting");
debug!(actor_id = %actor_id, message_count = count, "Processing messages");
```

### Health Checks

**HTTP**: the node serves no health route (`/health/*`, `/api/v1/health` and the like do not
exist). Probe it through the standard gRPC health service `grpc.health.v1.Health/Check`
(open without a token) or the public dashboard page `GET /dashboard`.

**gRPC Endpoints** (via `SystemService`):
- `SystemService.liveness_probe()` - Liveness check (is node alive?)
- `SystemService.readiness_probe()` - Readiness check (is node ready?)
- `SystemService.startup_probe()` - Startup check (is initialization complete?)

**SDK Health-Aware Connection**:
The SDK's `NodeClient` uses these health checks for production-grade connection:
- Pre-checks liveness before connecting (avoids unnecessary attempts)
- Waits for readiness after connecting (ensures node is ready)
- Exponential backoff with jitter for retries
- Parallel health checks for multi-node connections

See [SDK Documentation](../docs/sdk.md#node-connectivity-health-aware-connection) for usage examples.

### Dashboard

Internal dashboard available at `/dashboard` showing:
- **Home Page**: Aggregated metrics across all nodes (clusters, nodes, tenants, apps, actors by type)
- **Node Page**: Detailed metrics and data tables for individual nodes
- **Real-time Updates**: Auto-polling every 5 seconds
- **System Metrics**: CPU, memory, uptime, peer nodes, message counts
- **Dependency Health**: Monitor external dependencies (PostgreSQL, Redis, Kafka, etc.)
- **Actor Metrics**: Active actors by type, message counts, error rates, behavior kind
- **Object Registry**: Searchable table of all registered objects (actors, services, VMs, workflows) with health status
- **Key/Value Store**: Browse KV entries with prefix filter and value preview
- **Tuple Space**: Summary of all tuple spaces with counts and sample tuples
- **Blobs**: Browse stored blobs with metadata, download via presigned URL
- **Service Links**: Configured outbound HTTP/gRPC service dependencies
- **Metrics Table**: All Prometheus metrics with label filtering
- **Multi-node Support**: Any table can target a remote node via `node_id` query param

**Access**: `GET /dashboard` or `GET /api/v1/dashboard/summary`

**Tenant Isolation**: Tables show only tenant-scoped data when `x-tenant-id` is set; admin role sees all tenants.

### OpenTelemetry Integration

**Current State**: Basic tracing support via `tracing` crate.

**Future Enhancement**: Full OpenTelemetry integration with:
- Trace context propagation across actors
- Automatic span creation for actor operations
- Trace export to Jaeger/Zipkin
- Distributed tracing for multi-actor workflows

---

## Examples

### Example 1: Simple Counter Actor

```rust
use plexspaces_sdk::{
    gen_server_actor, handler, json, plexspaces_handlers, spawn, ActorContext, BehaviorError,
    Message,
};

#[gen_server_actor]
struct Counter {
    count: i32,
}

#[plexspaces_handlers]
impl Counter {
    #[handler("increment")]
    async fn increment(
        &mut self,
        _ctx: &ActorContext,
        _msg: &Message,
    ) -> Result<serde_json::Value, BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }

    #[handler("get")]
    async fn get(
        &self,
        _ctx: &ActorContext,
        _msg: &Message,
    ) -> Result<serde_json::Value, BehaviorError> {
        Ok(json!({ "count": self.count }))
    }
}

// Spawn actor using SDK (recommended)
let actor_ref = spawn(&ctx, service_locator, "counter", "namespace", Counter::new()).await?;

// Send messages using SDK helpers
let event = cast_message(json!({ "action": "increment" }));
actor_ref.tell(&ctx, event).await?;
let request = call_message(json!({ "action": "get" }));
let count = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
```

### Example 2: Virtual Actor with Timer

```rust
// Create virtual actor with timer facet
let virtual_facet = Box::new(VirtualActorFacet::new(
    serde_json::json!({ "idle_timeout": "5m" }),
    100,
)?);

let actor_service = service_locator.get_actor_service().await.expect("node registers an ActorService");
let timer_facet = Box::new(TimerFacet::new(serde_json::json!({}), 200, actor_service));
// After spawning, register timers through the facet:
// timer_facet.register_periodic("heartbeat", Duration::from_secs(1)).await?;

// Spawn actor using SDK (recommended)
use plexspaces_sdk::{spawn_with_facets, VirtualActorFacet, TimerFacet};
#[actor(facets = ["virtual_actor", "timer"])]
struct UserSession { /* ... */ }

let actor_ref = spawn_with_facets(
    &ctx,
    service_locator,
    "session-123",
    "namespace",
    UserSession::new(),
    vec![Box::new(virtual_facet), Box::new(timer_facet)],
).await?;

// Actor is virtual - activated on first message
// The heartbeat timer fires every second while the actor is active
```

### Example 3: Durable Workflow Actor

```rust
// Create durable workflow actor
let durability_facet = Box::new(DurabilityFacet::new(
    journal,
    serde_json::json!({
        "replay_on_activation": true
    }),
    50,
));

// Spawn actor using SDK (recommended)
use plexspaces_sdk::{spawn_with_facets, DurabilityFacet};
#[workflow_actor(facets = ["durability"])]
struct OrderWorkflow { /* ... */ }

let actor_ref = spawn_with_facets(
    &ctx,
    service_locator,
    "workflow-1",
    "namespace",
    OrderWorkflow::new(),
    vec![Box::new(durability_facet)],
).await?;

// Workflow is durable - survives crashes and restarts
// State is automatically persisted and replayed
```

### Example 4: Supervised Actor Tree (WASM Application)

```protobuf
// Deploy WASM application with supervision tree
message DeployApplicationRequest {
  application_id: "my-app";
  name: "my-app";
  version: "1.0.0";
  wasm_module: {
    name: "my-app";
    version: "1.0.0";
    module_bytes: <WASM bytes>;
  };
  config: {
    name: "my-app";
    version: "1.0.0";
    type: APPLICATION_TYPE_ACTIVE;
    supervisor: {
      strategy: SUPERVISION_STRATEGY_ONE_FOR_ONE;
      max_restarts: 5;
      children: [
        {
          actor_identity: { name: "worker-1", actor_type: "my_worker" };
          restart: RESTART_POLICY_PERMANENT;
          facets: [
            {
              type: "virtual_actor";
              config: { "idle_timeout": "5m" };
            }
          ];
        },
        {
          actor_identity: { name: "supervisor-1", actor_type: "supervisor" };
          supervisor: {
            strategy: SUPERVISION_STRATEGY_ONE_FOR_ALL;
            children: [
              {
                actor_identity: { name: "child-1", actor_type: "my_worker" };
              }
            ];
          };
        }
      ];
    };
  };
}
```

**Note:** Actor type is derived from `child.id` for both native Rust and WASM applications.

---

## State Transition Rules

### Valid State Transitions

```mermaid
stateDiagram-v2
    [*] --> Creating: instance created
    Creating --> Activating: start()
    Activating --> Active: init() succeeds, facets notified
    Activating --> Failed: init() fails
    Active --> Stopping: stop()
    Inactive --> Stopping: stop()
    Stopping --> Deactivating: teardown (drain, terminate, detach facets)
    Deactivating --> Terminated: deactivation complete
    Terminated --> [*]
```

These are the transitions of `ActorInstance` (`crates/actor/src/actor_instance/state.rs`, `startup.rs`, `lifecycle.rs`, `shutdown.rs`): `start()` runs only from `Creating`, `stop()` only from `Active` or `Inactive`, and an actor whose `init()` fails is never registered. A supervisor restart creates a new instance instead of moving a `Failed` one back to `Active`.

### State-Specific Behaviors

- **Creating**: Actor is created but not started, cannot receive messages
- **Activating**: Running `init()` and the facet start hooks, cannot receive messages
- **Active**: Processing messages normally
- **Stopping**: Teardown in progress: the mailbox is closed to new messages and queued ones are drained within a bounded time, then facets and behavior are terminated
- **Deactivating**: Final step before `Terminated` (`on_deactivate`), after the facets are detached
- **Inactive**: The state `GetActorStates` reports for an actor that is registered but has no live state handle (for example a virtual actor that is not activated); it is activated on demand by the next message
- **Migrating**: Defined in the `ActorState` enum for node migration; no code path sets it
- **Failed**: `init()` failed; the error message is available through `ActorInstance::error_message`
- **Terminated**: Permanently stopped, cannot be restarted

---

## Best Practices

### 1. Use Virtual Actors for Stateless Services

Virtual actors are ideal for:
- User sessions
- Game sessions
- Stateful services with millions of instances
- Services that can be deactivated when idle

### 2. Use Durability Facet for Critical Workflows

Always use durability facet for:
- Financial transactions
- Order processing
- Multi-step workflows
- Any operation that must not be lost

### 3. Choose Appropriate Supervision Strategy

- **OneForOne**: Independent workers (default)
- **OneForAll**: Tightly coupled workers (all must restart together)
- **RestForOne**: Workers with dependencies (restart failed and dependent)

### 4. Set Appropriate Restart Policies

- **Permanent**: Critical actors that must always be running
- **Transient**: Actors that can fail but should restart on error
- **Temporary**: One-shot actors that shouldn't restart

### 5. Use Facets for Capabilities

Instead of creating specialized actor types, use facets:
- Virtual Actor = Actor + VirtualActorFacet
- Durable Actor = Actor + DurabilityFacet
- Timer Actor = Actor + TimerFacet

### 6. Monitor Actor Health

Use metrics and health checks to monitor:
- Actor spawn rate
- Message processing latency
- Error rates
- Restart frequency

### 7. Graceful Shutdown

Always implement graceful shutdown:
- Stop accepting new messages
- Process remaining messages
- Clean up resources
- Respect shutdown timeout

---

## Facet Execution Order

Facets execute in a well-defined interceptor chain based on priority (higher priority runs first before the actor; the after-hooks run in reverse order):

```mermaid
graph LR
    M[Message] --> F1[Logging Facet<br/>Priority: 900]
    F1 --> F2[Metrics Facet<br/>Priority: 800]
    F2 --> F3[Virtual Actor Facet<br/>Priority: 100]
    F3 --> F4[Durability Facet<br/>Priority: 90]
    F4 --> F5[Timer / Reminder Facets<br/>Priority: 50]
    F5 --> A[Actor Behavior]
    
    style F1 fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
    style F2 fill:#4ECDC4,stroke:#2D9CDB,stroke-width:2px,color:#fff
    style F3 fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style F4 fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style F5 fill:#74B9FF,stroke:#0984E3,stroke-width:2px,color:#000
```

### Default priorities

A facet's priority is the `priority` of its configuration, else the default of its type; equal priorities keep their attach order.

| Facet | Default priority |
|-------|------------------|
| `logging` | 900 |
| `metrics` | 800 |
| `virtual_actor` | 100 |
| `schema_validation` | 95 |
| `durability` | 90 |
| `execution_trace` | 85 |
| `timer`, `reminder` | 50 |
| `locks`, `process_group`, `registry`, `keyvalue`, `transaction` (capability facets, message interception) | 30 |
| `streaming`, `stateless_worker` | 25 |
| `http_client`, `blob_storage`, `secrets` | 20 |
| `event_emitter` | 10 |

### Facet Interceptor Chain

Each facet's `before_method` returns an `InterceptResult`:
- **`Continue`**: Pass the message to the next facet
- **`ReplaceArgs`**: Change the message arguments before the next facet and the actor see them
- **`ShortCircuit`**: Stop here and return the given result without calling the actor (the capability facets and caches answer this way); the sender gets a normal reply
- **`Reject(FacetRejection)`**: Stop here and refuse the message. The `FacetRejection` carries a `FacetRejectionCode` (`INVALID_ARGUMENT`, `FAILED_PRECONDITION`, `PERMISSION_DENIED`, `RESOURCE_EXHAUSTED`, `ABORTED`) and a message. The handler does not run; facets that already saw the message (durability) get the error-path close, so recovery does not replay it. An ask receives an `error_reply` whose JSON payload is `{"error": <message>, "success": false, "code": <lowercase code>}`; a cast is logged at `warn` and the actor keeps running. The message is counted in `plexspaces_actor_messages_rejected_total{facet,code}` and as `processed_total{outcome="rejected"}`, never as a success.
- **`ReplaceResult`**: Replace the actor's result (valid in `after_method` only)

A result a stage cannot honour (`ReplaceResult` from `before_method`; `ReplaceArgs`, `ShortCircuit` or `Reject` from `after_method`) is a facet error: it is logged at `warn`, counted as an `error` intercept, and handled like any other facet error (a before-method error stops the message, an after-method error is counted in `plexspaces_actor_after_method_errors_total`).

A facet that returns an error stops processing and the error reaches the caller.

**Why a separate `Reject`**: a `ShortCircuit` that carries error JSON is indistinguishable from a successful answer, so the runtime could not count it as a failure, close it through the error path or give the asker a typed error. A generic error type per facet was rejected: the runtime cannot map an arbitrary facet error to a reply or a metric label, so the closed code enum is the shared contract.

---

## Virtual Actor Activation Details

### Actor Address Formats

PlexSpaces supports three address formats at HTTP and gRPC boundaries:

| Format | Example | Behavior |
|--------|---------|----------|
| `instance_name:actor_type` | `cart-1:abstractions` | O(1) lookup for a named instance. If the actor is not live and the type is registered as virtual, it is activated on demand. |
| bare `actor_type` | `gen_server` | Picks a random live instance of that type (load-balancing across a pre-warmed pool). |
| canonical | `cart-1//abstractions::default@node1` | Used internally; passed through as-is at boundaries. |

The convention is **instance name first, actor type second** — this mirrors `ActorId::new(name, actor_type, ...)` and makes the hot path a single O(1) HashMap lookup.

**HTTP URL**:
```
POST /api/v1/actors/{namespace}/{instance_name}:{actor_type}/ask
```

Examples:
```bash
# Named regular actor
curl -X POST .../api/v1/actors/default/cart-1:abstractions/ask

# Named virtual actor (activated on demand if not live)
curl -X POST .../api/v1/actors/default/session-42:user-session/ask

# Bare type — routes to any live instance
curl -X POST .../api/v1/actors/default/gen_server/ask
```

**gRPC `AskReplyRequest`** — always use explicit fields:
```rust
// Explicit fields — the only supported form for gRPC
AskReplyRequest { actor_type: "abstractions".to_string(), actor_name: "cart-1".to_string(), .. }
```

### AskReply and SendMessage APIs

Virtual actors are activated on demand through `AskReply` and `SendMessage`. Supply `actor_name` and `actor_type` as separate fields to target a specific instance; the framework activates it if not already live.

```rust
use plexspaces_proto::actor::v1::{actor_service_client::ActorServiceClient, AskReplyRequest};
use tonic::Request;

let mut client = ActorServiceClient::connect("http://localhost:9000").await?;

let request = AskReplyRequest {
    namespace: "default".to_string(),
    actor_name: "user-123".to_string(),
    actor_type: "user-session".to_string(),
    http_method: "GET".to_string(),
    payload: vec![],
    ..Default::default()
};

let response = client.ask_reply(Request::new(request)).await?;
let response_inner = response.into_inner();

println!("Actor ID: {}", response_inner.actor_id);
println!("Success: {}", response_inner.success);
```

**Behavior:**
- The target is `actor_name:actor_type` (or the bare `actor_type` when `actor_name` is empty); the reply carries the resolved canonical `actor_id`.
- A live instance receives the message directly.
- A named instance that is not live and whose type is registered as virtual is activated before delivery.
- A target that matches no live or virtual actor is `NOT_FOUND`.
- `timeout` unset means 5 seconds.

**Use Cases:**
- Virtual actor activation on first access
- Lazy initialization of actors

### Activation Strategies

Virtual actors support three activation strategies:

1. **Lazy** (Default): Activate on first message
2. **Eager**: Activate immediately after creation
3. **Prewarm**: Activate at spawn, like Eager (`virtual_spawn.rs` starts both eagerly)

### Activation Process

```mermaid
sequenceDiagram
    participant Client
    participant Registry as ActorRegistry
    participant Manager as VirtualActorManager
    participant Actor
    
    Client->>Registry: tell(message)
    alt Actor is not live
        Registry->>Manager: activate from the registered definition
        Manager->>Actor: spawn, init, facets attached
        Actor-->>Registry: Active
        Registry->>Actor: deliver message
    else Actor is live
        Registry->>Actor: deliver message
    end
    Actor-->>Client: response (if ask)
```

The `VirtualActorFacet` only tracks lifecycle state (activation count, idle timeout); the node performs the activation and deactivation (`crates/journaling/src/virtual_actor_facet.rs`).

### State Loading/Saving

The virtual actor facet persists nothing itself. An actor that must keep state across deactivation also carries the `durability` facet, which journals messages and checkpoints and recovers state by replay (see [Durability](durability.md)).

---

## Message Routing Details

### Routing Decision Logic

```mermaid
graph TB
    Sender[ActorRef]
    Route[Routing Layer]
    AR[ActorRegistry]
    RS["Remote Service"]
    
    Sender -->|tell/ask| Route
    Route --> Local{Local Node?}
    
    Local -->|Yes| AR
    Local -->|No| RS
    AR -->|activate if needed| MB[Mailbox]
    RS -->|node registry lookup| GRPC[gRPC Client]
    MB --> Actor[Actor]
    GRPC --> Remote[Remote Node]
    Remote --> RemoteActor[Remote Actor]
    
    style Sender fill:#AA96DA,stroke:#C44569,stroke-width:2px,color:#fff
    style Route fill:#74B9FF,stroke:#0984E3,stroke-width:2px,color:#000
    style AR fill:#6C5CE7,stroke:#4834D4,stroke-width:2px,color:#fff
    style MB fill:#95E1D3,stroke:#2D9CDB,stroke-width:2px,color:#000
    style GRPC fill:#FCE38A,stroke:#F38181,stroke-width:2px,color:#000
```

### gRPC Connection Pooling

- **Pool**: one pool per (service type, node id) in `GrpcConnectionManager` (`crates/actor/src/grpc_connection_manager.rs`)
- **Lazy connect**: a channel opens its connection on the first RPC
- **Bounded**: the pool grows to `pool_size` channels (default 2) and hands them out round-robin, so file-descriptor use is bounded by `pool_size x service types x nodes`

### Network Failure Handling

- **Failed remote hop**: `ActorRegistry::tell` / `ask` return `ActorRegistryError::RemoteNodeUnavailable` (a fixed text, the transport detail goes to the debug log); the routing layer does not retry, so retries and circuit breaking belong to the caller
- **Timeout**: `ask` takes a per-call timeout and returns `ActorRefError::Timeout` when no reply arrives in time

---

## Supervision Tree Building

### Spawning the Tree from an Application

An application spawns the actors of its `SupervisorSpec` in `initialize_supervisor_tree` (`crates/application/src/application_impl.rs`):

```mermaid
sequenceDiagram
    participant App
    participant Builder
    participant Factory
    
    App->>Builder: initialize_supervisor_tree(spec)
    
    loop For each child in spec order
        Builder->>Factory: spawn_actor (worker or nested supervisor)
        Factory-->>Builder: actor_id
        opt child is a nested supervisor
            Builder->>Builder: initialize_supervisor_tree(nested spec)
        end
    end
    
    Builder-->>App: spawned actor ids
```

- **Order**: children are spawned in spec order and a nested supervisor's children are spawned right after it (depth first), not level by level.
- **Namespace**: the namespace of every spawned actor is the application name.
- **Class registration**: each child's actor class must be registered in the locator's behavior registry under the application's tenant and name; an unregistered class fails the start and names the class.

### Starting a Supervisor

`Supervisor::start` (`crates/actor/src/supervisor/tree/lifecycle.rs`) starts bottom-up: nested supervisors start first, then it verifies that its actors started. A failure rolls back everything started so far, in reverse order, and `start` returns the error. On success it returns a lifetime task that parks without polling; child failure handling is event-driven (`handle_failure()` is invoked when an actor task exits and applies the restart strategy). The restart budget, backoff and escalation that decision follows are described in [Restart Intensity](#restart-intensity).

### Parent-Child Relationships

- **Registration**: `add_child` records the child under its supervisor in the `ActorRegistry` hierarchy (`register_parent_child`); `remove_child` unregisters it.

---

## Summary

The PlexSpaces unified actor system provides:

✅ **One Powerful Abstraction**: Single actor type with composable facets  
✅ **Location Transparency**: Same API for local and remote actors  
✅ **Fault Tolerance**: "Let it crash" with automatic recovery  
✅ **Composable Capabilities**: Dynamic facets enable capabilities without new actor types  
✅ **Production Ready**: Built-in observability, metrics, and health checks  
✅ **Research-Backed**: Patterns from Erlang/OTP, Orleans, Restate, Temporal, Dapr  

### Key Takeaways

1. **Unified Model**: All actors share the same core structure; differences come from facets
2. **Virtual Actors**: Orleans-style activation/deactivation for millions of instances
3. **Durable Execution**: Restate-style journaling (at-least-once for the message in flight at a crash, effectively-once per completed `ctx.run` step)
4. **Supervision Trees**: Erlang/OTP-style fault tolerance with restart strategies
5. **Facet System**: wasmCloud-style composable capabilities
6. **Observability**: Prometheus metrics, structured logging, health checks

### Next Steps

- Explore [Examples](../examples/README.md) for practical usage patterns
- Check [Getting Started](getting-started.md) to build your first actor

---

## Related Documentation

- [Architecture Overview](architecture.md) - System architecture
- [Concepts](concepts.md) - Core concepts
- [Getting Started](getting-started.md) - Quick start guide
- [Examples](../examples/README.md) - More examples
- [Durability](durability.md) - Durability and journaling
- [Security](security.md) - Security features
