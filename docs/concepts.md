# PlexSpaces Concepts

This page is the glossary and mental model. Every other doc links here for the meaning of a term.
Each entry has a few plain sentences and a link to the deep page. Read it once, top to bottom.
Written for beginners and AI coding agents.

## Contents

1. [How the pieces fit](#1-how-the-pieces-fit)
2. [Actor basics](#2-actor-basics): actor, mailbox, behavior, message, ActorRef, ActorContext
3. [Failure and lifetime](#3-failure-and-lifetime): supervisor, facet, virtual actor
4. [Isolation](#4-isolation): tenant, namespace, RequestContext
5. [State and data](#5-state-and-data): journal, checkpoint, TupleSpace, key-value store, channel
6. [Running things](#6-running-things): application, node, cluster, WASM component, WIT
7. [Groups](#7-groups): process group, shard group, workflow
8. [Design rules](#8-design-rules)
9. [Which doc next](#9-which-doc-next)

---

## 1. How the pieces fit

```mermaid
flowchart TD
    Client["Client: SDK, REST, gRPC, browser"] --> Node["Node: one running process"]
    Node --> App["Application: actors defined in app-config.toml"]
    App --> Actor["Actor: state plus mailbox"]
    Actor --> Facets["Facets: durability, timers, metrics"]
    Actor --> Data["TupleSpace, key-value store, channels"]
    Sup["Supervisor"] -->|"restarts"| Actor
    Node --> Cluster["Cluster: nodes that know each other"]
    Facets --> Journal["Journal: log for replay"]
```

Read it like this:
1. A **client** sends a message to an actor by name. It does not care which node runs it.
2. The **node** looks the actor up and drops the message in its mailbox.
3. The actor handles one message at a time. **Facets** add durability, timers and metrics around it.
4. If the actor crashes, its **supervisor** starts a new one.
5. Actors share data through the TupleSpace, the key-value store and channels.

One rule above all: actors never share memory. They send messages.

---

## 2. Actor basics

### Actor
A small program with private state and an inbox. It handles one message at a time, so you never write locks. Actors are cheap, so you use one per user, order, agent or session.
Deep page: [Actor system](actor-system.md#1-actors-behaviors-and-a-first-example).

### Mailbox
The actor's inbox, a queue of messages. The runtime takes one message, runs your handler, then takes the next. A bounded mailbox that is full refuses new messages, which gives you backpressure. Other mailbox types (priority, durable SQLite) exist in `crates/channel/src/mailbox/`.
Deep page: [Actor system](actor-system.md#4-lifecycle), [Message routing](message-routing.md).

### Behavior
The pattern an actor follows. You pick one with an annotation (a Rust attribute macro, or a decorator in Python and TypeScript):

| Behavior | Annotation | Use it for |
|---|---|---|
| GenServer | `#[gen_server_actor]` | Request and reply: accounts, caches, sessions. The default choice |
| GenEvent | `#[event_actor]` | Reacting to events with no reply: audit logs, notifications |
| GenStateMachine (FSM) | `#[fsm_actor]` | Behavior that depends on a state: idle, running, done |
| Workflow | `#[workflow_actor]` | Long, durable processes with signals and queries |

The names come from Erlang/OTP, the platform that made "let it crash" famous.
Deep page: [Actor system](actor-system.md#1-actors-behaviors-and-a-first-example).

### Message, tell and ask
A **message** is bytes plus metadata (id, sender, receiver, type, headers). You send it two ways:

| Call | Meaning | Build the message with |
|---|---|---|
| `tell(&ctx, msg)` | Fire and forget. Returns once the message is queued | `cast_message(json!({...}))` |
| `ask(&ctx, msg, timeout)` | Request and reply. Returns the reply or a timeout error | `call_message(json!({...}))` |

Always build messages with the SDK helpers, never with `Message { .. }` by hand. An actor cannot ask itself.
Deep page: [Actor system](actor-system.md#3-actorref-tell-ask-local-and-remote), [Message routing](message-routing.md).

### ActorRef
A cheap, cloneable handle to an actor. The same `tell` and `ask` work whether the actor is in this process or on another node. This is **location transparency**: your code never says where the actor lives.
Deep page: [Actor system](actor-system.md#3-actorref-tell-ask-local-and-remote).

### ActorContext
What the runtime hands to every handler. It gives the handler its own id, a way to reply, the **service locator** (a per-node lookup object that hands out services such as the tuplespace and channels; [details](#node-roles-servicelocator-and-release-config)), and the `trap_exit` flag. Handlers use it instead of global state, because PlexSpaces has no global state.
Deep page: [Actor system](actor-system.md#12-dependency-map).

### ActorId
The canonical name of an actor: `{name}//{actor_type}::{namespace}@{node_id}`, for example `account-123//gen_server::accounts@bank-node`. Build it with `ActorId::new` or `ActorId::from_canonical`, never with `format!`.
Deep page: [Actor system](actor-system.md#2-identity-actorid-tenant-namespace).

---

## 3. Failure and lifetime

### Supervisor
An actor that starts child actors, watches them and restarts them when they fail. Supervisors nest into trees. You pick a strategy:

| Strategy | When a child fails |
|---|---|
| `one_for_one` | Restart only that child (default) |
| `one_for_all` | Restart every child |
| `rest_for_one` | Restart that child and the ones started after it |

Restart limits stop crash loops: past `max_restarts` in the time window, the supervisor gives up and tells its parent. Related: a **link** ties two actors so one failing stops the other; a **monitor** only notifies.
Deep page: [Actor system](actor-system.md#6-supervision-crashes-restarts-links-monitors).

### Facet
A plug-in attached to an actor that adds a capability without changing the actor's code. A facet can run before and after each message and on lifecycle events. Declare facets in the annotation (`#[gen_server_actor(facets = ["durability"])]`) or in `app-config.toml`. They run in priority order, highest number first.

| Facet | Adds |
|---|---|
| `virtual_actor` | Activate on first message, passivate when idle |
| `durability` | Journal and checkpoints, so state survives crashes |
| `timer` | In-memory timers (lost on restart) |
| `reminder` | Durable timers that survive restarts and fire at least once |
| `metrics`, `logging`, `execution_trace` | Observability |
| `schema_validation` | Reject messages with the wrong shape |
| `keyvalue`, `locks`, `registry`, `process_group` | Capability access |

Deep pages: [Actor system](actor-system.md#7-facets), [Detailed design](detailed-design.md).

### Virtual actor
An actor that always has an address but is not always in memory. The first message activates it. After an idle timeout the runtime stops the instance to save memory (passivation). The id stays valid. This is the Orleans "grain" idea, and it lets you model millions of users with few resources.
Deep page: [Actor system](actor-system.md#8-virtual-actors-object-registry-node-health).

---

## 4. Isolation

### Tenant, namespace and RequestContext
A **tenant** is the customer or security boundary. A **namespace** is a group inside a tenant, such as an app or an environment. Both travel in a **RequestContext**, which is the first argument of nearly every runtime call (`spawn(&ctx, ...)`, `tell(&ctx, ...)`).

```rust
use plexspaces_sdk::{RequestContext, RequestContextExt};
let ctx = RequestContext::new_without_auth("my-tenant".into(), "demo".into());
```

With authentication on, the tenant comes from the verified JWT (a signed login token), never from the caller's input. Every registry, store and query is keyed by tenant, so one tenant cannot see another's actors, tuples or data. Do not use `RequestContext::system_admin()` in application code. It skips tenant checks and is only for node start-up.
Deep pages: [Security](security.md), [Actor system](actor-system.md#2-identity-actorid-tenant-namespace).

---

## 5. State and data

### Journal and checkpoint
The **journal** is an append-only log of what an actor received and did. After a crash the runtime replays it to rebuild the state. A **checkpoint** is a saved snapshot of the state, so recovery starts from the snapshot instead of the beginning. Turn it on with the `durability` facet and spawn with `spawn_with_storage`. Storage backends are SQL (SQLite or PostgreSQL) and DynamoDB. Handlers on durable actors must be safe to repeat, because a message in flight at a crash is replayed.
Deep page: [Durability](durability.md).

### TupleSpace
A shared board where actors write **tuples** (lists of values) and others read or take them by pattern, with wildcards. This is the Linda model. Writers and readers do not know each other and need not run at the same time. `read` leaves the tuple, `take` removes it. Backends: SQL (SQLite or PostgreSQL), Redis, DynamoDB. Good for work queues, blackboards and agent coordination.
Deep pages: [Detailed design](detailed-design.md), [SDK](sdk.md) (`host.ts` in WASM actors).

### Key-value store
A tenant-scoped store for small values, with locks and leases (`crates/keyvalue`). Backends: SQLite, PostgreSQL, Redis, DynamoDB. WASM actors use `host.kv`.
Deep page: [SDK](sdk.md).

### Channel
A named message pipe between producers and consumers, with acknowledge (ack), negative-acknowledge (nack) and a dead letter queue for poison messages. Backends: in-memory, SQLite, Redis, Kafka, NATS, SQS, UDP multicast, and process-group. The **outbox** (`outbox` module) adds store-and-forward with retry, plus AIMD flow control (the TCP-style rule: slow down fast when the receiver is full, speed up slowly).
Deep pages: [Detailed design](detailed-design.md), [Message routing](message-routing.md).

---

## 6. Running things

### Application
A deployable bundle: one WASM file (or Rust code) plus an `app-config.toml`. The file declares the supervision tree, the child actors, their facets, dependencies on other applications, and static files. One parser reads it everywhere (CLI, HTTP deploy, apps directory) and rejects unknown keys. The tenant is never in the file; it comes from the token.

```toml
[supervisor]
strategy = "one_for_one"

[[supervisor.children]]
name = "calculator"
actor_type = "calculator_wasm"
restart = "permanent"
facets = [{ type = "virtual_actor", priority = 100, config = { idle_timeout = "10m" } }]
```

Deep pages: [WASM deployment](wasm-deployment.md#app-configtoml-keys), [CLI](cli.md).

### Node
One running PlexSpaces process. It hosts actors and serves gRPC, REST, WebSocket and the dashboard on one port (default 8000). Start it with `plexspaces start` or embed it in Rust with `NodeBuilder`. A node id names it inside a cluster.
Deep pages: [Architecture](architecture.md), [Installation](installation.md), [CLI](cli.md).

### Cluster
Several nodes that know about each other. Nodes find peers from seed addresses and check liveness with SWIM-style probes: each node pings the others, and repeated misses mark a node `DEAD`. A **thin node** (a browser or a firewalled host with only an outbound link; [details](#node-roles-servicelocator-and-release-config)) joins over WebSocket and is not probed. Messages to an actor on another node go over gRPC or WebSocket, with the tenant carried in the request metadata.
Deep pages: [Architecture](architecture.md#7-deployment-topologies), [WebSocket](websocket.md).

### WASM component and WIT
Go, Python and TypeScript actors compile to **WebAssembly (WASM)**, a sandboxed binary format. The node runs them with wasmtime, one instance per actor. **WIT** is the interface language that lists what a guest may call on the host: send messages, key-value, tuplespace, locks, blobs, outbound HTTP, durability, timers. There is one package, `plexspaces:actor@0.1.0` (`wit/plexspaces-actor/`), with two worlds: `actor-world` is the deployable one every SDK targets, including Rust (bytes at the boundary), and `plexspaces-actor` is a separate typed world. Rust actors can also run natively with no WASM.
Deep pages: [Polyglot](polyglot.md), [WIT design](wit-design.md), [WASM deployment](wasm-deployment.md).

---

### Node roles, ServiceLocator and release config
A **full node** hosts actors and runs the cluster services. A **thin node** differs only in transport: it keeps one outbound WebSocket to a full node (browsers, firewalled hosts, edge agents) instead of serving gRPC, and the full node routes tells and asks to it over that session ([details](websocket.md)). The **ServiceLocator** is the per-node lookup object that hands actors their services (registry, channels, key-value); it is passed in, never global. The **release config** (`release.yaml`, loaded as `RuntimeConfig`) sets ports, storage backends and auth for one node. Names without a namespace use the `default` namespace.

### Elastic pool, object registry and outbox
An **elastic pool** grows and shrinks a set of worker actors with load. The **object registry** maps names (actors, groups) to the node that hosts them and tracks their health. The **outbox** stores messages that could not be delivered so they can be retried; messages that keep failing go to a **dead-letter queue (DLQ)**, and an **idempotency** key stops a retry from being applied twice.

### Capability facets and the behavior stack
Besides durability and timers, **capability facets** (`keyvalue`, `locks`, `process_group`, `secrets`, ...) give an actor access to a service. A message passes through the facets in priority order, then the **behavior** (GenServer, GenEvent, GenStateMachine, Workflow) runs the handler.

## 7. Groups

### Process group
A named set of actors, like Erlang `pg`. Actors join and leave, and a publisher sends to every member. Use it for pub-sub and broadcasts.
Deep page: [Actor system](actor-system.md#9-messaging-extras).

### Shard group
N actors of one type that each own a slice of the data. You can broadcast, scatter-gather (same query to every shard, then combine), reduce (SUM, MAX, MIN and others) and barrier (wait for all). Use it for parallel inference, indexing and data-parallel jobs.
Deep pages: [Actor system](actor-system.md#9-messaging-extras), [Detailed design](detailed-design.md).

### Workflow
A durable, multi-step process with signals (external events), queries (read state) and recovery after a crash. Add `#[workflow_actor]`. It checkpoints each step, so a restart skips finished steps. Use it for orders, approvals and LLM pipelines that must not repeat paid calls.
Deep pages: [Durability](durability.md), [Detailed design](detailed-design.md).

---

## 8. Design rules

| Rule | Why |
|---|---|
| Proto first: data types live in `proto/`, behavior in Rust | One contract for Rust, Python, Go and TypeScript |
| No global state: everything is injected | Tests and tenants stay isolated |
| Location transparency | Move actors between nodes without code changes |
| Let it crash, supervisors restart | Simpler than defensive code in every handler |
| Tenant on every call | Isolation is a security requirement, not an option |
| Use SDK helpers (`spawn`, `call_message`, annotations) | Low-level factories and hand-built messages break easily |

---

## 9. Which doc next

| You want to | Read |
|---|---|
| Run your first actor | [Getting started](getting-started.md) |
| Copy a recipe | [Usage](usage.md) |
| Understand the runtime in depth | [Actor system](actor-system.md) |
| See the layers and crates | [Architecture](architecture.md) |
| Pick an example for your problem | [Use cases](use-cases.md), [examples](../examples/README.md) |
| Write actors in Go, Python or TypeScript | [SDK](sdk.md), [Polyglot](polyglot.md) |
| Deploy and operate | [CLI](cli.md), [Installation](installation.md), [WASM deployment](wasm-deployment.md) |
| Work as an AI agent in this repo | [llms.txt](../llms.txt), [agents](agents/README.md) |
| Secure it | [Security](security.md) |
| Look up a feature's design | [Detailed design](detailed-design.md) |
