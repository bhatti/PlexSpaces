# Polyglot WASM Development Guide

## Overview

PlexSpaces supports **polyglot development** - you can write actors, applications, services, and workflows in multiple languages (Python, TypeScript/JavaScript, Rust, Go) and deploy them as WebAssembly (WASM) modules to PlexSpaces nodes. All languages share the same **WIT (WebAssembly Interface Types)** abstractions, ensuring consistent behavior across languages.

**Key Benefits:**
- ✅ **Language Choice**: Use the best language for each task (Python for ML, TypeScript for web integration, Rust for performance)
- ✅ **Unified Abstractions**: All languages use the same WIT interfaces for framework services
- ✅ **Type Safety**: WIT provides type-safe interfaces across languages
- ✅ **Isolation**: Each WASM module runs in isolation with resource limits
- ✅ **Dynamic Deployment**: Deploy applications at runtime without restarting nodes

> **📦 SDKs Available!** For Python, use the [PlexSpaces Python SDK](sdk.md) (decorator-based: `@actor`, `@event_actor`, `@workflow_actor`, `@handler`, `state()`). For TypeScript, use the [PlexSpaces TypeScript SDK](sdk.md#typescript-sdk) (decorators for actor metadata plus base classes/runtime helpers). For Go, use the [PlexSpaces Go SDK](sdk.md#go-sdk) (typed actor definitions such as `GenServerActor`, `EventActor`, `WorkflowActorDefinition`). All target the same `plexspaces-actor` WIT world.

### Protocol buffers and typed SDK models

At build time, **WIT** defines the WASM boundary (`payload` is `list<u8>`, protobuf wire bytes for structured requests). Separately, **Protocol Buffers** under `proto/` define the framework’s RPC and shared data contracts. **`make proto`** generates Rust server/client code **and** optional typed models for Python, TypeScript, and Go under `sdks/` (see [SDK guide — Proto generation](sdk.md)). That keeps workflow and common types aligned across languages for tooling and non-WASM clients; SDK handlers exchange these generated models (or SDK-native values) and the SDK encodes them to bytes at the WIT layer.

## Supported Languages

| Language | Compiler | WASM Size | Runtime Performance | Best For |
|----------|----------|-----------|---------------------|----------|
| **Python** | `componentize-py` | 30-40MB | Moderate | ML, data processing, rapid prototyping |
| **TypeScript/JavaScript** | `jco componentize` | 500KB-2MB | Good | Web integration, rapid development (actor-world WIT) |
| **Rust** | `cargo` (wasm32-wasip1) + `wasm-tools` | 100KB-1MB | Excellent | Production, performance-critical |
| **Go** | `tinygo` | 2-5MB | Good | Good balance, fast iteration |

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│              PlexSpaces Node                                │
├─────────────────────────────────────────────────────────────┤
│                                                              │
│  ┌──────────────────────────────────────────────────────┐  │
│  │  WASM Runtime (wasmtime)                             │  │
│  │  - Loads and executes WASM modules                 │  │
│  │  - Provides WIT host functions                       │  │
│  │  - Enforces resource limits                         │  │
│  └──────────────────────────────────────────────────────┘  │
│                          │                                   │
│                          ▼                                   │
│  ┌──────────────────────────────────────────────────────┐  │
│  │  Polyglot WASM Applications                          │  │
│  │                                                      │  │
│  │  ┌──────────────┐  ┌──────────────┐  ┌──────────┐  │  │
│  │  │ Python Actor │  │ TypeScript   │  │ Rust     │  │  │
│  │  │ (Python)     │  │ Actor (TS)   │  │ Actor    │  │  │
│  │  └──────────────┘  └──────────────┘  └──────────┘  │  │
│  │         │                  │                 │        │  │
│  │         └──────────────────┼─────────────────┘        │  │
│  │                            │                            │  │
│  │                            ▼                            │  │
│  │  ┌──────────────────────────────────────────────┐     │  │
│  │  │  WIT Host Functions (Unified Interface)     │     │  │
│  │  │  - messaging, tuplespace, keyvalue, etc.    │     │  │
│  │  └──────────────────────────────────────────────┘     │  │
│  └──────────────────────────────────────────────────────────┘  │
│                          │                                   │
│                          ▼                                   │
│  ┌──────────────────────────────────────────────────────┐  │
│  │  Framework Services                                  │  │
│  │  - ActorService, TupleSpace, KeyValue, Blob, etc.   │  │
│  └──────────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────┘
```

## WIT Abstractions

All polyglot applications use the same **WIT (WebAssembly Interface Types)** interfaces, defined in `wit/plexspaces-actor/`. These provide a unified, type-safe API across all languages.

### Core Abstractions

#### 1. **Messaging** (`messaging.wit`)
Actor-to-actor communication:
- `tell(to: actor-id, msg-type: string, payload: payload) -> result<message-id, actor-error>`
- `ask(to: actor-id, msg-type: string, payload: payload, timeout-ms: duration-ms) -> result<payload, actor-error>`
- `reply`, `forward`, `spawn(module-ref, initial-state, options)`, `stop`, `link`, `unlink`, `monitor`, `demonitor`, `self-id`, `parent-id`, `now`, `sleep`, `send-after`, `cancel-timer`

The `actor-world` guests (all SDKs) use the `host-actor` interface instead (`send`, `ask`, `spawn`, ...; see [WASM deployment](wasm-deployment.md#wit-interface-actor-world)).

**Use Cases**: Request-reply patterns, actor spawning, message routing

**Multi-node leader-worker**: For one logical run with work split across nodes, the first node is the leader. All SDKs (Rust, Python, TypeScript, Go) provide the same leader-worker API: **list worker node IDs** and **spawn actor on node** (for non-virtual workers). Virtual actors are created lazily on first message—no ensure step. See [SDK - Leader-worker](sdk.md#leader-worker-multi-node-one-run).

#### 2. **TupleSpace** (`tuplespace.wit`)
Linda-style distributed coordination:
- `write(ctx: context, tuple-data: tuple-data)`, `write-with-ttl`
- `read(ctx: context, pattern-data: pattern) -> result<option<tuple-data>, actor-error>`, `read-blocking`
- `take(ctx: context, pattern-data: pattern) -> result<option<tuple-data>, actor-error>`, `take-blocking`
- `read-all(ctx: context, pattern-data: pattern, limit: u32) -> result<list<tuple-data>, actor-error>`
- `count(ctx: context, pattern-data: pattern) -> result<u64, actor-error>`
- `subscribe`, `unsubscribe`, `compare-and-swap`

**Use Cases**: Distributed coordination, result sharing, pattern matching

#### 3. **Key-Value Store** (`keyvalue.wit`)
Distributed key-value storage:
- `get(ctx: context, key: string) -> result<option<payload>, actor-error>`
- `put(ctx: context, key: string, value: payload, ...)`
- `put-with-ttl(ctx: context, key: string, value: payload, ttl-ms: duration-ms)`
- `delete(ctx: context, key: string)`
- `exists(ctx: context, key: string)`
- `list-keys(ctx: context, prefix: string, limit: u32) -> result<list<string>, actor-error>`
- `compare-and-swap(ctx: context, key: string, expected: option<payload>, new-value: payload) -> result<bool, actor-error>`
- `increment(ctx: context, key: string, delta: s64) -> result<s64, actor-error>`
- `watch`, `unwatch`

**Use Cases**: State storage, caching, distributed counters

#### 4. **Blob Storage** (`blob.wit`)
Large object storage:
- `upload(ctx: context, bucket: string, key: string, data: payload, content-type: option<string>) -> result<blob-metadata, actor-error>`
- `download(ctx: context, blob-id: string, bucket: string, key: string) -> result<payload, actor-error>`
- `delete(ctx, blob-id, bucket, key)`, `exists(ctx, blob-id, bucket, key) -> result<bool, actor-error>`
- `metadata(ctx, blob-id, bucket, key) -> result<blob-metadata, actor-error>`
- `list-blobs(ctx: context, bucket: string, prefix: string, limit: u32) -> result<list<blob-metadata>, actor-error>`
- `copy(ctx, source-blob-id, source-bucket, source-key, dest-bucket, dest-key) -> result<blob-metadata, actor-error>`

**Use Cases**: File storage, media files, large data objects

#### 5. **Channels** (`channels.wit`)
Queues and pub/sub:
- `channel-send(ctx: string, channel-name: string, msg-type: string, payload: payload) -> result<message-id, actor-error>` (and `channel-send-with-options`)
- `channel-receive(ctx: string, channel-name: string, timeout-ms: duration-ms) -> result<option<channel-message>, actor-error>`
- `channel-publish(ctx, channel-name, msg-type, payload)`, `channel-subscribe(ctx, channel-name, filter)`, `channel-unsubscribe(subscription-id)`
- `channel-create`, `channel-delete`, `channel-depth(ctx, channel-name) -> result<u64, actor-error>`
- `channel-ack` and `channel-nack` return `not-supported` (delivery is at-most-once)

**Use Cases**: Task queues, event streaming, pub/sub patterns

At the SDK layer, most application-facing channel consumers should be modeled as **event actors**:

- directed delivery: `send` to an `event_actor`
- fan-out delivery: publish with process-group broadcast to a set of `event_actor` instances
- framework queues and topics remain host/service capabilities rather than a second actor model in the SDK

#### 5b. **Background tasks and outbox** (`host-tasks.wit`, `outbox.wit`; `actor-world`)
`host-tasks` lets a guest submit, read and cancel background tasks in its own scope; `outbox-dispatch` returns `queued` for messages it stored in the node outbox. See [SDK reference](sdk.md) and [Detailed design](detailed-design.md#background-tasks).

#### 6. **Durability** (`durability.wit`, native world; `actor-world` guests use `host-durability.wit`)
For `actor-world` guests (Go, Python, TypeScript, Rust SDKs) see [Durability: guest event log and side effects](durability.md#guest-event-log-and-side-effects-host-durability). The native-world interface below:
State persistence and recovery:
- `persist(ctx: context, event-type: string, payload: payload) -> result<u64, actor-error>`
- `persist-batch(ctx: context, events: list<tuple<string, payload>>)`
- `checkpoint(ctx: context) -> result<u64, actor-error>`
- `get-sequence`, `get-checkpoint-sequence`, `is-replaying`, `cache-side-effect(ctx, key, result-value)`, `compact(ctx, up-to-sequence)`
- `read-journal(ctx, from-sequence: u64, to-sequence: u64, limit: u32) -> result<list<journal-entry>, actor-error>`

**Use Cases**: Fault tolerance, state recovery, event sourcing

#### 7. **Locks** (`locks.wit`)
Distributed locking:
- `acquire(ctx: context, lock-key: string, holder-id: string, lease-duration-ms: duration-ms) -> result<lock, actor-error>`
- `try-acquire(ctx, lock-key, holder-id, lease-duration-ms) -> result<option<lock>, actor-error>`
- `renew(ctx, lock-key, holder-id, version, lease-duration-ms) -> result<lock, actor-error>`
- `release(ctx, lock-key, holder-id, version, delete-lock: bool)`
- `get-lock(ctx, lock-key) -> result<option<lock>, actor-error>`

**Use Cases**: Mutual exclusion, distributed coordination

#### 8. **Process Groups** (`process-groups.wit`)
Actor group management:
- `create-group(ctx: context, group-name: string, namespace: string)`, `delete-group(ctx, group-name)`
- `join-group(ctx: context, group-name: string, namespace: string, topics: list<string>)`
- `leave-group(ctx: context, group-name: string)`
- `get-members(ctx, group-name)` and `get-local-members(ctx, group-name)` `-> result<list<actor-id>, actor-error>`, `list-groups(ctx)`
- `publish-to-group(ctx: context, group-name: string, topic: option<string>, message: payload) -> result<list<actor-id>, actor-error>`

**Use Cases**: Actor clustering, group messaging, sharding

#### 9. **Registry** (`registry.wit`)
Unified registration and discovery of actors, tuple spaces, services and other objects. Every function takes and returns a protobuf-encoded `plexspaces.object_registry.v1` message as `payload` (`list<u8>`), not JSON and not individual parameters, and takes no `context` argument:
- `register(request: payload) -> result<_, actor-error>` (`RegisterRequest` carrying an `ObjectRegistration`)
- `unregister(request: payload) -> result<_, actor-error>` (`UnregisterRequest`)
- `lookup(request: payload) -> result<payload, actor-error>` (`LookupRequest`; returns a `LookupResponse`, or an empty payload when not found)
- `lookup-by-alias(alias: string) -> result<payload, actor-error>`
- `discover(request: payload) -> result<payload, actor-error>` (`DiscoverRequest`; returns a paged `DiscoverResponse`)
- `heartbeat(request: payload) -> result<_, actor-error>` (`HeartbeatRequest`)

The host always uses the actor's deployed tenant and namespace; a namespace named in a request is ignored. `discover` pages results (`page_size` default 100, clamped to 1000; follow `next_page_token` while `has_more`), and `total_count` is the number of registrations in the page. The SDKs (`host.registry` in Python, `Registry` in Go and TypeScript) encode and decode these messages; see the [SDK guide](sdk.md) and `wit/plexspaces-actor/registry.wit` for the full field list.

**Use Cases**: Service discovery, node registration, health checking

#### 10. **Workflow** (`workflow.wit`)
Durable orchestration:
- `start-workflow(ctx: context, workflow-type: string, workflow-id: option<string>, input: payload, options: workflow-options) -> result<string, actor-error>`
- `signal-workflow(ctx, workflow-id, signal-name, payload)`
- `query-workflow(ctx, workflow-id, query-type) -> result<payload, actor-error>`
- `await-workflow(ctx, workflow-id, timeout-ms) -> result<payload, actor-error>`
- `schedule-activity(ctx, activity-type, input, options: activity-options) -> result<payload, actor-error>`
- `sleep(duration-ms)`, `get-workflow-context()`

**Use Cases**: Long-running workflows, orchestration, state machines

### Context Parameter

All WIT host functions require a `context` parameter as the first argument:

```wit
record context {
    /// Ignored by the host: the actor's deploy-time tenant is always used
    tenant-id: string,
    /// Ignored by the host: the actor's deploy-time namespace is always used
    namespace: string,
}
```

**Usage**:
- The host **ignores** `tenant-id` and `namespace` for key-value, blob, lock, process-group, registry, channel and durability calls: every call runs in the tenant and namespace the actor was deployed under, so a guest cannot read or write another tenant's data by naming it. The fields remain in the WIT contract for compatibility and may be left empty.
- The tenant and namespace are the application's, derived by the host (tenant from the deployment, namespace from the deployed application): registry requests that name another namespace are answered as if they named the deployed one, and a registration naming another namespace is refused. Locks, key-value entries and blobs are scoped to the application's namespace and shared by all actors of the application, not private to the calling actor; prefix keys to separate actors.
- Messages always carry the calling actor's own id as the sender; a sender id supplied by the guest is overwritten.
- A guest may message and spawn only in the application's own namespace and the extra namespaces its `allowed_namespaces` lists (see [WASM deployment](wasm-deployment.md#app-configtoml-keys)); links and monitors stay in the own namespace. A refused send, spawn or process-group call reaches the guest as the fixed message `namespace is not allowed for this caller`, the same for an existing and a missing target.
- `host-http.http-fetch` only reaches the service links the application declared in `required_service_links` (see [WASM deployment](wasm-deployment.md)).

## Core Functionality Patterns

### 1. Basic Actor (Message Handling)

**Pattern**: Fire-and-forget message processing

**Python Example**:
```python
# calculator_actor.py
from plexspaces import event_actor, state, handler


@event_actor
class Calculator:
    """Event actor: handlers process messages asynchronously (cast)."""

    last_result: float = state(default=0)

    @handler("calculate")
    def calculate(self, a: float = 0, b: float = 0) -> dict:
        self.last_result = a + b
        return {"result": self.last_result}
```

**TypeScript Example (with SDK)**:
```typescript
// calculator_actor.ts
import { PlexSpacesActor } from "@plexspaces/sdk";

interface CalculatorState {
  lastResult: number;
}

export class CalculatorActor extends PlexSpacesActor<CalculatorState> {
  getDefaultState(): CalculatorState {
    return { lastResult: 0 };
  }

  onCalculate(payload: Record<string, unknown>) {
    const a = Number(payload.a ?? 0);
    const b = Number(payload.b ?? 0);
    const result = a + b;
    this.state.lastResult = result;
    return { result };
  }
}

const instance = new CalculatorActor();
export const actor = {
  init: (c: string) => instance.init(c),
  handle: (from: string, msg: string, payload: string) => instance.handle(from, msg, payload),
  getState: () => instance.getState(),
  setState: (s: string) => instance.setState(s),
};
```

**Note**: The SDK handles WIT interface details, iterative JSON serialization, and all boilerplate. Client code only needs to extend `PlexSpacesActor` and implement handlers.

**See**: `examples/python/apps/calculator/calculator_actor.py`

### 2. GenServer (Request-Reply Pattern)

**Pattern**: Synchronous request-reply with return value

**Python Example**:
```python
# calculator_actor.py - GenServer behavior
from plexspaces import gen_server_actor, state, handler


@gen_server_actor
class Calculator:
    """Request-reply actor: every `call` handler returns a value."""

    last_result: float = state(default=0)

    @handler("add")  # GenServer handlers default to call (request-reply)
    def add(self, operands: list = None) -> dict:
        result = sum(operands or [])
        self.last_result = result
        return {"result": result, "operation": "add"}

    @handler("multiply")
    def multiply(self, operands: list = None) -> dict:
        result = 1
        for op in operands or []:
            result *= op
        self.last_result = result
        return {"result": result, "operation": "multiply"}
```

**Key Difference**: a `call` handler (`@handler("op")` on a GenServer, or `@handler("op", "call")`) returns a value to the caller (`host.ask`), while a `cast` handler (`@handler("op", "cast")`, or any handler of an `@event_actor`) is fire-and-forget (`host.send`).

**See**: `examples/python/apps/calculator/calculator_actor.py`

### 3. Durable Actor (State Persistence)

**Pattern**: State persistence with journaling and recovery

**Python Example**:
```python
# durable_calculator_actor.py
from plexspaces import actor, state, handler, init_handler


@actor(facets=["durability"])
class DurableCalculator:
    """Fields declared with state() are saved and restored by the runtime."""

    last_operation: str = state(default=None)
    last_result: float = state(default=0.0)
    operation_count: int = state(default=0)
    history: list = state(default_factory=list)

    @init_handler
    def on_init(self, config: dict):
        """Runs when the actor starts, with the saved state under config["state"] on recovery."""
        saved = config.get("state") or {}
        self.operation_count = saved.get("operation_count", 0)

    @handler("add")
    def add(self, operands: list = None) -> dict:
        result = sum(operands or [])
        self.last_operation = "add"
        self.last_result = result
        self.operation_count += 1
        self.history.append({"operation": "add", "result": result})
        return {"result": result, "durable": True}
```

**Features**:
- `state()` fields are the persisted state; the SDK serializes them for checkpointing (`get_state` / `set_state` are generated)
- `facets=["durability"]` declares that the actor expects durability; enable it with `durability_enabled` in the WASM config of the deployment (`WasmConfig.durability_enabled`)
- The explicit event-log API for guests is in [Durability](durability.md) and the [SDK guide](sdk.md)

**See**: `examples/python/apps/bank_account/account_actor.py` (durable actor using the Python SDK `@actor(facets=["durability"])`)

### 4. TupleSpace Coordination

**Pattern**: Distributed coordination via associative memory

**Python Example**:
```python
# tuplespace_calculator_actor.py
from plexspaces import actor, handler, host


@actor
class TupleSpaceCalculator:
    @handler("add")
    def add(self, operands: list = None) -> dict:
        result = sum(operands or [])

        # Write the result as a tuple (a list of JSON values)
        host.ts.write(["calculator_result", "add", result])

        # Read the results of other actors; None is a wildcard
        others = host.ts.read_all(["calculator_result", None, None])

        return {"result": result, "results_seen": len(others)}
```

**Use Cases**: Result sharing, distributed coordination, pattern matching

**See**: `examples/python/apps/migrating_merlin/sweep_actor.py` (tuple space work queue via `host.ts.write` and `host.ts.take`)

### 5. Workflow Orchestration

**Pattern**: Long-running durable workflows with activities

**Python Example**:
```python
# workflow_actor.py
from plexspaces import workflow_actor, state, run_handler, signal_handler, query_handler, host


@workflow_actor
class Pipeline:
    """Durable orchestration: steps call other actors with host.ask."""

    status: str = state(default="idle")
    result: dict = state(default_factory=dict)

    @run_handler
    def run(self, payload: dict = None) -> dict:
        payload = payload or {}
        self.status = "running"
        step1 = host.ask(payload["worker1"], "step1", payload.get("input"), timeout_ms=60000)
        self.result = host.ask(payload["worker2"], "step2", step1, timeout_ms=60000)
        self.status = "done"
        return {"status": self.status, "result": self.result}

    @signal_handler("cancel")
    def cancel(self) -> None:
        self.status = "cancelled"

    @query_handler("status")
    def get_status(self) -> dict:
        return {"status": self.status}
```

The Python SDK has no `host` wrapper for the `workflow.wit` start, signal, query and activity functions; a `@workflow_actor` expresses the same shape with the run, signal and query handlers above.

**Use Cases**: Multi-step processes, long-running tasks, state machines

**See**: `examples/rust/apps/genomics_pipeline/` for complete workflow example

### 6. Service Pattern (Key-Value, Blob, Channels)

**Pattern**: Using framework services via WIT host functions

**Python Example - Key-Value Store**:
```python
# service_actor.py
from plexspaces import actor, handler, host


@actor
class KeyValueActor:
    @handler("store")
    def store(self, key: str = "", value: dict = None) -> dict:
        host.kv_put_json(key, value)
        return {"status": "stored"}

    @handler("retrieve")
    def retrieve(self, key: str = "") -> dict:
        return {"key": key, "value": host.kv_get_json(key)}
```

**Python Example - Blob Storage**:
```python
from plexspaces import actor, handler, host


@actor
class BlobActor:
    """Use Blob storage for large objects"""

    @handler("upload")
    def upload(self, blob_id: str = "", data: str = "") -> dict:
        host.blob.upload(blob_id, data.encode(), "application/octet-stream")
        return {"blob_id": blob_id}

    @handler("download")
    def download(self, blob_id: str = "") -> dict:
        return {"blob_id": blob_id, "size": len(host.blob.download(blob_id))}
```

**Python Example - Channels (Queues)**:
```python
from plexspaces import actor, handler, host

CTX = {"tenant-id": "", "namespace": ""}  # ignored by the host: the deployed tenant and namespace apply


@actor
class QueueActor:
    """Use Channels for task queues"""

    @handler("enqueue")
    def enqueue(self, queue: str = "", message: dict = None) -> dict:
        host.channel.send(CTX, queue, "task", message)
        return {"status": "enqueued"}

    @handler("dequeue")
    def dequeue(self, queue: str = "") -> dict:
        message, ok, _err = host.channel.receive(CTX, queue, timeout_ms=5000)
        if ok:
            host.channel.ack(CTX, queue, message["id"])
        return {"queue": queue, "message": message if ok else None}
```

**See**: [Examples](../examples/README.md) for service examples across Python, Go, TypeScript, and Rust

## Language-Specific Guides

### Python

**Compiler**: `componentize-py`  
**WASM Size**: 30-40MB (includes Python runtime)  
**Best For**: ML, data processing, rapid prototyping

#### Setup

```bash
pip install componentize-py
```

#### Complete Example: Calculator Actor with GenServer

```python
# calculator_actor.py (abridged; see examples/python/apps/calculator/calculator_actor.py)
from plexspaces import actor, state, handler

@actor
class Calculator:
    last_result: float = state(default=None)

    @handler("add")
    def add(self, operands: list = None) -> dict:
        self.last_result = sum(operands or [])
        return {"result": self.last_result, "operation": "add"}
```

#### Building

```bash
plexspaces-py build calculator_actor.py -o calculator_actor.wasm \
    --wit-dir ../../../wit/plexspaces-actor
```

**See**: 
- `examples/python/apps/calculator/calculator_actor.py` - GenServer example
- `examples/python/apps/bank_account/account_actor.py` - Durable actor
- `examples/python/apps/migrating_merlin/sweep_actor.py` - TupleSpace coordination

### TypeScript/JavaScript

**Compiler**: `jco componentize`  
**WASM Size**: 500KB-2MB  
**Best For**: Web integration, rapid development

#### Setup

```bash
npm install --save-dev @bytecodealliance/jco esbuild
```

#### Example Actor

See the `CalculatorActor` example under [Basic Actor](#1-basic-actor-message-handling): extend `PlexSpacesActor`, implement `getDefaultState()` and `on<Op>(payload)` handlers.

#### Building

```bash
# Install dependencies (includes @plexspaces/sdk)
npm install

# Compile TypeScript to JavaScript
tsc -p .

# Bundle actor + SDK into one ESM file
node build-bundle.mjs  # Uses esbuild

# Build WASM component with jco (not Javy)
jco componentize actor_bundle.mjs --wit wit/plexspaces-actor -n actor-world -o actor.wasm --disable all
```

**SDK Simplification**: 
- WIT TypeScript types are automatically generated by the SDK during build (`npm run build` in SDK)
- Client code doesn't need to run `jco types` or import generated files
- SDK uses iterative JSON serialization to avoid WASM recursion issues
- Just extend `PlexSpacesActor` and implement handlers - SDK handles all WIT details

**See**: [examples/typescript/apps/bank_account](../examples/typescript/apps/bank_account/README.md) for a complete TypeScript example (SDK + jco, E2E)

### Rust

**Compiler**: `cargo` (wasm32-wasip1 target), then `wasm-tools` to build the component  
**WASM Size**: 100KB-1MB  
**Best For**: Production, performance-critical

#### Setup

```bash
rustup target add wasm32-wasip1
cargo install wasm-tools
```

#### Example Actor

```rust
use plexspaces_sdk::{gen_server_actor, plexspaces_handlers};

#[gen_server_actor(wasm)]
#[derive(Default)]
struct CounterActor;

#[plexspaces_handlers(wasm)]
impl CounterActor {
    // WASM-mode handlers are byte-oriented: (&mut self, from_actor, payload) -> bytes.
    #[handler("get")]
    fn get(&mut self, _from_actor: &str, _payload: &[u8]) -> Result<Vec<u8>, String> {
        Ok(br#"{"value":0}"#.to_vec())
    }
}
```

`#[plexspaces_handlers(wasm)]` implements `plexspaces_sdk::simple_actor::ActorWorldHandlers` (`init`, `handle_operation`) for the struct. The guest itself implements the `Guest` trait that `wit_bindgen::generate!` produces for `actor-world` (`init`, `handle`, `get_state`, `set_state`), calls `handle_operation`, and ends with `export!`. Because the host re-instantiates the guest after each call, keep mutable state in a `static`, as `examples/rust/apps/calculator/src/lib.rs` does. See the [Rust SDK](sdk.md#rust-sdk).

#### Building

```bash
cargo build --release --target wasm32-wasip1
wasm-tools component embed wit/plexspaces-actor -w actor-world \
    target/wasm32-wasip1/release/counter_wasm.wasm -o counter_embedded.wasm
wasm-tools component new counter_embedded.wasm \
    --adapt wasi_snapshot_preview1=<wasi_snapshot_preview1.reactor.wasm> -o counter.wasm
```

The adapter is the `wasi_snapshot_preview1.reactor.wasm` file shipped with `@bytecodealliance/jco` (`lib/`). `examples/rust/apps/calculator/build.sh` runs these steps.

**See**: `examples/rust/apps/calculator/` and `examples/rust/apps/nbody/` for Rust WASM; [WASM Deployment](wasm-deployment.md) for deploy steps

### Go

**Compiler**: `tinygo`
**WASM Size**: 2-5MB
**Best For**: Good balance, fast iteration
**SDK**: `sdks/go/plexspaces` (interface-based: implement `Actor`, embed `BaseActor`)

#### Setup

```bash
# Install TinyGo
# macOS: brew install tinygo
# Linux: See https://tinygo.org/getting-started/install/
```

#### Example Actor

```go
package main

import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

// Counter implements a simple counter actor.
type Counter struct {
    plexspaces.BaseActor
    Value int `json:"value"`
}

var host = plexspaces.NewHost()

func (c *Counter) Init(configJSON string) string {
    host.Info("Counter initialized")
    return ""
}

func (c *Counter) Handle(from, msgType, payloadJSON string) string {
    switch msgType {
    case "increment":
        c.Value++
        // Use SafeMarshal — NOT json.Marshal (see TinyGo Safety section below)
        return plexspaces.SafeMarshal(map[string]any{"value": c.Value})
    case "get":
        return plexspaces.SafeMarshal(map[string]any{"value": c.Value})
    default:
        return `{"error":"unknown operation"}`
    }
}

func main() {
    counter := &Counter{}
    counter.SetSelf(counter) // enables automatic JSON state serialization
    plexspaces.Register(counter)
    select {} // keep alive for WASM runtime
}
```

#### Multi-Actor Module

```go
func main() {
    router := plexspaces.NewActorRouter()
    router.Route("counter", func() plexspaces.Actor {
        a := &Counter{}
        a.SetSelf(a)
        return a
    })
    plexspaces.Register(router)
    select {}
}
```

#### Host Functions

```go
host := plexspaces.NewHost()
host.Send("other-actor", "ping", map[string]any{"data": "hello"})
resp, err := host.Ask("other-actor", "get_balance", nil, 5000)
host.PG().Join("workers")
host.KV().Put("key", "value")
```

#### Building

```bash
tinygo build -target=wasi -o counter_core.wasm .
wasm-tools component embed wit/plexspaces-actor -w actor-world counter_core.wasm -o counter_embedded.wasm
wasm-tools component new counter_embedded.wasm \
    --adapt wasi_snapshot_preview1=<wasi_snapshot_preview1.reactor.wasm> -o counter.wasm
```

`examples/go/apps/chat_room/build.sh` runs these steps.

**See**: `examples/go/apps/migrating_erlang_otp/` for a complete Go WASM example (rate limiter)

#### ⚠️ TinyGo WASM: JSON and fmt Safety Rules

TinyGo compiles Go to WebAssembly using LLVM. Certain standard library imports corrupt
the WASM function table at link time, causing `call_indirect` traps at runtime — even if
the offending code is never called.

**FORBIDDEN in TinyGo WASM actors:**

| Pattern | Why it breaks |
|---------|--------------|
| `encoding/json.Marshal(...)` | Links `fmtsort` into the function table, shifting indices used by actor interface dispatch |
| `encoding/json.Unmarshal(...)` | Adds ~60 `encoding/json.state*` function pointers to the element table, shifting all actor dispatch indices |
| `fmt.Sprintf(...)`, `fmt.Errorf(...)`, `fmt.Sscanf(...)` | Interface dispatch via `%v`/`%d`/`%w` verbs triggers `call_indirect` with wrong table entry |
| `map[string]any{"k": intValue}` passed to `json.Marshal` | Same as `json.Marshal` — triggers `fmtsort` linkage |

**SAFE alternatives:**

```go
// ❌ WRONG — corrupts function table (Marshal links fmtsort)
data, _ := json.Marshal(map[string]any{"value": c.Value})
return string(data)

// ✅ CORRECT — use SafeMarshal (type-switch, no fmtsort)
return plexspaces.SafeMarshal(map[string]any{"value": c.Value})

// ✅ CORRECT — raw string building (zero allocations)
return `{"value":` + strconv.Itoa(c.Value) + `}`

// ❌ WRONG — Unmarshal adds 60+ element table entries
var req struct{ Targets []string `json:"targets"` }
json.Unmarshal([]byte(payloadJSON), &req)

// ✅ CORRECT — use WasmJSON* helpers instead of Unmarshal
actorID := plexspaces.WasmJSONExtractStr(configJSON, "actor_id")
batchSize := plexspaces.WasmJSONExtractInt(payloadJSON, "batch_size")
// For string arrays: WasmJSONFindArray + WasmJSONSplitArray
arrJSON := plexspaces.WasmJSONFindArray(payloadJSON, "targets") // "[...]" with brackets
inner := arrJSON[1 : len(arrJSON)-1]                           // strip brackets
items := plexspaces.WasmJSONSplitArray(inner)                  // top-level comma split

// ✅ CORRECT — use strconv instead of fmt.Sprintf
key := prefix + "seq:" + strconv.FormatInt(seq, 10)  // not fmt.Sprintf("%sseq:%d", prefix, seq)
```

**`list<string>` WIT parameters**: Go cannot pass `[]string` directly to a WIT `list<string>` import using
`//go:wasmimport`. The SDK builds the canonical ABI memory layout (array of `(ptr, len)` pairs) automatically
when you call `host.Outbox().Dispatch()` or `host.Outbox().DispatchWithTargets()` — do NOT pass a JSON string.

**State persistence**: a TinyGo WASM actor keeps one instance for its life, so its fields live in
guest memory between messages. `WASMStateful` snapshots them for checkpoints, durable recovery
and migration (the runtime calls these hooks for those, no longer around every message); an actor
that traps is restarted from `init` plus its durable journal:

```go
type WASMStateful interface {
    MarshalStateWASM() string           // checkpoint: return the fields as JSON
    UnmarshalStateWASM(string) bool     // restore fields from a checkpoint
}
```

**Generated snapshot code (recommended).** Do not hand-write `MarshalStateWASM`/`UnmarshalStateWASM`
for every actor: an actor that embeds `plexspaces.BaseActor` and defines neither loses all of its
fields after the first message. `sdks/go/cmd/plexspaces-statefile` writes both from the struct. Run it
in the actor package before `tinygo build` (every Go example's `build.sh` does):

```bash
go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile   # writes plexspaces_state_wasm.go
```

It saves every exported field by its `json` tag (`json:"-"` leaves one out; unexported fields are not
saved). Supported field types: `string`, `bool`, integer and float types, named types over those, slices,
fixed-length arrays, `map[string]T`, pointers, structs declared in the package (also recursive ones),
`any`, `time.Time` and `time.Duration`. Anything else (a channel, a func, `sync.Mutex`, a map with
non-string keys) stops generation and names `Type.Field`; tag that field `json:"-"` or write the
snapshot yourself. A type that defines `MarshalStateWASM` or `GetState` is left alone. A value held in an
`any` field comes back as `int64`/`float64`/`string`/`bool`/`[]any`/`map[string]any`. The generated code
reads state with `plexspaces.StateDecode` and the `State*` helpers (`state_decode.go`), which are plain Go
and tested natively.

**Shard replies.** `host.ScatterGather` returns one map per shard; the shard actor's reply is a JSON
string inside it. `plexspaces.ShardResponseBody(entry)` returns that reply as a map (and passes an entry
that already holds an object through). Do not read `entry["payload"]` as a map yourself.

**`plexspaces.SafeMarshal`** handles these types safely: `bool`, `int`, `int32`, `int64`,
`uint`, `uint32`, `uint64`, `float32`, `float64`, `string`, `map[string]any`, `map[string]string`,
`[]any`, `[]map[string]any`, `[]string`, `[]int`, `[]int64`, `[]float64`, `[][]int64`, `[][]float64`.
Unknown types emit `null`.

**Read-side helpers** (`WasmJSONFindObject`, `WasmJSONExtractStr`, `WasmJSONExtractInt`,
`WasmJSONFindArray`) parse JSON via byte-level scanning — no reflection, no allocations.

## Deployment

### HTTP Multipart Upload (Recommended)

For large WASM files (>5MB), use HTTP multipart upload:

```bash
zip -j /tmp/calculator-app.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

### CLI Tool

For small WASM files (<5MB), use the CLI:

```bash
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id calculator-app \
  --version 1.0.0 \
  --wasm calculator_actor.wasm
```

**Note**: CLI automatically uses HTTP for files >5MB.

See [WASM Deployment Guide](wasm-deployment.md) for complete deployment instructions.

## Multi-Tenancy

Every host call runs in the tenant and namespace the application was deployed under (see [Context Parameter](#context-parameter)); the `context` argument of the WIT functions is ignored by the host:

```python
# Python example: the fields may be left empty
ctx = {"tenant-id": "", "namespace": ""}

# host.keyvalue_put(ctx, "key", "value")
# host.tuplespace_write(ctx, tuple_data)
```

**Best Practices**:
- Leave `tenant-id` and `namespace` empty; naming another tenant or namespace has no effect
- To reach other namespaces of the same tenant, declare `allowed_namespaces` in `app-config.toml`
- Test tenant isolation by deploying under two tenants

## Examples

### Complete Examples

1. **Python Calculator** (`examples/python/apps/calculator/`)
   - Python actors with durability and tuplespace
   - Demonstrates state persistence and coordination

2. **TypeScript Bank Account** (`examples/typescript/apps/bank_account/`)
   - TypeScript SDK + jco componentize (actor-world WIT)
   - Full E2E: node, build, deploy, HTTP ops
   - **SDK Simplification**: WIT types auto-generated, iterative serializer, simple API

3. **Registry** (`examples/python/apps/registry/`)
   - Python actor exposing the object registry operations (register, unregister, lookup, discover)

4. **Parameter sweep (migrating_merlin)** (`examples/python/apps/migrating_merlin/`, and Go, TypeScript, Rust under `examples/{lang}/apps/migrating_merlin/`)
   - Elastic pool (checkout/checkin) + tuple space work queue; fallback to process group
   - Same API and flow in Python, Go, TypeScript, and Rust; see [Examples](../examples/README.md) and each README

### Quick Start

```bash
# 1. Build Python actor
cd examples/python/apps/calculator
./build.sh

# 2. Start node (from the repository root)
cargo run --release --bin plexspaces -- start \
  --node-id test-node \
  --listen-addr 0.0.0.0:8091

# 3. Deploy and exercise the actor (test.sh takes the HTTP port as its
#    first argument and defaults to 8091)
./test.sh
```

## Best Practices

### 1. Language Selection

- **Python**: Use for ML, data processing, rapid prototyping
- **TypeScript**: Use for web integration, rapid development
- **Rust**: Use for production, performance-critical applications
- **Go**: Use for good balance, fast iteration

### 2. WASM Size Optimization

- Use `wasm-opt` to reduce size:
  ```bash
  wasm-opt -Oz --strip-debug actor.wasm -o actor_opt.wasm
  ```
- Consider Rust/Go for smaller files
- Python WASM files are large (30-40MB) but acceptable for ML workloads

### 3. Error Handling

Always handle errors from WIT host functions:

```python
# Python example
try:
    result = host.tuplespace_read(ctx, pattern)
    if result is None:
        # Handle not found
        pass
except Exception as e:
    # Handle error
    pass
```

### 4. State Management

- Use `snapshot_state()` for checkpointing
- Use `init(initial_state)` for state recovery
- Use key-value store for persistent state
- Use durability host functions for fault tolerance

### 5. Testing

- Test locally before deployment
- Use integration tests with real WASM modules
- Verify WIT interface compatibility
- Test multi-tenant isolation

## Troubleshooting

### Build Issues

**Python (`componentize-py` not found)**:
```bash
pip install componentize-py
```

**TypeScript (`jco` not found)**:
```bash
npm install --save-dev @bytecodealliance/jco
```

**Rust (target not installed)**:
```bash
rustup target add wasm32-wasip1
```

**Rust (`wasm-tools` not found)**:
```bash
cargo install wasm-tools
```

**Go (`tinygo` not found)**:
```bash
# macOS
brew install tinygo
# Linux: See https://tinygo.org/getting-started/install/
```

### Runtime Issues

**"WASM module not found"**:
- Verify WASM file exists and is valid
- Check deployment logs for errors
- Ensure WIT interface matches

**"Host function not available"**:
- Verify WIT interface is imported correctly
- Check that host functions are registered in runtime
- Ensure context parameter is provided

**"Multi-tenant isolation error"**:
- Verify context parameter is provided
- Check tenant/namespace values
- Ensure operations are scoped correctly

## References

- [WASM Deployment Guide](wasm-deployment.md) - Complete deployment instructions
- [WIT Specification](https://github.com/WebAssembly/component-model/blob/main/design/mvp/WIT.md) - WebAssembly Interface Types
- [componentize-py](https://github.com/bytecodealliance/componentize-py) - Python to WASM compiler
- [jco](https://bytecodealliance.github.io/jco/) - JavaScript/TypeScript to WASM component compiler
- [TinyGo](https://tinygo.org/) - Go to WASM compiler
- [wasmtime](https://docs.wasmtime.dev/) - WASM runtime documentation
