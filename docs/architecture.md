# Architecture

This document provides a high-level overview of PlexSpaces architecture, abstractions, and design principles.

> **📖 For comprehensive actor system documentation**, see [Actor System Guide](actor-system.md) which covers the unified actor system, supervision trees, applications, facets, behaviors, and observability in detail.

## Overview

PlexSpaces is a unified distributed actor framework that combines the best patterns from Erlang/OTP, Orleans, Temporal, and modern serverless architectures into a single, powerful abstraction.

### Historical Context

PlexSpaces is the evolution of **JavaNow**, a comprehensive parallel computing framework developed for post-graduate research in the late 1990s that supported:

- **Linda-style Tuple Spaces** (EntitySpaces): Distributed associative shared memory
- **Mobile Agents**: Code mobility with state migration
- **Dynamic Capabilities**: Facets pattern for runtime composition
- **Event-Driven Architecture**: Publisher/Subscriber messaging
- **Non-blocking Operations**: `getIfExists()`, `readIfExists()` for tuple spaces
- **Quality of Service**: BEST_EFFORT, GUARANTEED delivery semantics

PlexSpaces modernizes these concepts with:
- Rust for performance and safety
- WebAssembly for polyglot support (Python, TypeScript, Rust, Go) - see [Polyglot WASM Development Guide](polyglot.md)
- Protocol Buffers for type-safe APIs
- Modern observability and deployment patterns
- Integration with Erlang/OTP supervision, Orleans virtual actors, and Temporal-style durable workflows

### Client code and SDK

- **Core in main crates**: Business logic and framework behavior live in the main Rust crates. The SDK is a **decorator** that removes boilerplate and simplifies usage; it does not reimplement core logic.
- **Spawning**: Client code and examples should use **Node** via SDK spawn helpers (`spawn`, `spawn_with_facets`, `spawn_with_storage`). Do not use `ActorFactory` directly except in framework code (e.g. gRPC spawn).
- **Messages**: Use SDK helpers `call_message`, `cast_message`, or `new_message` for message construction instead of `Message::new`. Prefer annotations (`#[gen_server_actor]`, `#[handler("op")]`) for actor definitions.
- **WASM**: SDKs provide WASM support that wraps the same underlying framework (in-process, no RPC). gRPC and other remote APIs are built separately.
- **Consistency**: SDK and API behavior are consistent across Rust, Python, TypeScript, and Go where the abstraction maps.

See [SDK guide](sdk.md) and [AGENTS.md](../AGENTS.md) for conventions.

### Metrics, dashboard, and APIs

Observability uses one Prometheus-oriented pipeline: process-local recording through the `metrics` crate with a single install path (`metrics_service::install_metrics_recorder`), export via `MetricsService`, and parsing/overlay for dashboard and node APIs (see [Metrics and Prometheus export](metrics.md) and [Actor System — Observability](actor-system.md#observability)). gRPC services that emit or route work must obtain `RequestContext` from metadata through the shared helper (`request_context_from_grpc_request`) so tenant isolation matches [Security — gRPC](security.md#grpc-authentication-nodegrpc_auth).

For how workspace crates depend on each other (including dev-dependency edges), run `cargo metadata` or `cargo tree -p <crate>`; the crate list is under [Crate Authority](#crate-authority).

## Five Foundational Pillars

### Pillar Architecture Diagram

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'primaryColor': '#3b82f6', 'primaryTextColor': '#fff', 'lineColor': '#64748b', 'fontSize': '13px'}}}%%
graph TB
    subgraph SDKs["📦 Polyglot SDKs"]
        SDK1["🐍 Python"] ~~~ SDK2["📜 TypeScript"] ~~~ SDK3["🦀 Rust"]
    end

    subgraph UseCases["🎯 Use Cases"]
        UC1["Microservices"] ~~~ UC2["Serverless<br/>FaaS"] ~~~ UC3["AI Agents /<br/>ML Workloads"] ~~~ UC4["HPC"] ~~~ UC5["Durable<br/>Workflows"]
    end

    subgraph Patterns["📐 Patterns"]
        PA1["Worker Pool<br/>ShardGroup"] ~~~ PA2["Scatter-Gather<br/>Map-Reduce"] ~~~ PA3["SEDA<br/>Pipelines"] ~~~ PA4["Leader<br/>Election"] ~~~ PA5["Event<br/>Sourcing"] ~~~ PA6["Cellular<br/>Architecture"]
    end

    subgraph Core["🏗️ Unified Actor Model"]
        direction TB
        ActorCore["Actor Core — State · Mailbox · Tell/Ask · Supervision · Location Transparency"]
        subgraph BehaviorRow["Behaviors (Compile-Time)"]
            B1["GenServer"] ~~~ B2["GenEvent"] ~~~ B3["GenFSM"] ~~~ B4["Workflow"]
        end
        subgraph FacetRow["Facets (Runtime)"]
            F1["Virtual<br/>Actor"] ~~~ F2["Durability"] ~~~ F4["Timer /<br/>Reminder"] ~~~ F5["Metrics /<br/>Logging"] ~~~ F7["Event<br/>Emitter"]
        end
        ActorCore --- BehaviorRow
        ActorCore --- FacetRow
    end

    subgraph CoordLayer["🔗 Coordination & Communication"]
        CO1["TupleSpace<br/>Linda Memory"] ~~~ CO2["Channels<br/>Kafka · NATS · SQS<br/>Redis · UDP"] ~~~ CO3["Process Groups<br/>pg2 Pub/Sub"] ~~~ CO4["Distributed<br/>Locks"]
    end

    subgraph Services["🔧 Batteries Included"]
        IS1["Key-Value Store<br/>SQLite·PG·Redis·DDB"] ~~~ IS2["Blob Storage<br/>S3·GCS·Azure"] ~~~ IS3["Object Registry<br/>Discovery"] ~~~ IS4["Journal Storage<br/>Checkpoints"] ~~~ IS5["Node Registry<br/>Health + Capacity"]
    end

    subgraph Pillars["🏛️ Five Foundational Pillars"]
        P1["🔷 TupleSpace<br/>Linda Coordination"]
        P2["🟢 Erlang/OTP<br/>Supervision"]
        P3["🟣 Durable Execution<br/>Journaling + Replay"]
        P4["🔵 WASM Runtime<br/>wasmtime + WIT"]
        P5["🔴 Firecracker<br/>MicroVM Isolation"]
    end

    subgraph Deploy["☁️ Deploy Anywhere"]
        D1["Docker / K8s"] ~~~ D2["On-Premises"] ~~~ D3["AWS / GCP / Azure"] ~~~ D4["Edge"]
    end

    subgraph Comms["📡 Communication"]
        CM1["gRPC / Protobuf<br/>Proto-First"] ~~~ CM2["HTTP Gateway<br/>REST · Lambda URLs"] ~~~ CM3["WebSocket<br/>Thin Clients"] ~~~ CM4["Multi-Tenancy<br/>JWT · node token"]
    end

    SDKs --> UseCases
    UseCases --> Patterns
    Patterns --> Core
    Core --> CoordLayer
    CoordLayer --> Services
    Services --> Pillars
    Pillars --> Comms
    Comms --> Deploy

    style SDKs fill:#422006,stroke:#f59e0b,stroke-width:2px,color:#fefce8
    style UseCases fill:#0f172a,stroke:#3b82f6,stroke-width:2px,color:#e2e8f0
    style Patterns fill:#1e1b4b,stroke:#818cf8,stroke-width:2px,color:#e0e7ff
    style Core fill:#1e3a8a,stroke:#60a5fa,stroke-width:3px,color:#fff
    style CoordLayer fill:#7c2d12,stroke:#fb923c,stroke-width:2px,color:#fff7ed
    style Services fill:#164e63,stroke:#22d3ee,stroke-width:2px,color:#ecfeff
    style Pillars fill:#1a1a2e,stroke:#a78bfa,stroke-width:2px,color:#f3e8ff
    style Deploy fill:#1c1917,stroke:#a8a29e,stroke-width:2px,color:#f5f5f4
    style Comms fill:#4a044e,stroke:#e879f9,stroke-width:2px,color:#fdf4ff

    style SDK1 fill:#d97706,stroke:#f59e0b,color:#fff
    style SDK2 fill:#d97706,stroke:#f59e0b,color:#fff
    style SDK3 fill:#d97706,stroke:#f59e0b,color:#fff

    style UC1 fill:#3b82f6,stroke:#60a5fa,color:#fff
    style UC2 fill:#3b82f6,stroke:#60a5fa,color:#fff
    style UC3 fill:#3b82f6,stroke:#60a5fa,color:#fff
    style UC4 fill:#3b82f6,stroke:#60a5fa,color:#fff
    style UC5 fill:#3b82f6,stroke:#60a5fa,color:#fff

    style PA1 fill:#6366f1,stroke:#818cf8,color:#fff
    style PA2 fill:#6366f1,stroke:#818cf8,color:#fff
    style PA3 fill:#6366f1,stroke:#818cf8,color:#fff
    style PA4 fill:#6366f1,stroke:#818cf8,color:#fff
    style PA5 fill:#6366f1,stroke:#818cf8,color:#fff
    style PA6 fill:#6366f1,stroke:#818cf8,color:#fff

    style ActorCore fill:#2563eb,stroke:#93c5fd,stroke-width:3px,color:#fff
    style BehaviorRow fill:#15803d,stroke:#4ade80,stroke-width:2px,color:#dcfce7
    style FacetRow fill:#581c87,stroke:#9333ea,stroke-width:2px,color:#e9d5ff

    style B1 fill:#22c55e,stroke:#4ade80,color:#000
    style B2 fill:#22c55e,stroke:#4ade80,color:#000
    style B3 fill:#22c55e,stroke:#4ade80,color:#000
    style B4 fill:#22c55e,stroke:#4ade80,color:#000

    style F1 fill:#a855f7,stroke:#c084fc,color:#fff
    style F2 fill:#a855f7,stroke:#c084fc,color:#fff
    style F4 fill:#a855f7,stroke:#c084fc,color:#fff
    style F5 fill:#a855f7,stroke:#c084fc,color:#fff
    style F7 fill:#a855f7,stroke:#c084fc,color:#fff

    style CO1 fill:#ea580c,stroke:#fb923c,color:#fff
    style CO2 fill:#ea580c,stroke:#fb923c,color:#fff
    style CO3 fill:#ea580c,stroke:#fb923c,color:#fff
    style CO4 fill:#ea580c,stroke:#fb923c,color:#fff

    style IS1 fill:#0891b2,stroke:#22d3ee,color:#fff
    style IS2 fill:#0891b2,stroke:#22d3ee,color:#fff
    style IS3 fill:#0891b2,stroke:#22d3ee,color:#fff
    style IS4 fill:#0891b2,stroke:#22d3ee,color:#fff
    style IS5 fill:#0891b2,stroke:#22d3ee,color:#fff

    style P1 fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
    style P2 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style P3 fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style P4 fill:#0891b2,stroke:#22d3ee,stroke-width:2px,color:#000
    style P5 fill:#dc2626,stroke:#ef4444,stroke-width:2px,color:#fff

    style CM1 fill:#c026d3,stroke:#e879f9,color:#fff
    style CM2 fill:#c026d3,stroke:#e879f9,color:#fff
    style CM3 fill:#c026d3,stroke:#e879f9,color:#fff

    style D1 fill:#57534e,stroke:#a8a29e,color:#fff
    style D2 fill:#57534e,stroke:#a8a29e,color:#fff
    style D3 fill:#57534e,stroke:#a8a29e,color:#fff
    style D4 fill:#57534e,stroke:#a8a29e,color:#fff
```

### 1. TupleSpace Coordination (Linda Model)

```mermaid
graph LR
    subgraph Pillar1["Pillar 1: TupleSpace"]
        TS["TupleSpace<br/>(Associative Memory)"]
        Write["write()"]
        Read["read()"]
        Take["take()"]
        Pattern["Pattern Matching"]
    end
    
    Producer["Producer Actor"] -->|write| TS
    TS -->|read/take| Consumer1["Consumer 1"]
    TS -->|read/take| Consumer2["Consumer 2"]
    TS -->|read/take| Consumer3["Consumer 3"]
    
    style Pillar1 fill:#ea580c,stroke:#fb923c,stroke-width:3px,color:#fff
    style TS fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
    style Producer fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style Consumer1 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Consumer2 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Consumer3 fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
```

Decoupled communication via associative memory:

- **Spatial Decoupling**: Actors don't need to know each other
- **Temporal Decoupling**: Actors don't need to be active simultaneously
- **Pattern Matching**: Flexible tuple retrieval
- **Non-blocking Operations**: the in-process `TupleSpace::read()` and `take()` return `Option<Tuple>` (`None` when nothing matches)
- **Blocking Operations**: the gRPC `Read` and `Take` RPCs take `blocking` and a `timeout` (at most 1 hour) in `ReadRequest`

### 2. Erlang/OTP Philosophy

```mermaid
graph TD
    subgraph Pillar2["Pillar 2: Erlang/OTP"]
        Supervisor["Supervisor<br/>(Fault Tolerance)"]
        GenServer["GenServer Behavior<br/>(Request/Reply)"]
        GenFSM["GenFSM Behavior<br/>(State Machine)"]
        GenEvent["GenEvent Behavior<br/>(Event-Driven)"]
    end
    
    Supervisor -->|"Manages"| Worker1["Worker 1"]
    Supervisor -->|"Manages"| Worker2["Worker 2"]
    Worker1 -->|"Crashes"| Supervisor
    Supervisor -->|"Restarts"| Worker1
    
    GenServer -->|"Implements"| Actor1["Actor 1"]
    GenFSM -->|"Implements"| Actor2["Actor 2"]
    GenEvent -->|"Implements"| Actor3["Actor 3"]
    
    style Pillar2 fill:#10b981,stroke:#34d399,stroke-width:3px,color:#000
    style Supervisor fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style GenServer fill:#059669,stroke:#10b981,stroke-width:2px,color:#fff
    style GenFSM fill:#059669,stroke:#10b981,stroke-width:2px,color:#fff
    style GenEvent fill:#059669,stroke:#10b981,stroke-width:2px,color:#fff
    style Worker1 fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style Worker2 fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style Actor1 fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style Actor2 fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style Actor3 fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
```

Supervision trees and fault tolerance:

- **GenServer Behavior**: Request/reply pattern
- **Supervision Trees**: Automatic restart and recovery
- **"Let It Crash"**: Failure isolation and recovery
- **Behaviors**: Reusable patterns (GenServer, GenFSM, GenEvent)

### 3. Durable Execution

```mermaid
graph LR
    subgraph Pillar3["Pillar 3: Durable Execution"]
        Journal["Journal<br/>(Event Sourcing)"]
        Checkpoint["Checkpoint<br/>(Snapshots)"]
        Replay["Replay<br/>(Deterministic)"]
    end
    
    Actor["Actor"] -->|"Append Events"| Journal
    Journal -->|"Periodic"| Checkpoint
    Checkpoint -->|"Fast Recovery"| Actor
    Journal -->|"Full Replay"| Replay
    Replay -->|"Reconstruct State"| Actor
    
    style Pillar3 fill:#7c3aed,stroke:#a78bfa,stroke-width:3px,color:#fff
    style Journal fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style Checkpoint fill:#a78bfa,stroke:#c4b5fd,stroke-width:2px,color:#000
    style Replay fill:#a78bfa,stroke:#c4b5fd,stroke-width:2px,color:#000
    style Actor fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
```

Restate-inspired journaling (at-least-once for the message in flight at a crash, effectively-once for each completed `ctx.run` step):

- **Event Sourcing**: Complete audit trail
- **Deterministic Replay**: Recover from any point
- **Durable side effects**: A completed `ctx.run` step is returned from the journal on replay instead of running again
- **Time-Travel Debugging**: Replay past executions

For comprehensive documentation on durability, journaling, recovery, and channel-based mailboxes, see [Durability Documentation](durability.md).

#### Workflow ownership and recovery

Workflow executions are durable in the workflow storage (step history per execution), and each
execution is owned by exactly one node at a time. Every node that opened workflow storage runs one
`WorkflowRunner` (`plexspaces-workflow`, held by the `Node`):

```mermaid
sequenceDiagram
    participant C as Caller
    participant A as Node A runner
    participant S as Workflow storage
    participant B as Node B runner
    C->>A: start(definition)
    A->>S: create execution owned by A
    A-->>C: execution id (RUNNING)
    loop while the run lives
        A->>S: heartbeat (executor)
    end
    Note over A: A crashes: heartbeats stop
    B->>S: stale scan (every tenant)
    B->>S: claim_stale_execution (atomic, one node wins)
    B->>S: resume: skip COMPLETED steps, re-run the rest
    Note over A,B: A graceful stop instead: abort runs, join tasks, release_ownership, so B claims at once
```

Ownership moves only by an atomic claim of an execution whose heartbeat is older than the stale
threshold, or by a release at graceful shutdown; a run that finds it no longer owns its execution
stops. Recovery is at-least-once for the step that was in flight. Every claim is counted in the
execution row and backs it off; an execution that was claimed too often (a poison execution) is
failed with a reason. Details, limits (cross-node cancel) and the shutdown order are in
[Detailed Design](detailed-design.md#the-node-level-workflow-runner); configuration in
[Installation](installation.md#workflow-runner).

### 4. WASM Runtime

```mermaid
graph TB
    subgraph Pillar4["Pillar 4: WASM Runtime"]
        WASM["WASM Runtime<br/>(wasmtime)"]
        Rust["Rust Actors"]
        Python["Python Actors"]
        JS["JavaScript Actors"]
        Go["Go Actors"]
    end
    
    Rust -->|"Compile to WASM"| WASM
    Python -->|"Compile to WASM"| WASM
    JS -->|"Compile to WASM"| WASM
    Go -->|"Compile to WASM"| WASM
    WASM -->|"Execute"| Actor["Actor Instance"]
    
    style Pillar4 fill:#0891b2,stroke:#22d3ee,stroke-width:3px,color:#000
    style WASM fill:#0891b2,stroke:#22d3ee,stroke-width:2px,color:#000
    style Rust fill:#dc2626,stroke:#ef4444,stroke-width:2px,color:#fff
    style Python fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style JS fill:#f59e0b,stroke:#fbbf24,stroke-width:2px,color:#000
    style Go fill:#06b6d4,stroke:#22d3ee,stroke-width:2px,color:#000
    style Actor fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
```

Portable, secure actors:

- **Polyglot Support**: Write actors in Python, TypeScript, Go, or Rust via language-specific SDKs
- **One Canonical WIT Package**: `plexspaces:actor@0.1.0` with `actor-world` for deployable polyglot actors and `plexspaces-actor` for native typed actors
- **Rich Host Interface**: Messaging (send, ask), actor lifecycle (spawn, stop), linking/monitoring, timers, process groups, elastic pool (checkout/checkin), KV store, TupleSpace, distributed locks, blob storage
- **Portable**: Run anywhere WASM runs
- **Secure**: WASM sandbox provides isolation
- **State**: one long-lived instance per actor, so the guest keeps its own state; a trap restarts the actor (get_state/set_state are for checkpoints and migration)
- **Fast**: Near-native performance with wasmtime Component Model

### 5. Firecracker Isolation

```mermaid
graph TB
    subgraph Pillar5["Pillar 5: Firecracker"]
        FC["Firecracker<br/>(MicroVM)"]
        VM1["VM 1<br/>(Application 1)"]
        VM2["VM 2<br/>(Application 2)"]
        VM3["VM 3<br/>(Application 3)"]
    end
    
    Node["PlexSpaces Node"] -->|"Spawn"| FC
    FC -->|"Isolate"| VM1
    FC -->|"Isolate"| VM2
    FC -->|"Isolate"| VM3
    
    VM1 -.->|"No Access"| VM2
    VM2 -.->|"No Access"| VM3
    VM3 -.->|"No Access"| VM1
    
    style Pillar5 fill:#dc2626,stroke:#ef4444,stroke-width:3px,color:#fff
    style FC fill:#dc2626,stroke:#ef4444,stroke-width:2px,color:#fff
    style VM1 fill:#f87171,stroke:#fca5a5,stroke-width:2px,color:#000
    style VM2 fill:#f87171,stroke:#fca5a5,stroke-width:2px,color:#000
    style VM3 fill:#f87171,stroke:#fca5a5,stroke-width:2px,color:#000
    style Node fill:#1e3a8a,stroke:#3b82f6,stroke-width:2px,color:#fff
```

MicroVM-level isolation (**partially implemented**; the diagram shows the intended model):

- **Unit of isolation**: one microVM per application (or tenant), not per actor
- **Implemented**: VM lifecycle control (create, boot, pause, resume, stop, health checks, supervision, discovery) in `crates/firecracker/` and the `plexspaces vm` CLI (`start`, `stop`, `list`, `status`; cargo feature `firecracker`)
- **Not implemented yet**: an in-VM PlexSpaces runtime, and a registered gRPC `FirecrackerVmService` (the service exists but is not served by the node; see [services](services.md#firecrackervmservice))
- **Design targets (not measured)**: about 125ms VM boot, CPU, memory, and I/O quotas per VM
- **Design and open questions**: Firecracker integration design (archived, not published)

## System Architecture

### High-Level Architecture Diagram

```mermaid
graph TB
    subgraph Node["PlexSpaces Node"]
        subgraph AppLayer["Application Layer"]
            Actors["Actors<br/>(GenServer/GenFSM/GenEvent)"]
            Workflows["Workflows<br/>(Durable Execution)"]
            TupleSpaces["TupleSpaces<br/>(Linda Coordination)"]
        end
        
        subgraph RuntimeLayer["Runtime Layer"]
            ActorRuntime["Actor Runtime<br/>& Supervision"]
            Journaling["Journaling<br/>(Event Sourcing)"]
            WASMRuntime["WASM Runtime<br/>(Polyglot)"]
            Firecracker["Firecracker<br/>(Isolation)"]
        end
        
        subgraph ServiceLayer["Service Layer (plexspaces-services)"]
            GRPCServices["gRPC Services<br/>(Actor, Application, TupleSpace, ProcessGroup, etc.)"]
            ServiceLocator["Service Locator<br/>(Typed service slots)"]
        end
    end
    
    Actors --> ActorRuntime
    Workflows --> ActorRuntime
    TupleSpaces --> ActorRuntime
    ActorRuntime --> Journaling
    ActorRuntime --> WASMRuntime
    ActorRuntime --> Firecracker
    ActorRuntime --> GRPCServices
    GRPCServices --> ServiceLocator
    
    style Node fill:#1e3a8a,stroke:#3b82f6,stroke-width:3px,color:#fff
    style AppLayer fill:#059669,stroke:#10b981,stroke-width:2px,color:#fff
    style RuntimeLayer fill:#dc2626,stroke:#ef4444,stroke-width:2px,color:#fff
    style ServiceLayer fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style Actors fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Workflows fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style TupleSpaces fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style ActorRuntime fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#000
    style Journaling fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#000
    style WASMRuntime fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#000
    style Firecracker fill:#ef4444,stroke:#f87171,stroke-width:2px,color:#000
    style GRPCServices fill:#a78bfa,stroke:#c4b5fd,stroke-width:2px,color:#000
    style ServiceLocator fill:#a78bfa,stroke:#c4b5fd,stroke-width:2px,color:#000
```

### Data-Parallel Actors (ShardGroup)

PlexSpaces supports data-parallel actors inspired by the [Data-Parallel Actors (DPA) paper](https://www.micahlerner.com/2022/06/04/data-parallel-actors-a-programming-model-for-scalable-query-serving-systems.html). ShardGroup provides partitioning, bulk updates, parallel queries, and scatter-gather operations.

```mermaid
graph TB
    subgraph DPA["Data-Parallel Actors (ShardGroup)"]
        Client["Client"]
        ShardGroup["ShardGroup<br/>(Worker Pool)"]
        Shard1["Shard 0<br/>(Worker Actor)"]
        Shard2["Shard 1<br/>(Worker Actor)"]
        Shard3["Shard 2<br/>(Worker Actor)"]
        Shard4["Shard 3<br/>(Worker Actor)"]
    end
    
    Client -->|"CreateShardGroup"| ShardGroup
    Client -->|"BulkUpdate"| ShardGroup
    Client -->|"Map"| ShardGroup
    Client -->|"ScatterGather"| ShardGroup
    
    ShardGroup -->|"Partition by key"| Shard1
    ShardGroup -->|"Partition by key"| Shard2
    ShardGroup -->|"Broadcast query"| Shard3
    ShardGroup -->|"Broadcast query"| Shard4
    
    Shard1 -->|"Results"| ShardGroup
    Shard2 -->|"Results"| ShardGroup
    Shard3 -->|"Results"| ShardGroup
    Shard4 -->|"Results"| ShardGroup
    
    style DPA fill:#7c3aed,stroke:#a78bfa,stroke-width:3px,color:#fff
    style ShardGroup fill:#a78bfa,stroke:#c4b5fd,stroke-width:2px,color:#000
    style Client fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
```

**Key Features**:
- **Partitioning**: Hash, ConsistentHash, or Range strategies
- **Bulk Updates**: Route updates to shards based on partition key (DPA UpdateFunction)
- **Parallel Map**: Query all shards simultaneously (DPA Map operator)
- **Scatter-Gather**: Aggregate results with fault tolerance (DPA Scatter-Gather)
- **Resource-Based Routing**: Labels flow to DataParallelConfig.placement.required_labels (NodePlacement) for scheduler node matching
- **Unified SDK**: `ShardGroupClient` and `UnifiedShardGroupClient` for both WASM/internal and gRPC

**Architecture**:
- Core functionality in `crates/services/src/actor_service/mod.rs` (ActorService trait)
- SDK provides unified abstractions (`UnifiedShardGroupClient`, `ShardGroupClient`)
- Labels flow: ShardGroup config.placement.required_labels (NodePlacement) → ActorResourceRequirements.placement → NodeSelector → Node placement
- **Cohesive design**: One placement model (`NodePlacement`) for scheduling, ShardGroup, and scatter-gather; scheduler (`crates/scheduler`) uses `ActorResourceRequirements.placement`; CreateShardGroup passes `config.placement` into shard spawn; elastic pool uses `PoolConfig` for sizing and can align worker placement with NodeRegistry/placement when spanning nodes. See [Leader-Worker and ShardGroup Placement](detailed-design.md#leader-worker-and-shardgroup-placement) in detailed-design.

**Parallel Operations**:
- **Parallel Map**: Uses Erlang `pmap` pattern - sends query to all shards simultaneously, collects individual results
- **Scatter-Gather**: Aggregates results using strategies (Concat, Merge/Sum) with fault tolerance
- **Unified Implementation**: Both operations use `parallel_operation_unified()` helper for consistent behavior
- **Temporary Sender Pattern**: Uses per-shard ULID correlation IDs registered in `PendingAsks` for reply routing
- **PendingAsks**: DashMap of ULID-keyed oneshot channels; no actor object created per ask (zero per-ask allocation)

**Example**: See [Event Analytics Example](../examples/rust/embedded/event_analytics/) for a complete demonstration of shard groups with hash-based routing and scatter-gather queries using SDK patterns (`#[gen_server_actor]`, SDK spawn helpers, `GenServerRef.cast()`/`call()`).

**Routing Architecture**:
- **ActorRegistry as Routing Authority**: `ActorRegistry::tell()`/`ask()`/`ask_with_sender()` centralize all routing logic
- **Location Transparency**: `ActorId::is_on_node()` determines locality by comparing node_id suffix
- **RequestContext Required**: All routing functions require RequestContext for tenant/namespace isolation
- **Ask Pattern**: Uses temporary sender ActorId + `PendingAsks` (DashMap of oneshot channels) for request-reply semantics
- **Error Reply Propagation**: Handler failures produce `message_type: "error_reply"` — conveyed through gRPC via `AskReplyResponse.success=false` and reconstructed on the caller side, giving immediate failure notification (Erlang/Orleans semantics) without caller timeout

### Component Interaction Diagram

```mermaid
sequenceDiagram
    participant Client
    participant Node
    participant ActorRef
    participant Actor
    participant Facets
    participant Journal
    participant TupleSpace
    
    Client->>Node: Spawn Actor
    Node->>Actor: Create Actor Instance
    Node->>Facets: Attach Facets
    Node->>ActorRef: Return ActorRef
    Node-->>Client: ActorRef
    
    Client->>ActorRef: tell(message) or ask(message)
    ActorRef->>Node: Route Message
    Node->>Actor: Deliver to Mailbox
    Actor->>Facets: Intercept (on_message)
    Facets->>Journal: Append Entry (if DurabilityFacet)
    Actor->>Actor: Process Message
    Actor->>TupleSpace: Write/Read Tuples (if needed)
    Actor-->>ActorRef: Reply (if ask)
    ActorRef-->>Client: Response
```

## Core Abstractions

### Actors

The fundamental unit of computation:

- **Stateful**: Each actor maintains private state
- **Sequential**: Messages processed one at a time
- **Location-Transparent**: Work the same locally or remotely
- **Fault-Tolerant**: Automatic recovery via supervision

### ActorRef

Lightweight handle to an actor:

- **Location-Transparent**: Same API for local/remote
- **Cloneable**: Share references safely
- **Message Passing**: `tell()` and `ask()` methods

### Behaviors

Define how actors process messages (compile-time patterns):

- **GenServerBehavior**: Erlang/OTP-style request/reply (synchronous)
- **GenFSMBehavior**: Finite state machine (state transitions)
- **GenEventBehavior**: Event-driven processing (fire-and-forget)
- **WorkflowBehavior**: Durable workflow orchestration (Temporal/Restate-inspired)

**Key Difference**: Behaviors are compile-time traits (zero overhead), while Facets are runtime capabilities (small interception overhead).

See [Detailed Design - Behaviors](detailed-design.md#behaviors) for comprehensive documentation.

### Facets

Composable capabilities that extend actor behavior at runtime:

**Infrastructure Facets**:
- **VirtualActorFacet**: Orleans-style activation/deactivation
  - Implements `VirtualActorLifecycleFacet` trait (type-safe lifecycle management)
  - Uses `RuntimeConfig.default_virtual_actor_config` for defaults (idle_timeout: 5m, max_pool: 100, strategy: lazy)
  - Supports LRU eviction when max pool size per actor type is exceeded
  - Spawn parameters (actor type, namespace, args, labels, facets, placement) are unified in a single `ActorSpawnSpec` proto message that serves as the source of truth for both initial spawn and subsequent reactivations
- **DurabilityFacet**: Automatic persistence and recovery (Restate-inspired)

**Capability Facets** (Message Interception Pattern):
- **LockFacet**: Distributed lock coordination (task queues, resource coordination, leader election)
- **ProcessGroupFacet**: Distributed pub/sub and group messaging (Erlang pg2-style)
- **RegistryFacet**: Service discovery and object registration
- **HttpClientFacet**: tenant-scoped outbound HTTP through the node's service links
- **KeyValueFacet**: Key-value store access

**Capability Facet Design**:
- Facets intercept messages with specific types (e.g., `"acquire_lock"`, `"join_group"`, `"register_object"`)
- Each facet factory is given its backend service (lock manager, object registry, process-group service) when the node registers it; the services are configured via node-config/runtimeconfig, not hardcoded
- Works for both Rust and WASM actors via message interception
- Actor's `handle()` method is never called for intercepted messages

**Timer/Reminder Facets**:
- **TimerFacet**: Scheduled tasks (one-shot and periodic)
- **ReminderFacet**: Persistent scheduled reminders

**Observability Facets**:
- **MetricsFacet**: Call and error counters
- **LoggingFacet**: Per-call debug logging
- **ExecutionTraceFacet**: Ordered lifecycle capture

**Event Facets**:
- **EventEmitterFacet**: Event-driven communication; publishes a typed `ActorEvent` on the tenant topic `actor-events` of the node event bus

**Flow Control**:
- **Bounded Mailbox**: Admission control at enqueue time. `tell()` returns `MailboxFull` when a sequential actor's mailbox is full — mapped to `DeliveryError::Capacity` which triggers AIMD multiplicative decrease in the relay. Use `ConcurrencyLimiter` directly for custom outbound throttling.

See [Detailed Design - Facets](detailed-design.md#facets) for comprehensive documentation.

### TupleSpace

Linda-style coordination for decoupled communication:

- **Write**: Add tuples to space (non-blocking)
- **Read**: Non-destructive retrieval (blocking or non-blocking)
- **Take**: Destructive retrieval (blocking or non-blocking)
- **Pattern Matching**: Flexible tuple queries with wildcards
- **Subscriptions**: Event notifications on tuple changes
- **Transactions**: Atomic tuple operations

**Backends**: SQLite with `:memory:` (testing), Redis (production), PostgreSQL (transactional)

See [Detailed Design - TupleSpace](detailed-design.md#tuplespace) for comprehensive documentation. For ten real-world coordination patterns using TupleSpace (blackboard, voting, veto, task delegation, barrier, capability discovery), see the [multi_agent_coordination example](../examples/typescript/apps/multi_agent_coordination/README.md).

### Channels

Queue and topic patterns for message passing between actors and services:

- **Queue Pattern**: Competing consumers: `receive` *claims* each message for a visibility timeout (`ChannelConfig.visibility_timeout`, default 30 s), so every message goes to one consumer at a time
- **Topic Pattern**: Pub/sub messaging (all subscribers receive message)
- **Durability**: Durable backends (Redis, Kafka, SQLite) persist messages
- **ACK/NACK**: `ack` deletes the message; `nack(requeue)` makes it visible again with `delivery_count + 1`; a claim that is neither acked nor nacked is redelivered when the timeout expires (at-least-once: consumers must be idempotent). See [Channel README](../crates/channel/README.md#queue-contract)
- **Dead Letter Queue**: Automatic handling of poisonous messages
- **Graceful Shutdown**: Stop accepting new messages but complete in-progress work
- **Message Recovery**: Unacked messages automatically recovered on restart

**Backends**:
- **InMemory**: Fast, non-persistent (testing)
- **Redis**: Distributed, durable (sorted-set leases + Lua, competing consumers)
- **Kafka**: High-throughput, durable (one consumer per topic; redelivery on restart)
- **SQLite / PostgreSQL**: Durable SQL queue, atomic claims (`FOR UPDATE SKIP LOCKED` on PostgreSQL)
- **SQS**: Managed queue, native visibility timeout
- **NATS**: Lightweight pub/sub (multi-node)
- **UDP**: Low-latency multicast (best-effort, cluster-wide)

**UDP Multicast Channels**:
- Uses UDP multicast for efficient cluster-wide broadcasting
- Requires `cluster_name` configuration (nodes with same cluster_name can communicate). You can set `node.cluster_name` in the release file or override it with the `PLEXSPACES_CLUSTER_NAME` environment variable (handled in `config_manager::initialize`).
- Best-effort delivery (no ACK/NACK, messages may be lost)
- Non-durable (messages lost on restart)
- Ideal for real-time, non-critical cluster messaging

**Graceful Shutdown**:
- Non-memory channels stop accepting new messages during shutdown
- In-progress messages complete before channel closes
- Configurable timeout for shutdown completion
- ACK/NACK still works for in-progress messages

**Outbox Pattern**: DB-backed channels also serve as the storage layer for the outbox relay. The `OutboxRelay` drains messages from a channel at AIMD-controlled concurrency, ack/nacking based on delivery outcome. This reuses the existing channel infrastructure (ACK/NACK, DLQ, message recovery) without introducing a separate transport.

See [Durability Documentation](durability.md) for comprehensive channel documentation.

## Communication Patterns

### Message Passing Sequence Diagram

```mermaid
sequenceDiagram
    participant Sender
    participant ActorRef
    participant Node
    participant Mailbox
    participant Actor
    participant Behavior
    
    rect rgb(240, 240, 240)
        Note over Sender,Behavior: Tell (Fire-and-Forget)
        Sender->>ActorRef: tell(message)
        ActorRef->>Node: Route Message
        Node->>Mailbox: Enqueue Message
        Mailbox->>Actor: Dequeue Message
        Actor->>Behavior: handle_message()
        Behavior-->>Actor: Ok(())
    end
    
    rect rgb(240, 240, 240)
        Note over Sender,Behavior: Ask (Request-Reply)
        Sender->>ActorRef: ask(request, timeout)
        ActorRef->>Node: Route Message (with correlation_id)
        Node->>Mailbox: Enqueue Message
        Mailbox->>Actor: Dequeue Message
        Actor->>Behavior: handle_request()
        Behavior-->>Actor: Reply
        Actor->>Node: Send Reply (via correlation_id)
        Node->>ActorRef: Match Reply
        ActorRef-->>Sender: Response
    end
```

### Tell (Fire-and-Forget)

```rust
actor_ref.tell(&ctx, message).await?;
```

### Ask (Request-Reply)

```rust
let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
```

### TupleSpace Coordination

```rust
// Write tuple
tuplespace.write(Tuple::new(vec!["order", order_id])).await?;

// Read tuple (non-destructive; None when nothing matches)
let tuple = tuplespace.read(pattern).await?;

// Take tuple (destructive; None when nothing matches)
let tuple = tuplespace.take(pattern).await?;
```

### TupleSpace Coordination Diagram

```mermaid
sequenceDiagram
    participant Producer
    participant TupleSpace
    participant Consumer1
    participant Consumer2
    
    Producer->>TupleSpace: write(tuple)
    Note over TupleSpace: Tuple Stored<br/>Pattern: ["order", order_id, "pending"]
    
    Consumer1->>TupleSpace: read(pattern)
    TupleSpace-->>Consumer1: Tuple (non-destructive)
    
    Consumer2->>TupleSpace: take(pattern)
    TupleSpace-->>Consumer2: Tuple (destructive)
    Note over TupleSpace: Tuple Removed
```

### Flow-Controlled Messaging (Outbox Pattern)

For high-fan-out scenarios (notifications to millions of actors, bulk upgrades) where uncontrolled `tell()` would overwhelm receivers:

```
SenderActor
  └─ outbox.dispatch() → OutboxRelay (AIMD concurrency, DB-backed channel)
                           ├─ Channel (SQLite/Postgres, existing ChannelConfig)
                           │    └─ visible_at column: claimed or delayed messages skipped until visible_at ≤ now
                           └─ drain loop → tell() → TargetActor (bounded mailbox)
                                                      MailboxFull → DeliveryError::Capacity
                                                        └─ AIMD on_rejection() → limit halves
                                                             └─ Relay nacks with delay → visible_at = now + backoff
                                                                  └─ delivery_count persisted across restarts
```

**Sender-side** — `OutboxRelay` stores messages in a DB-backed channel and drains at AIMD-controlled concurrency (additive increase on success, multiplicative decrease on rejection).

**Admission control** — The bounded mailbox is the real gate. `tell()` returns `MailboxFull` at enqueue time when a sequential actor can't keep up. This maps to `DeliveryError::Capacity` which triggers AIMD multiplicative decrease. `ConcurrencyLimiter` is available as a standalone utility for any outbound throttling scenario.

**Node outbox service** — With `runtime.outbox` enabled, `OutboxRelayService` runs one relay per destination node and scope over the node's channel repository, so a message for an unreachable node is stored once and retried with backoff (default: 300 attempts, 1 s doubling to a 5 min cap, about 24 hours; override with `runtime.outbox.retry_policy`). A reachability event (WebSocket connect or SWIM probe, published on the in-memory event bus) makes the destination's deferred messages due at once; backoff stays the fallback because SWIM can miss a recovery. See [Event Bus, Outbox and Background Tasks](detailed-design.md#event-bus-outbox-and-background-tasks).

**Concurrency control** — `ConcurrencyLimiter` implements TCP-style AIMD: limit increases by 1 on success, halves on `RESOURCE_EXHAUSTED`. Bounded by configurable min/max. Also supports fixed-limit mode.

**Deferred delivery** — On nack with retry, the relay sets `visible_at = now + computed_backoff` on the channel message. The claim query filters `WHERE visible_at ≤ now`, making backoff enforceable at the storage layer. The `delivery_count` column persists across relay restarts, preventing retry-count resets.

**Shared retry** — All retry/backoff computation uses the canonical `RetryPolicy` (common.proto) and `compute_backoff()` (crates/common). Exponential backoff with configurable jitter ratio.


## WebSocket Transport

PlexSpaces supports WebSocket as a first-class transport for **thin clients** — browsers, edge devices, and clients behind firewalls that can make outbound TCP connections but cannot accept inbound gRPC.

### Transport Layer

```
┌─────────────────────────────────────────────────────────┐
│  High-level Services (ActorServiceImpl, NodeRegistry)   │
└───────────────────────────┬─────────────────────────────┘
                            │ uses trait
┌───────────────────────────▼─────────────────────────────┐
│  ActorTransportClient / NodeTransportClient traits      │
└───────────────┬───────────────────────┬─────────────────┘
                │                       │
    ┌───────────▼──────────┐  ┌────────▼──────────────┐
    │  GrpcTransportClient │  │  WsTransportClient    │
    │  (default path)      │  │  (WsRegistry lookup)  │
    └──────────────────────┘  └───────────────────────┘
```

Routing is transparent to services: `WsRegistry::get_route(node_id) → Some` routes via WebSocket; `None` falls back to gRPC. Full nodes never appear in `WsRegistry`.

### Thin Nodes

A node connecting via WebSocket is automatically assigned `NodeRoleThin`:
- Appears in `list_connected_nodes()` as `NODE_ROLE_THIN`
- Registered in `NodeRegistry` for cluster membership and discovery
- **Excluded** from SWIM indirect-ping intermediary pool (no inbound gRPC port)
- Unregistered from both `WsRegistry` and `NodeRegistry` on disconnect

### Protocol

All frames are binary Protobuf `WsFrame` envelopes over the `/ws` HTTP upgrade endpoint. The handshake sequence:

1. Client upgrades HTTP → WebSocket (JWT validated at this point)
2. Client sends `NodeRegister` frame (must arrive within 10s)
3. Server registers session in `WsRegistry`, then sends `NodeRegisterAck`
4. Client may now send `Tell`, `Ask`, or `Heartbeat` frames

See [WebSocket Transport](websocket.md) for full protocol details, frame definitions, and client examples.

## Design Principles

### 1. Proto-First

All contracts defined in Protocol Buffers:

- Cross-language compatibility
- Versioning and evolution
- Single source of truth

### 2. Location Transparency

Actors work seamlessly across boundaries:

- Local: Direct mailbox access
- Remote: Automatic gRPC routing
- Same API for both

### 3. Composable Abstractions

One powerful actor model with dynamic facets:

- No inheritance hierarchies
- Runtime composition
- Pay for what you use

### 4. Single-Threaded Execution

Each actor processes messages sequentially:

- No race conditions
- Simple reasoning
- Predictable behavior

### 5. Failure Isolation

Actors are isolated:

- One actor's failure doesn't affect others
- Supervision trees handle recovery
- "Let it crash" philosophy

### 6. Every Stop Drains

Stopping an application or an actor always drains: the mailbox closes to new messages, the
messages already queued are handled (up to 5 s per actor), then the actor terminates.
There is no per-application "graceful vs. immediate" shutdown strategy, so no configuration can
promise a drop-on-stop mode the runtime does not have. Only a supervisor child spec's
`BrutalKill` skips the drain, and crashes do not drain.

Applications start and stop in dependency order. `ApplicationSpec.dependencies` names applications
of the same tenant; the node's `ApplicationManager` starts an application's dependencies first
(validating the whole order and rolling back a failed start) and stops its running dependents
first, both for explicit calls and for node shutdown. Details:
[Detailed Design: Application dependencies](detailed-design.md#application-dependencies).

The drain is always bounded, and at node shutdown it runs within the node grace budget: the
whole shutdown has a hard bound (`global_timeout_seconds`, 30 s by default), the applications
share one stop budget inside it (`grace_period_seconds`, 25 s) and an application's own
`shutdown_timeout` can only shorten its share. Each share is a hard bound that includes a
force-stop allowance (a fifth of the share, at most 5 s): an application that does not finish in
its share is force-stopped there, ends `Failed` and is reported by name, never allowed to hold
the node past its bound (rejected: a cancel 5 s after the share, which made the real bound
longer than the declared one). Before the
applications stop, the node waits (at most `grpc_drain_timeout_seconds`, 10 s) for the requests
its server is handling: one layer on the single-port gRPC and HTTP server counts a request while
its handler runs, so streams (`Health/Watch`, subscriptions, WebSocket sessions) never hold the
wait. Details and the settings: [Detailed Design: Application shutdown](detailed-design.md#application-shutdown)
and [In-flight requests and the drain](detailed-design.md#in-flight-requests-and-the-drain).

## Core Primitives

### ActorId

Structured identifier for actors with canonical string form
`name//actor_type::namespace@node_id`:

```rust
pub struct ActorId {
    name: String,
    actor_type: String,
    namespace: String,
    node_id: String,
}
```

**Examples**:
- `"counter//gen_server::default@node1"` - Actor on the local node
- `"user-123//session::prod@node2"` - Actor on a remote node
- `"virtual-actor//virtual_counter::default@node1"` - Virtual actor identity

### ActorRef

Lightweight, location-transparent handle to an actor:

```rust
pub struct ActorRef {
    id: ActorId,
    tenant_id: String,
    namespace: String,
    // ... send path and registration metadata
}
```

**Operations**:
- `tell(&ctx, message)` - Fire-and-forget messaging
- `ask(&ctx, message, timeout)` - Request-reply messaging
- `id()` - Get structured actor identity
- `namespace()` - Get actor namespace from the identity

**Multi-tenancy**:
```rust
// The caller's RequestContext (tenant from auth) is passed to every send; the ActorRef
// refuses a caller from another tenant.
actor_ref.tell(&ctx, message).await?;
```

### ActorContext

Provides actors with access to all system services:

```rust
// A cloneable struct (crates/actor/src/actor_context.rs) holding node_id, tenant_id,
// namespace, an Arc<dyn ServiceLocator> and the actor's self_ref.
impl ActorContext {
    pub async fn get_actor_service(&self) -> Option<Arc<dyn ActorService>>;
    pub async fn get_channel_service(&self) -> Option<Arc<dyn ChannelService>>;
    pub async fn get_tuplespace(&self) -> Option<Arc<dyn TupleSpaceProvider>>;
    // other services (object registry, process groups) come from `service_locator`
}
```

**ProcessGroupService** provides Erlang pg/pg2-style distributed pub/sub:
- **Named Groups**: Actors join named groups for coordination
- **Topic-based Pub/Sub**: Fine-grained subscriptions within groups
- **Multi-tenancy**: Groups scoped by tenant_id + namespace
- **gRPC Service**: Full gRPC service for remote access
- **Node wiring**: created during service initialization, registered by name (`ServiceName::ServiceNameProcessGroupService`) and injected into the `process_group` facet factory

See the [process groups module](../crates/actor/src/process_groups.rs) and the [Channel ProcessGroup Backend](../crates/channel/src/process_group_backend.rs) for details.

See [Detailed Design - APIs](detailed-design.md#apis-and-primitives) for complete API documentation.

### Message

Message structure for actor communication:

```rust
pub struct Message {
    id: MessageId,
    sender: Option<ActorId>,
    receiver: ActorId,
    payload: Vec<u8>,
    message_type: String,
    correlation_id: Option<CorrelationId>,
    timestamp: u64,
    ttl: Option<Duration>,
}
```

### Tuple

Tuple structure for TupleSpace coordination:

```rust
pub struct Tuple {
    fields: Vec<TupleField>,
    timestamp: u64,
    ttl: Option<u64>,
    owner: Option<String>,
    metadata: HashMap<String, serde_json::Value>,
}

pub enum TupleField {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Bytes(Vec<u8>),
    Null,
}
```

### Pattern

Pattern for tuple matching:

```rust
pub struct Pattern {
    fields: Vec<PatternField>,
}

pub enum PatternField {
    Exact(TupleField),
    Wildcard,
}
```

## Data Model

### Actor State

```rust
struct Actor {
    id: ActorId,
    state: ActorState,
    behavior: Box<dyn Actor>,  // behavior implementation (SDK annotations generate this)
    mailbox: Mailbox,
    facets: Vec<Box<dyn Facet>>,
}
```

### Messages

```rust
struct Message {
    id: MessageId,
    sender: Option<ActorId>,
    receiver: ActorId,
    payload: Vec<u8>,
    correlation_id: Option<CorrelationId>,
}
```

### Tuples

```rust
struct Tuple {
    fields: Vec<TupleField>,
    timestamp: u64,
    ttl: Option<u64>,
}
```

## Proto-First Data Model

All data contracts in PlexSpaces are defined in Protocol Buffers first, then implemented in Rust. This ensures polyglot consistency across Rust, Python, TypeScript, and Go.

### Consolidated Type Locations

| Domain | Proto file | Rust crate |
|--------|------------|------------|
| Actor types, error codes | `proto/plexspaces/v1/actors/types.proto` | `plexspaces_actor` |
| Actor runtime RPCs | `proto/plexspaces/v1/actors/actor_runtime.proto` | `plexspaces_actor` |
| Supervision types | `proto/plexspaces/v1/supervision/supervision.proto` | `plexspaces_actor` |
| Application types | `proto/plexspaces/v1/application/application.proto` | `plexspaces_application` |
| Workflow types | `proto/plexspaces/v1/workflow/workflow.proto` | `plexspaces_workflow` |
| Config (AWS, SQS, node) | `proto/plexspaces/v1/config/config.proto` | `plexspaces_node` |
| Request context | `proto/plexspaces/v1/common/common.proto` | `plexspaces_actor` (via `RequestContextExt`) |
| Node/scheduler errors | `proto/plexspaces/v1/node/types.proto` | `plexspaces_node`, `plexspaces_scheduler` |
| Service names | `proto/plexspaces/prv/services/services.proto` | `plexspaces_actor` |

### Crate Authority

The `plexspaces_actor` crate (`crates/actor`) is the single entry point for:
- `ActorContext`, `ActorRef`, `Actor` trait, `BehaviorError`, the OTP-style behaviors (`behavior/`), supervision (`supervisor/`), the object registry (`object_registry/`), `GrpcConnectionManager`, `ClientsManager` (peer channels, transport clients and the outbound HTTP client, built from the object registry, node registry and connection manager and reached through `ServiceLocator::get_clients_manager()`)
- `ServiceLocator` (trait)
- Re-exports of `ActorId` and the service traits (`ChannelService`, `ProcessGroupService`, `ActorService`, ...), which are defined in `plexspaces_service_traits`, and of `RequestContext` / `RequestContextExt`, defined in `plexspaces_common`

### Workspace Crates

The repository has 23 crate directories under `crates/`, all named `plexspaces-<directory>`. Cargo workspace members are the root package `plexspaces`, `db` (`plexspaces-db`, unified SQL migrations and the SQL pool), 22 of the `crates/` directories, and the Rust SDK crates `sdks/rust/plexspaces-sdk` and `sdks/rust/plexspaces-sdk-macros`. `crates/blob` is not a workspace member: `node`, `services` and `wasm-runtime` depend on it by path. Regular dependencies point to lower layers (within a row, a crate may depend on one listed before it, for example `firecracker` on `wasm-runtime`); dev-dependencies close test loops.

| Layer | Crates |
|-------|--------|
| Wire types | `proto` |
| Shared primitives | `common`, `db` |
| Storage and coordination | `keyvalue` (includes the `locks` module), `tuplespace` (includes the `crdt` module), `facet` |
| Trait seam | `service-traits` (also `elastic-pool`, `test-utils`, which depend only on it and lower crates) |
| Messaging and storage services | `channel` (includes the `mailbox` and `outbox` modules), `blob`, `journaling` (durability, reminders, timers, event-sourcing storage) |
| Actor core | `actor` (actors, behaviors, supervision, object registry, virtual actors, connection manager) |
| Engines and utilities built on actor | `workflow`, `scheduler`, `wasm-runtime`, `firecracker`, `grpc-middleware`, `http-client` |
| Application lifecycle | `application` |
| Services | `services` (gRPC service implementations, `ServiceLocatorImpl`) |
| Node and tooling | `dashboard`, `node` (server binary and HTTP gateway), `cli` |

## Observability

### Metrics

- Actor count and state distribution
- Message throughput and latency
- TupleSpace operations
- Workflow execution times

### Tracing

- Distributed tracing across actors
- Request correlation IDs
- Span tracking for workflows

### Health Checks

- Node health status
- Actor health monitoring
- Backend connectivity

## Scalability

### Horizontal Scaling

- Add nodes to cluster
- Automatic load distribution
- Actor migration for rebalancing

### Resource Awareness

- CPU, memory, I/O profiles
- Intelligent placement
- Resource quotas and limits

## FaaS Invocation

PlexSpaces provides FaaS-style HTTP invocation of actors, enabling serverless patterns and cloud platform integration.

### Architecture

```mermaid
graph TB
    subgraph Client["HTTP Clients"]
        Browser["Web Browser"]
        Lambda["AWS Lambda"]
        API["API Gateway"]
        Curl["curl/HTTP Client"]
    end
    
    subgraph PlexSpaces["PlexSpaces Node"]
        Gateway["gRPC-Gateway<br/>(HTTP Server)"]
        AskReply["AskReply RPC"]
        SendMessage["SendMessage RPC"]
        ActorRegistry["Actor Registry<br/>(Type Index)"]
        ActorService["Actor Service"]
    end
    
    subgraph Actors["Actors"]
        Counter["Counter Actor"]
        Processor["Processor Actor"]
        Calculator["Calculator Actor"]
    end
    
    Browser -->|"GET /api/v1/actors/..."| Gateway
    Lambda -->|"POST /api/v1/actors/..."| Gateway
    API -->|"HTTP Requests"| Gateway
    Curl -->|"REST API"| Gateway
    
    Gateway -->|"AskReplyRequest / SendMessageRequest"| AskReply
    Gateway -->|"AskReplyRequest / SendMessageRequest"| SendMessage
    AskReply -->|"Lookup by type"| ActorRegistry
    SendMessage -->|"Lookup by type"| ActorRegistry
    ActorRegistry -->|"Select actor"| ActorService
    ActorService -->|"tell()/ask()"| Counter
    ActorService -->|"tell()/ask()"| Processor
    ActorService -->|"tell()/ask()"| Calculator
    
    style Gateway fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style AskReply fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style SendMessage fill:#6366f1,stroke:#818cf8,stroke-width:2px,color:#fff
    style ActorRegistry fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style ActorService fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
```

### API Endpoint

```
GET  /api/v1/actors/{namespace}/{actor_type}?param1=value1&param2=value2
GET  /api/v1/actors/{namespace}/{actor_type}/ask?param1=value1&param2=value2
POST /api/v1/actors/{namespace}/{actor_type}
PUT  /api/v1/actors/{namespace}/{actor_type}
POST /api/v1/actors/{namespace}/{actor_type}/ask
PUT  /api/v1/actors/{namespace}/{actor_type}/ask
```

### HTTP Endpoint Handling

- **GET** on `/api/v1/actors/{...}` or `/ask`: Query parameters become JSON payload for `AskReply`.
- **POST/PUT** on `/api/v1/actors/{...}`: Request body is delivered through `SendMessage`.
- **POST/PUT** on `/api/v1/actors/{...}/ask`: Request body is delivered through `AskReply`.
- The route selects the service directly. The gateway does not infer ask vs tell from a generic `invocation` flag.
- A body that cannot be read answers 400, and a body over the size limit (2 MiB, set explicitly on the actor router by `ACTOR_BODY_LIMIT_BYTES` so it does not move with the framework's default) answers 413, both with a fixed message and after authentication and after the target is parsed. A body that failed to arrive must never reach the actor as an empty message, because the actor would act on data the caller did not send. Rejected: treating an unreadable body as absent (an extractor that yields an absent body when reading fails), which hides truncated and oversized requests.

### Actor Discovery

- **Type-Based Lookup**: O(1) hashmap lookup by `(tenant_id, namespace, actor_type)`
- **Load Balancing**: Random selection when multiple actors of same type exist
- **404 Handling**: Returns 404 if no actors found

### Path Routing

Actors receive full HTTP path information for custom routing:

- `message.uri_path`: Full URL path (e.g., "/api/v1/actors/default/counter/metrics")
- `message.uri_method`: HTTP method (GET, POST, PUT, DELETE)
- `message.headers["http_path"]` and `message.headers["http_subpath"]`: set from the request's `path` and `subpath` fields when they are non-empty (the HTTP gateway sends no `subpath`)

### Routing Patterns

#### HTTP Gateway Architecture

gRPC and HTTP/REST share a **single TCP port**. `GrpcHttpServerBuilder` (in `crates/grpc-middleware`) uses tonic's `Routes::into_axum_router()` to merge all gRPC services into an Axum router; modular HTTP route handlers are merged on top before `http_serve::serve_connections` (the node's own accept loop over hyper-util) serves them.

```mermaid
graph TB
    subgraph Node["PlexSpaces Node (single port)"]
        Router["Axum Router<br/>(gRPC + HTTP merged)"]
        GRPC["gRPC Services<br/>(tonic Routes)"]
        HTTP["HTTP Routes<br/>(actor · node · deploy)"]
        Service["ActorService<br/>(Shared State)"]
    end

    GRPCClient["gRPC Client"] -->|"HTTP/2 + Protobuf"| Router
    HTTPClient["HTTP/JSON Client"] -->|"HTTP/1.1 or HTTP/2"| Router
    Router --> GRPC
    Router --> HTTP
    GRPC --> Service
    HTTP --> Service
    Service -->|"tell()/ask()"| Actors["Actors"]

    style Router fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style GRPC fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style HTTP fill:#0891b2,stroke:#22d3ee,stroke-width:2px,color:#fff
    style Service fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
```

**Key Design Decisions**:
- **Single Port**: gRPC (HTTP/2 + Protobuf) and REST (HTTP/1.1 or HTTP/2 + JSON) share one TCP listener — simpler firewall rules, one load-balancer target
- **`GrpcHttpServerBuilder`**: Owned by `crates/grpc-middleware`; calls `.grpc_service(svc)` for each tonic service, `.http_routes(router)` for REST, then `.build()` returns `(TcpListener, axum::Router<()>)`
- **Modular HTTP Routes**: Each domain has its own handler module under `crates/node/src/http_routes/` (`actor_routes`, `node_routes`, `deploy_routes`) composed by `all_http_routes()`
- **Shared State**: All handlers share the same `ActorServiceImpl` / `ServiceLocator` instances via `Arc`
- **Direct Service Calls**: HTTP handlers call `ActorServiceImpl` directly — no internal gRPC round-trip
- **Large modules over gRPC**: the request size is a per-METHOD property of the auth policy table (`Policy::max_request_bytes`): 5 MiB for every method except the two tenant-admin methods that take a WASM module (`DeployApplication`, `DeployModule`), which take the runtime's module limit (128 MiB) plus 1 MiB, so a real component deploys over gRPC as well as over the HTTP upload (100 MB body limit; the CLI still uses HTTP above 5 MiB). Each of those methods is the only kind of method on its own single-purpose service (`ApplicationDeployService`, `WasmRuntimeService`), because tonic applies the decode and decompression limit per service: only these two services are registered with the module-sized limit and every other service, `ApplicationService` included, with 5 MiB. The per-method cap stays in front because it refuses an oversized request before the caller is admitted (RESOURCE_EXHAUSTED). A test walks the policy table so a service with the module-sized limit hosts module methods only. Rejected: a limit per method through a custom codec wrapper (a second decoding path to maintain), a module-sized limit on `ApplicationService` (members would get 129 MiB on the same service), raising it node-wide, and refusing real modules over gRPC. The layer cap is per gRPC message and counts bytes on the wire: for native gRPC it reads each 5-byte message header (compressed flag, big-endian length) and ends the call with RESOURCE_EXHAUSTED ("request too large", fixed text) at a header declaring more than the method's limit, before any of that message's payload is read, so a client-streaming or bidirectional call may send any number of messages that each fit; gRPC-Web has no client streaming and is capped as one body (the base64 text flavour at the encoded size of the limit, `ceil(limit * 4 / 3) + 4`). A body error that is not the limit (client reset, protocol error) keeps its own status. Rejected: exempting streaming methods from the cap (nothing would bound what an unauthenticated caller makes the node buffer before admission) and a whole-stream byte total (it would end a legitimate long stream). Tonic 0.14.9 then bounds the decompressed message by the service's decode limit (5 MiB, module-sized only on the two module services), so a compressed request never inflates past the limit of the method it calls.

#### Request Flow

1. **HTTP Request Parsing**: Axum router extracts path parameters (`namespace`, `actor_type`)
2. **Query/Body Parsing**: GET requests parse query params, POST/PUT parse request body
3. **Request Construction**: Build `AskReplyRequest` or `SendMessageRequest` with:
   - Path parameters → `namespace`, `actor_type`
   - JWT claims → `tenant_id` when authentication is enabled
   - Query params or body → `payload` (JSON bytes)
   - HTTP method, headers, path, and subpath as request metadata
4. **Service Invocation**: Call `ActorServiceImpl::ask_reply` or `ActorServiceImpl::send_message` directly (not via gRPC)
5. **Response Conversion**: Convert `AskReplyResponse` or `SendMessageResponse` to HTTP/JSON:
   - `payload` (bytes) → JSON value (parsed JSON when it parses, else the UTF-8 text, else base64)
   - A successful call answers `200` with a JSON body of `success`, `payload`, `headers`, `actor_id` and `error_message`
   - A failed call answers the HTTP status of the gRPC status code (one shared table, `plexspaces_grpc_middleware::http_status::http_status_of_code`) with the JSON body `{"code": <gRPC code>, "message": ...}`

#### Actor Discovery Pattern

```rust
// 1. Type-based lookup (`ctx` carries tenant and namespace; returns Vec<ActorId>)
let actors = actor_registry.discover_actors_by_type(&ctx, actor_type).await;

// 2. Random selection (load balancing)
let selected_actor = actors.choose(&mut rng)
    .ok_or_else(|| "No actors found")?;

// 3. Message delivery to the selected actor
actor_ref.ask(&ctx, message, timeout).await
```

#### Endpoint Routing

HTTP routes map to actor runtime services:

| HTTP Endpoint | Pattern | Reply Expected |
|------------|---------|----------------|
| `GET /api/v1/actors/{...}` | AskReply | Yes |
| `GET /api/v1/actors/{...}/ask` | AskReply | Yes |
| `POST/PUT /api/v1/actors/{...}` | SendMessage | No |
| `POST/PUT /api/v1/actors/{...}/ask` | AskReply | Yes |
| `DELETE /api/v1/actors/{...}` | Stop the actor | No |

**Behavior Routing**:
- `GenServer::route_message` handles both `Call` and `Cast`
- `Call` messages: Actor must reply via `ctx.send_reply()`
- `Cast` messages: Fire-and-forget, no reply required

#### Multi-Node Routing

For distributed deployments:

```mermaid
graph TB
    Client["HTTP Client"] --> Gateway["HTTP Gateway<br/>(Node 1)"]
    Gateway --> Service["ActorService<br/>(Node 1)"]
    Service -->|"Local?"| Check{Check Node ID}
    Check -->|"Same Node"| Local["Local Mailbox<br/>(Direct)"]
    Check -->|"Different Node"| Remote["gRPC Client<br/>(Remote)"]
    Remote --> GRPC["gRPC Server<br/>(Node 2)"]
    GRPC --> Actor["Actor<br/>(Node 2)"]
    Local --> Actor2["Actor<br/>(Node 1)"]
```

**Location Transparency**: Same API works for local and remote actors - routing is automatic.

### AWS Lambda Integration

Ready for AWS Lambda Function URLs:

1. Deploy PlexSpaces Node as Lambda function
2. Enable Function URL for HTTP access
3. Route `/api/v1/actors/{namespace}/{actor_type}` to Lambda
4. Automatic scaling based on request volume

### Multi-Tenancy Architecture

PlexSpaces implements **two-level tenant isolation**:

1. **Tenant-id** (Primary isolation)
   - **Source of Truth**: the verified JWT (HTTP and gRPC); for node-to-node calls the node token. A client certificate is never a source of identity or tenant
   - **Purpose**: Tenant-level data isolation
   - **Storage**: Extracted from auth at request time, passed via `RequestContext`
   - **When empty**: Only allowed when auth is disabled

2. **Namespace** (Sub-tenant isolation)
   - **Source of Truth**: Application (when actor is part of app) or Actor creation
   - **Purpose**: Allows tenants to create multiple isolated environments
   - **Storage**: Stored in `ActorRef.namespace` and `Actor.namespace`
   - **When empty**: Represents default namespace within tenant

**Key Design Principles:**
- **Tenant-id** NEVER stored in ActorRef (comes from auth at request time)
- **Namespace** stored in ActorRef (source of truth is application/actor)
- **RequestContext** carries both through the call chain
- **Services** (locks, registry, keyvalue) take namespace as explicit parameter

**Data Flow:**
```
Auth (JWT) → tenant_id ───────┐
                              ├──→ RequestContext → Service → Repository → Database
Application/Actor → namespace ┘
```

- **Lookup Key**: `(tenant_id, namespace, actor_type)` for O(1) actor lookup
- **JWT Authentication**: Extract `tenant_id` from JWT claims only
- **Admin/Internal Contexts**: With empty namespace bypass namespace filtering for cross-namespace queries

See [Security Guide](security.md) for comprehensive multi-tenancy documentation.

See [Concepts: FaaS-Style Invocation](concepts.md#faas-style-invocation) and [Detailed Design: AskReply and SendMessage Services](detailed-design.md#askreply-and-sendmessage-services) for implementation details.

## Infrastructure Services

### Node Management Architecture

PlexSpaces provides a comprehensive node management layer with caching, SWIM probe-based liveness, and production-grade observability.

```mermaid
graph TB
    subgraph NodeManagement["Node Management Layer"]
        NodeService["NodeService<br/>(gRPC Service)"]
        NodeRegistry["NodeRegistry<br/>(TTL Cache + Probes)"]
        ObjectRegistry["ObjectRegistry<br/>(Persistent Storage)"]
    end
    
    subgraph ServiceLocator["ServiceLocator"]
        SL["Service Locator<br/>(Central Hub)"]
    end
    
    subgraph Clients["Clients"]
        Dashboard["Dashboard"]
        CLI["CLI"]
        RemoteNodes["Remote Nodes"]
    end
    
    Dashboard -->|"gRPC"| NodeService
    CLI -->|"gRPC"| NodeService
    RemoteNodes -->|"Heartbeat"| NodeService
    
    NodeService --> SL
    SL --> NodeRegistry
    NodeRegistry -->|"Cache Miss"| ObjectRegistry
    NodeRegistry -->|"Ping probes"| RemoteNodes
    
    style NodeManagement fill:#7c3aed,stroke:#a78bfa,stroke-width:3px,color:#fff
    style ServiceLocator fill:#059669,stroke:#10b981,stroke-width:2px,color:#fff
    style Clients fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
```

#### NodeService

The `NodeService` gRPC service provides comprehensive node management operations:

| RPC Method | Description |
|-----------|-------------|
| `GetReleaseSpec` | Get node configuration (secrets masked) |
| `RegisterNodes` | Register multiple nodes (batch operation) |
| `UnregisterNode` | Remove node from registry |
| `ListConnectedNodes` | Paginated list of connected nodes |
| `StreamConnectedNodes` | Streaming for large clusters |
| `GetMetrics` | Node CPU, memory, operational metrics |
| `CalculateCapacity` | Total, allocated, available resources |
| `ListNodeApplications` | Applications deployed on node |
| `GetHealth` | Node health status |
| `SendHeartbeat` | Heartbeat with capacity info |
| `ConnectNodes` | Connect to remote nodes (Erlang-style net_adm:ping) |
| `DisconnectNodes` | Disconnect from nodes |
| `Ping` | SWIM protocol ping for failure detection |
| `PingReq` | SWIM indirect probe (answers `Unimplemented` until the SWIM engine is served over RPC; see [Services](services.md#nodeservice)) |

**Health-Aware Connection**: The SDK's `NodeClient` provides production-grade health-aware connection:
- Pre-checks liveness using `SystemService.liveness_probe()` (avoids unnecessary connection attempts)
- Waits for readiness using `SystemService.readiness_probe()` (ensures node is ready)
- Exponential backoff with jitter for retries (prevents thundering herd)
- Parallel health checks for multi-node connections (efficient)
- Graceful degradation (handles partial success)

**Security Feature**: The `GetReleaseSpec` RPC automatically masks all secrets (passwords, API keys, tokens) before returning the configuration via the `SecretMasker` utility.

#### ObjectRegistry

The `ObjectRegistry` provides unified service discovery for actors, services, nodes, workflows, and other distributed objects. It uses a dedicated repository backend with indexed columns for fast queries.

**Storage Architecture**:
- **Repository Pattern**: Dedicated `ObjectRegistryRepository` trait with multiple backend implementations
- **Indexed Columns**: `object_type`, `node_id`, `health_status`, `last_heartbeat`, `object_category`, `alias` for fast queries
- **Blob Storage**: Full `ObjectRegistration` protobuf preserved in `registration_blob` column
- **Multi-Backend**: SQLite with `:memory:` (tests), SQLite (embedded), PostgreSQL (production), DynamoDB (AWS)

**Health Lifecycle** (proto-first, defined in `object_registry.proto`):
- `HEALTHY` → `DEGRADED` on first heartbeat miss (count < `max_heartbeat_failures`, default 3)
- `DEGRADED` → `DEAD` when failure count reaches `max_heartbeat_failures`
- Successful heartbeat resets failure count and restores `HEALTHY`
- NODE going `DEAD` cascades: all objects on that node are marked `DEAD`
- The node's periodic loops (idle passivation every 10 s, the stale scan) share one runner (`StoppableTask::spawn_periodic`): a pass that overruns its interval is followed by one pass at the next free tick, never a burst of catch-up passes (`MissedTickBehavior::Delay`), and stopping the node drops a pass in flight instead of waiting for it, so a hung pass cannot hold shutdown (every pass must be cancel-safe). Rejected: a copy of the loop per task (the two had drifted apart only by their first tick) and awaiting the pass on stop (the slowest actor stop would set the shutdown time).
- Node death is detected by a stale scan on its own task per node (one scan per heartbeat interval over registrations silent for three intervals); one live node, the ring successor of the stale node in the sorted live node ids, records each interval's failure, so DEAD arrives after `max_heartbeat_failures` intervals whatever the number of nodes or clusters
- Startup sweep of thin-node rows: once at every node start, after the node registered itself and before it serves, the node removes the thin rows (`thin:` ids) whose `owner_node_id` is itself, empty, or a node gone (no non-DEAD row with a heartbeat within max(3 heartbeat intervals, 30 s), found so on two looks one interval apart; a peer that heartbeats between them keeps its rows), and marks their objects dead; it runs unconditionally, with no setting. See [Security: Thin node registration](security.md#thin-node-registration).
- The ring is read from the registry's node entries of every cluster (namespace) with a keyset cursor, only when a stale peer exists. A node is electable when it is `HEALTHY`, its last heartbeat is younger than 1.5 heartbeat intervals (a node that just died leaves the ring within about 1.5 intervals instead of 3), it is not a thin node (`thin:` id; no scan runs there), and it is not stale; the scanning node is always in its own ring unless stale (the freshness rule is applied to peers only). The miss is counted on the stale row in its own tenant and namespace. Decision: the scanning node always counts itself in its ring, whatever its own heartbeat age. A scanning node whose own heartbeat is 1.5 to 3 intervals old therefore still counts itself while its peers already leave it out, so for up to 1.5 intervals the rings differ and a stale node can receive one failure too many (never one too few). Rejected alternative: applying the freshness rule to self too, which would leave a single node, or a node registered late, without a recorder. The duplicate is harmless because the failure record is idempotent: `ObjectRegistry::record_stale_heartbeat_failure` takes a `StaleObservation` (the `last_heartbeat` the scanner read and the slot, `(now - observed heartbeat) / heartbeat interval`) and, in one atomic write per backend, counts the failure only while the stored `last_heartbeat` still equals the observed one and the stored `failure_slot` is empty or smaller than the slot, then stores the slot. A second recorder of the same interval, or one that raced a heartbeat, gets `HeartbeatFailureOutcome::AlreadyRecorded` and writes nothing (benign; counted by `plexspaces_node_stale_heartbeat_failures_total{outcome}`). SQLite and PostgreSQL do it in one `UPDATE ... WHERE ... RETURNING`; DynamoDB in its existing read-then-conditional-update cycle with the two guards added to the condition. A heartbeat or a re-registration clears `failure_slot`. The slot is internal (a column and an attribute, not a proto field) and the `object_registrations` table gains the column in its creating migration, so existing databases must be recreated. Rejected: a compare-and-set on the failure count (it does not stop a recorder that reads after the first one wrote). The unconditional `record_heartbeat_failure` remains for a node judging its own actors, where a single recorder exists by construction. Time: one `Clock` serves the whole path. The node registry stamps heartbeats from it, the object registry (and every backend: SQLite, PostgreSQL, DynamoDB) stamps `updated_at`, heartbeats and the staleness cut-off from it, and the scan judges electability with it; production injects the node's `SystemClock` (`ServiceLocator::clock()`), tests share one `ManualClock`. The repository owns the clock (constructor argument) and `ObjectRegistryImpl` reads time through `ObjectRegistryRepository::clock()`, so a registry and its repository cannot disagree about "now". The registry judges staleness strictly ("older than" three intervals) and the election's freshness strictly ("younger than" 1.5 intervals), both at whole-second resolution of the stored heartbeat. Remaining windows: ring disagreement for one interval while membership changes, and clock skew between nodes shifts the freshness bound and, across a slot boundary, can still let two recorders count one interval twice
- A graceful shutdown unregisters only the shutting-down node
- `HealthStatus` enum values: `UNKNOWN=0, HEALTHY=1, DEGRADED=2, DEAD=3, STARTING=4, STOPPING=5`

**Unique Actor Placement** (Orleans grain directory pattern):
- `ObjectRegistration.alias` field (proto field 18): identity key `"{actor_type}:{name}:{namespace}:{tenant_id}"`
- `register_with_unique_alias(enforce_unique=true)` checks for active registration before inserting
- Returns `RegisterResult::AlreadyExists { grpc_address, object_id }` on conflict for forwarding
- `DEAD`/`STOPPING` stale registrations are replaced automatically

**Performance Characteristics**:
- `heartbeat()` - O(1) targeted column UPDATEs (no blob read/write), resets failure count
- `discover()` - O(log n + k) using indexed columns
- `lookup()` / `lookup_by_alias()` - O(1) primary key / unique index lookup
- `find_stale()` - Fast query using `last_heartbeat` index

**Configuration**: the node stores the registry in the shared database (`RuntimeConfig.db`, SQLite or PostgreSQL; `create_repository_from_shared_db` in `crates/actor/src/object_registry/config.rs`). There are no object-registry-specific environment variables.

See [Database Models and ER Diagram](detailed-design.md#database-models-and-er-diagram) for schema details.

#### NodeRegistry

The `NodeRegistry` wraps `ObjectRegistry` with:

- **TTL-based Caching**: Configurable cache duration (default 60s)
- **Probe-based liveness**: SWIM `Ping` probes between peers, every member that is due, once per jittered protocol period, with per-member backoff for members that do not answer (membership has no gossip or anti-entropy exchange; see [Services](services.md#nodeservice) and the SWIM decision in [Detailed Design](detailed-design.md#thin-node-and-swim)). The node starts the probe loop when it listens; every answer refreshes the peer's registration, so no shared database is needed
- **Cache Statistics**: Hits, misses, evictions for observability
- **Atomic Operations**: Lock-free where possible

```rust
// NodeRegistry usage via ServiceLocator
let node_registry = service_locator.get_node_registry().await?;
let node = node_registry.lookup_node(&ctx, "node-123").await?;
let (nodes, next_token) = node_registry.list_nodes(&ctx, None, 100, "").await?;
```

#### Node connectivity and seed nodes

**Ownership**: Node connectivity is implemented by **NodeServiceImpl** (not ServiceLocator). The node creates NodeServiceImpl from its own start instant and samplers (the same ones the dashboard uses, and the same instance backs `GET /api/v1/nodes`, so every view reports one uptime), calls `register_node_connectivity(self)` so the instance is the connectivity provider, and passes it into **ApplicationServiceImpl** at construction so deploy can connect to `ApplicationSpec.seed_nodes`.

**Automatic connection**:
- **Node startup**: Connects to `ReleaseSpec.node.cluster_seed_nodes` via `connect_to_node_addresses` after the gRPC server is up.
- **Application deploy**: Connects to `ApplicationSpec.seed_nodes` using the injected NodeConnectivity before the app runs.
- **Registry reconciliation**: A seed address is a SWIM probe target, not a node: it is not in the node cache or the ObjectRegistry, and `list_nodes`, `lookup_node` and the dashboard never show it. SWIM probes it (one target per canonical address:port) and only the answer, which carries the real node id, registers a node. Nodes that report a different cluster are removed during reconciliation.

**Connect timeout**: 1 second per address, minimum 5s, maximum 5 minutes. See [Services Reference](services.md#node-connectivity-and-seed-nodes).

**Cluster matching**: NodeServiceImpl holds `local_cluster` (from release spec when using `with_release_spec`). After a successful ping, the remote node is registered only if the remote cluster matches the effective local cluster (or either is unspecified). Address lookup for "already registered" compares canonical keys (`node_addresses_equivalent`): the scheme is ignored and loopback aliases (`localhost`, `127.0.0.1`, `0.0.0.0`, `::1`) are equal.

### Channel Factory Architecture

The `ServiceLocator` includes a channel factory with priority-based backend selection:

```mermaid
graph LR
    subgraph ChannelFactory["Channel Factory"]
        Create["create_channel()"]
        Select["select_backend()"]
    end
    
    subgraph Backends["Available Backends"]
        Kafka["Kafka<br/>(Priority 1)"]
        NATS["NATS<br/>(Priority 2)"]
        SQS["SQS<br/>(Priority 3)"]
        ProcessGroup["ProcessGroup<br/>(Priority 4)"]
        InMemory["InMemory<br/>(Fallback)"]
    end
    
    Create --> Select
    Select -->|"Check Available"| Kafka
    Select -->|"Fallback"| NATS
    Select -->|"Fallback"| SQS
    Select -->|"Fallback"| ProcessGroup
    Select -->|"Final Fallback"| InMemory
    
    style ChannelFactory fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
    style Backends fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
```

**Backend Priority Order**:
1. **Kafka**: Enterprise-grade, when `brokers` configured
2. **NATS**: Lightweight messaging, when `servers` configured
3. **SQS**: AWS integration, when `region` configured
4. **ProcessGroup**: In-cluster multicast
5. **InMemory**: Local development fallback

### Secret Masking

All API responses containing sensitive data use the `SecretMasker` utility:

```rust
use plexspaces_actor::{mask_release_spec, SecretMasker, DEFAULT_MASK};

// Mask all secrets in ReleaseSpec before returning via API
let masked_spec = mask_release_spec(release_spec);

// Custom masking patterns (matched case-insensitively as substrings of field names)
let masker = SecretMasker::new(
    vec!["api_key".into(), "connection_string".into()],
    DEFAULT_MASK.to_string(),
);
let masked = masker.mask_field("password", sensitive_value);
```

**Default Masked Field Patterns** (`SecretMasker::default()`): `password`, `secret`, `token`, `key`, `credential`, `auth`, `private`, `api_key`, `apikey`, `access_key`, `accesskey`, `secret_key`, `secretkey`, `bearer`, `jwt`, `certificate`, `cert`, `private_key`, `privatekey`. The mask is `***REDACTED***`.

## Security

### Multi-Tenancy

PlexSpaces enforces mandatory tenant isolation through:

- **Two-level isolation**: Tenant-id (from auth) + Namespace (from application/actor)
- **RequestContext**: Carries tenant_id and namespace through entire call chain
- **Database-level enforcement**: All queries filter by tenant_id and namespace
- **Resource quotas**: Per-tenant resource limits (CPU, memory, storage)

See [Multi-Tenancy Architecture](#multi-tenancy-architecture) and [Security Guide](security.md) for details.

### Authentication (JWT)

PlexSpaces signs and verifies JWTs with **ES256** only (asymmetric ECDSA P-256). The private key signs tokens; the public key verifies them and is exposed on a JWKS endpoint so external services can verify PlexSpaces-issued tokens. HS256 shared secrets are rejected.

**Key Resolution Order** (the release config fields `private_key_pem` / `private_key_file` win; the two env vars are read only when both fields are blank; first match wins):
1. `PLEXSPACES_JWT_PRIVATE_KEY` env var (inline PEM for Docker/K8s secrets)
2. `PLEXSPACES_JWT_PRIVATE_KEY_FILE` env var or config (path to PEM file; generated and saved if the file is missing, but only on a node without seed nodes)
3. An ephemeral in-memory ES256 key if `auto_generate_key: true`, honoured only when authentication is disabled. With authentication enabled and no persistent key the node refuses to start.

**JWKS Endpoint**: `GET /.well-known/jwks.json` exposes the ES256 public key in JWK format for external services to verify PlexSpaces-issued tokens.

**Configuration** (in `release-auth.yaml`):
```yaml
security:
  jwt:
    auto_generate_key: true    # only honoured when auth is disabled
    private_key_file: ""   # reads PLEXSPACES_JWT_PRIVATE_KEY_FILE
```

### Network Security

- Node-to-node calls carry a node token over TLS (outbound client certificates from `PLEXSPACES_MTLS_*`); inbound TLS/mTLS is opt-in (`runtime.security.mtls.inbound_tls`, default `off`; see [Security Guide](security.md#what-is-and-is-not-enforced))
- Service mesh integration
- Firewall rules

## SDK Distribution

PlexSpaces SDKs are designed so external projects can import them without a local checkout.

### Import by Language

| Language | Import Method | Example |
|---|---|---|
| Rust | Git-tag Cargo dependency | `plexspaces-sdk = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3" }` |
| Go | Go module proxy | `require github.com/bhatti/PlexSpaces/sdks/go v0.1.3` |
| Python | PyPI | `pip install plexspaces==0.1.0` |
| TypeScript | npm | `npm install @plexspaces/sdk@0.1.0` |

### Release Process

1. Run `scripts/tag-release.sh <VERSION>` — validates build, bumps workspace version, prints exact `git tag` commands
2. User pushes the git tags (user controls all git operations — Rule #5)
3. `.github/workflows/release.yml` CI pipeline runs on tag push: publishes Python SDK to PyPI, TypeScript SDK to npm, Docker image; creates GitHub release

### Notes

- **Rust**: Git-tag import lets Cargo resolve the entire workspace from a single reference — no individual crate publishing to crates.io needed for the ~15 internal workspace crates.
- **Go**: Tag named `sdks/go/v0.1.3` makes the module importable via Go module proxy — no separate repo needed.

## Performance Tuning

PlexSpaces is optimized to approach Erlang/BEAM-like efficiency on Tokio. The key levers are:

### Runtime Thread Pool

Set these environment variables before starting the node:

| Variable | Default | Purpose |
|----------|---------|---------|
| `PLEXSPACES_WORKER_THREADS` | `num_cpus` | Tokio async worker threads |
| `PLEXSPACES_MAX_BLOCKING_THREADS` | `512` | `spawn_blocking` pool size |

```bash
PLEXSPACES_WORKER_THREADS=8 PLEXSPACES_MAX_BLOCKING_THREADS=64 plexspaces start
```

### gRPC Compression

Node-to-node traffic with large payloads can be compressed on the wire with `runtime.grpc.compression` (`off` default, `accept_only`, `enabled`; gzip or zstd). tonic compresses every message once enabled (no size threshold), so use it where bandwidth, not CPU, is the bottleneck. See [Installation: gRPC compression](installation.md#grpc-compression) for the two-step rollout.

### Mailbox Architecture (Sender/Receiver Split)

`Mailbox::new()` returns `(Mailbox, MailboxReceiver)`:

- **`Mailbox`** — sender side, `Arc`-shareable; used by all message senders
- **`MailboxReceiver`** — consumer side, `!Clone !Sync`, owned exclusively by the actor task

This needs no `tokio::sync::Mutex` per dequeue. The actor loop uses a single flat `tokio::select!` over ctrl and data channels — no nested select state machines.

### Delivery Semantics

| Path | Guarantee |
|------|-----------|
| In-memory mailbox | at most once; a crash loses queued messages |
| Durable mailbox (persistent channel) | **at least once**: acked after the handler succeeded, nacked on failure, redelivered after the visibility timeout if neither happened |
| Messages with an `idempotency_key` | processed once per key by an actor that opts in (`ActorConfig.mailbox.idempotency.enabled`; off by default) while its idempotency store remembers it (in-memory by default, 10,000 keys per tenant and namespace, 300 s; actors with the same config share one store); a redelivery of a completed key is acked and skipped; messages without a key never touch the store |

Durable handlers must be idempotent. Asking for a durable mailbox (`enable_persistence`, an injected
channel, or a persistent `channel_provider`) from a backend that cannot persist and redeliver fails
at actor creation with `MailboxError::PersistenceUnavailable`; mailboxes are never silently
downgraded to memory. Details: [channel README](../crates/channel/README.md#mailbox-feature-mailbox) and
[durability](durability.md#delivery-guarantee).

### Cooperative Scheduling Budget

Each actor processes at most **32 consecutive messages** before calling `tokio::task::yield_now()`. This mirrors Erlang's reduction counting and prevents message-burst actors from starving neighbors on the same worker thread.

### Runtime Tracing Control

All actor tracing is **disabled by default** (zero overhead). Enable selectively at runtime via:

```bash
# Enable tracing for all Counter actors
curl -X POST http://localhost:8080/api/v1/admin/tracing/enable \
  -H 'content-type: application/json' \
  -d '{"target": "TRACING_TARGET_ACTOR_TYPE", "actor_type": "Counter"}'

# Check current state
curl http://localhost:8080/api/v1/admin/tracing/status

# Disable all tracing
curl -X POST http://localhost:8080/api/v1/admin/tracing/disable \
  -d '{"target": "TRACING_TARGET_ALL"}'
```

The same API is available over gRPC as `TracingControlService`. **Note**: the toggle applies to actors spawned after the call; restart running actors to change their dispatcher.

See [Detailed Design](detailed-design.md#performance-internals) for implementation details.

## Outbox & Flow Control

PlexSpaces provides sender-side and receiver-side flow control for high-fan-out messaging via the `outbox` feature of `plexspaces-channel` (`plexspaces_channel::outbox`).

### Components

| Component | Role | Layer |
|-----------|------|-------|
| `ConcurrencyLimiter` | AIMD concurrency control (additive increase, multiplicative decrease) | Sender-side |
| `OutboxRelay` | Async drain loop: dequeues from channel, delivers via permits | Sender-side |
| `PartitionedOutboxRelay` | N independent partitions with hash routing for million-target scale | Sender-side |
| `HashRouter` | FNV-1a hash routing: same target always maps to same partition | Sender-side |
| Dispatch helpers | `parse_dispatch_request`, `build_dispatch_response`, `validate_config` utilities | Shared |

### Metrics

All outbox components emit metrics via the `metrics` crate facade (same recorder as gRPC/actor metrics). Naming follows `plexspaces_outbox_*`. Every series carries the bounded labels `tenant_id` and `namespace`: a limiter or relay is built for the scope of a `RequestContext` (`ConcurrencyLimiter::new(&ctx, &config)`, `OutboxRelay::new(&ctx, ...)`), so two scopes never share counters, limits or permits, and an empty tenant is rejected at construction.

| Metric | Type | Description |
|--------|------|-------------|
| `plexspaces_outbox_limiter_success_total` | counter | Permits completed successfully |
| `plexspaces_outbox_limiter_rejection_total` | counter | RESOURCE_EXHAUSTED rejections (triggers multiplicative decrease) |
| `plexspaces_outbox_limiter_acquire_rejected_total` | counter | Permit acquisition failures (at capacity) |
| `plexspaces_outbox_limiter_current_limit` | gauge | Current AIMD concurrency limit |
| `plexspaces_outbox_limiter_in_flight` | gauge | Permits currently held |
| `plexspaces_outbox_relay_delivered_total` | counter | Messages successfully delivered |
| `plexspaces_outbox_relay_errors_total` | counter | Non-backpressure delivery failures |
| `plexspaces_outbox_relay_backpressure_total` | counter | RESOURCE_EXHAUSTED responses from targets |
| `plexspaces_outbox_relay_retries_total` | counter | Messages requeued for retry |
| `plexspaces_outbox_relay_dead_lettered_total` | counter | Messages moved to dead letter after exhausting retries |
| `plexspaces_outbox_relay_pending` | gauge | Batch size of last dequeue |

### Partitioned Dispatch

When a single relay becomes a bottleneck (millions of target actors), `PartitionedOutboxRelay` distributes messages across N independent partitions. Each partition runs its own relay task with its own channel and AIMD limiter. `HashRouter` maps `target_actor_id → partition` using FNV-1a mod N, preserving per-recipient ordering.

**State**: Partitions use in-memory channels (not durable). AIMD limits and counters are in-process atomics, lost on restart. For durable partitions, compose N `OutboxRelay` instances with DB-backed channels and a `HashRouter` directly.

**Scaling partition count**: Create a new relay with desired N, drain old relay to zero, switch. No rebalancing — channels are transient queues, not persistent logs.

**Monitoring**: All partition relays of a scope emit to the same `plexspaces_outbox_*` series (counters aggregate automatically; gauges are last-writer-wins). For per-partition drill-down, call `status()` which returns `PartitionedDispatcherStatus` with per-partition delivered/failed/pending/in_flight/AIMD limit.

See [Detailed Design — PartitionedOutboxRelay](detailed-design.md) for configuration reference, state storage table, gotchas, and testing commands.

### Retry Policy

All retry/backoff configuration uses the canonical `RetryPolicy` from `common.proto` (the one retry type). The Rust implementation in `plexspaces-common::retry` provides exponential backoff with configurable jitter ratio, max delay cap, and error-type filtering.

## See Also

- [Concepts](concepts.md): Core concepts explained in detail
- [Detailed Design](detailed-design.md): Component deep-dives
- [Getting Started](getting-started.md): Quick start guide
- [Use Cases](use-cases.md): Real-world applications
