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

At build time, **WIT** defines the WASM boundary (JSON payloads to host functions). Separately, **Protocol Buffers** under `proto/` define the framework’s RPC and shared data contracts. **`make proto`** generates Rust server/client code **and** optional typed models for Python, TypeScript, and Go under `sdks/` (see [SDK guide — Proto generation](sdk.md)). That keeps workflow and common types aligned across languages for tooling and non-WASM clients; WASM actors still speak JSON at the WIT layer unless you map to generated types in your own code.

## Supported Languages

| Language | Compiler | WASM Size | Runtime Performance | Best For |
|----------|----------|-----------|---------------------|----------|
| **Python** | `componentize-py` | 30-40MB | Moderate | ML, data processing, rapid prototyping |
| **TypeScript/JavaScript** | `jco componentize` | 500KB-2MB | Good | Web integration, rapid development (actor-world WIT) |
| **Rust** | `cargo` (wasm32-wasip2) | 100KB-1MB | Excellent | Production, performance-critical |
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
- `send_message(to: actor-id, msg-type: string, payload: bytes)`
- `ask_message(to: actor-id, msg-type: string, payload: bytes, timeout: duration-ms) -> result`
- `spawn_actor(behavior: string, options: spawn-options) -> actor-id`

**Use Cases**: Request-reply patterns, actor spawning, message routing

**Multi-node leader-worker**: For one logical run with work split across nodes, the first node is the leader. All SDKs (Rust, Python, TypeScript, Go) provide the same leader-worker API: **list worker node IDs** and **spawn actor on node** (for non-virtual workers). Virtual actors are created lazily on first message—no ensure step. See [SDK - Leader-worker](sdk.md#leader-worker-multi-node-one-run).

#### 2. **TupleSpace** (`tuplespace.wit`)
Linda-style distributed coordination:
- `write(ctx: context, tuple: tuple-data)`
- `read(ctx: context, pattern: pattern) -> option<tuple-data>`
- `take(ctx: context, pattern: pattern) -> option<tuple-data>`
- `read_all(ctx: context, pattern: pattern) -> list<tuple-data>`
- `count(ctx: context, pattern: pattern) -> u32`

**Use Cases**: Distributed coordination, result sharing, pattern matching

#### 3. **Key-Value Store** (`keyvalue.wit`)
Distributed key-value storage:
- `get(ctx: context, key: string) -> option<bytes>`
- `put(ctx: context, key: string, value: bytes)`
- `put_with_ttl(ctx: context, key: string, value: bytes, ttl: duration-ms)`
- `delete(ctx: context, key: string)`
- `exists(ctx: context, key: string) -> bool`
- `list_keys(ctx: context, prefix: string) -> list<string>`
- `compare_and_swap(ctx: context, key: string, expected: bytes, new: bytes) -> bool`
- `increment(ctx: context, key: string, delta: s64) -> s64`

**Use Cases**: State storage, caching, distributed counters

#### 4. **Blob Storage** (`blob.wit`)
Large object storage:
- `upload(ctx: context, blob_id: string, data: bytes, metadata: blob-metadata) -> string`
- `download(ctx: context, blob_id: string) -> bytes`
- `delete(ctx: context, blob_id: string)`
- `exists(ctx: context, blob_id: string) -> bool`
- `metadata(ctx: context, blob_id: string) -> option<blob-metadata>`
- `list_blobs(ctx: context, prefix: string) -> list<string>`
- `copy(ctx: context, source_id: string, dest_id: string) -> string`

**Use Cases**: File storage, media files, large data objects

#### 5. **Channels** (`channels.wit`)
Queues and pub/sub:
- `send_to_queue(ctx: context, queue: string, message: bytes)`
- `receive_from_queue(ctx: context, queue: string, timeout: duration-ms) -> option<bytes>`
- `publish_to_topic(ctx: context, topic: string, message: bytes)`
- `subscribe_to_topic(ctx: context, topic: string)`
- `create_queue(ctx: context, queue: string)`
- `queue_depth(ctx: context, queue: string) -> u32`

**Use Cases**: Task queues, event streaming, pub/sub patterns

At the SDK layer, most application-facing channel consumers should be modeled as **event actors**:

- directed delivery: `send` to an `event_actor`
- fan-out delivery: publish with process-group broadcast to a set of `event_actor` instances
- framework queues and topics remain host/service capabilities rather than a second actor model in the SDK

#### 6. **Durability** (`durability.wit`)
State persistence and recovery:
- `persist(ctx: context, key: string, value: bytes)`
- `persist_batch(ctx: context, entries: list<tuple<string, bytes>>)`
- `checkpoint(ctx: context)`
- `get_sequence(ctx: context) -> u64`
- `is_replaying(ctx: context) -> bool`
- `read_journal(ctx: context, from: u64, to: u64) -> list<bytes>`

**Use Cases**: Fault tolerance, state recovery, event sourcing

#### 7. **Locks** (`locks.wit`)
Distributed locking:
- `acquire(ctx: context, lock_id: string, timeout: duration-ms) -> bool`
- `release(ctx: context, lock_id: string)`
- `renew(ctx: context, lock_id: string, duration: duration-ms)`
- `try_acquire(ctx: context, lock_id: string) -> bool`

**Use Cases**: Mutual exclusion, distributed coordination

#### 8. **Process Groups** (`process-groups.wit`)
Actor group management:
- `create_group(ctx: context, group_name: string)`
- `join_group(ctx: context, group_name: string)`
- `leave_group(ctx: context, group_name: string)`
- `get_members(ctx: context, group_name: string) -> list<actor-id>`
- `publish_to_group(ctx: context, group_name: string, message: bytes)`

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
- `start_workflow(ctx: context, workflow_id: string, input: bytes)`
- `signal_workflow(ctx: context, workflow_id: string, signal: string, data: bytes)`
- `query_workflow(ctx: context, workflow_id: string) -> bytes`
- `await_workflow(ctx: context, workflow_id: string, timeout: duration-ms) -> bytes`
- `schedule_activity(ctx: context, activity: string, input: bytes) -> bytes`
- `sleep(ctx: context, duration: duration-ms)`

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
- `host-http.http-fetch` only reaches the service links the application declared in `required_service_links` (see [WASM deployment](wasm-deployment.md)).

## Core Functionality Patterns

### 1. Basic Actor (Message Handling)

**Pattern**: Fire-and-forget message processing

**Python Example**:
```python
# calculator_actor.py
def handle_message(from_actor: str, message_type: str, payload: bytes) -> bytes:
    """Basic actor - handles messages asynchronously"""
    import json
    
    if message_type == "calculate":
        request = json.loads(payload.decode('utf-8'))
        result = request.get('a', 0) + request.get('b', 0)
        return json.dumps({'result': result}).encode('utf-8')
    
    return b'{"error": "unknown message type"}'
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
def handle_request(from_actor: str, message_type: str, payload: bytes) -> bytes:
    """
    GenServer behavior - request-reply pattern.
    MUST return a response (unlike handle_message which is fire-and-forget).
    """
    import json
    
    request = json.loads(payload.decode('utf-8'))
    operation = request.get('operation', '')
    operands = request.get('operands', [])
    
    # Perform calculation
    if operation == 'add':
        result = sum(operands)
    elif operation == 'multiply':
        result = 1
        for op in operands:
            result *= op
    else:
        return json.dumps({'error': f'Unknown operation: {operation}'}).encode('utf-8')
    
    # Return result (required for GenServer)
    return json.dumps({'result': result, 'operation': operation}).encode('utf-8')
```

**Key Difference**: `handle_request()` returns a value (GenServer), while `handle_message()` is fire-and-forget (Actor).

**See**: `examples/python/apps/calculator/calculator_actor.py`

### 3. Durable Actor (State Persistence)

**Pattern**: State persistence with journaling and recovery

**Python Example**:
```python
# durable_calculator_actor.py
_calculator_state = {
    'last_operation': None,
    'last_result': 0.0,
    'operation_count': 0,
    'history': []
}

def init(initial_state: bytes) -> tuple[None, str | None]:
    """Initialize actor with persisted state (called on recovery)"""
    global _calculator_state
    if initial_state:
        import json
        _calculator_state = json.loads(initial_state.decode('utf-8'))
    return None, None

def handle_request(from_actor: str, message_type: str, payload: bytes) -> tuple[bytes, str | None]:
    """Handle requests - state is automatically journaled"""
    global _calculator_state
    import json
    
    request = json.loads(payload.decode('utf-8'))
    operation = request.get('operation', '')
    operands = request.get('operands', [])
    
    # Perform calculation
    result = sum(operands) if operation == 'add' else 0
    
    # Update state (automatically journaled by DurabilityFacet)
    _calculator_state['last_operation'] = operation
    _calculator_state['last_result'] = result
    _calculator_state['operation_count'] += 1
    _calculator_state['history'].append({'operation': operation, 'result': result})
    
    return json.dumps({'result': result, 'durable': True}).encode('utf-8'), None

def snapshot_state() -> tuple[bytes, str | None]:
    """Snapshot state for checkpointing"""
    global _calculator_state
    import json
    return json.dumps(_calculator_state).encode('utf-8'), None
```

**Features**:
- `init()` restores state from checkpoint
- `snapshot_state()` serializes state for persistence
- State automatically journaled by framework

**See**: `examples/python/apps/bank_account/account_actor.py` (durable actor using the Python SDK `@actor(facets=["durability"])`)

### 4. TupleSpace Coordination

**Pattern**: Distributed coordination via associative memory

**Python Example**:
```python
# tuplespace_calculator_actor.py
def handle_request(from_actor: str, message_type: str, payload: bytes) -> tuple[bytes, str | None]:
    """Use TupleSpace for distributed coordination"""
    import json
    
    request = json.loads(payload.decode('utf-8'))
    operation = request.get('operation', '')
    operands = request.get('operands', [])
    
    # Perform calculation
    result = sum(operands) if operation == 'add' else 0
    
    # Write result to TupleSpace (using WIT host function)
    # Note: Actual WIT binding would be: host.tuplespace_write(ctx, tuple_fields)
    tuple_fields = [
        {"string-val": "calculator_result"},
        {"string-val": operation},
        {"float-val": result},
        {"string-val": from_actor},
    ]
    # host.tuplespace_write(ctx, tuple_fields)  # Bound via WIT
    
    # Read results from other actors
    pattern = [
        {"exact": {"string-val": "calculator_result"}},
        {"any": None},  # Match any operation
        {"any": None},  # Match any result
    ]
    # results = host.tuplespace_read(ctx, pattern)  # Bound via WIT
    
    return json.dumps({'result': result, 'tuplespace_used': True}).encode('utf-8'), None
```

**Use Cases**: Result sharing, distributed coordination, pattern matching

**See**: `examples/python/apps/migrating_merlin/sweep_actor.py` (tuple space work queue via `host.ts.write` and `host.ts.take`)

### 5. Workflow Orchestration

**Pattern**: Long-running durable workflows with activities

**Python Example**:
```python
# workflow_actor.py
def handle_request(from_actor: str, message_type: str, payload: bytes) -> tuple[bytes, str | None]:
    """Orchestrate multi-step workflow"""
    import json
    
    if message_type == "start_workflow":
        request = json.loads(payload.decode('utf-8'))
        workflow_id = request.get('workflow_id')
        input_data = request.get('input')
        
        # Step 1: Start workflow (using WIT host function)
        # host.workflow_start_workflow(ctx, workflow_id, json.dumps(input_data).encode())
        
        # Step 2: Schedule activities
        # result1 = host.workflow_schedule_activity(ctx, "step1", input_data)
        # result2 = host.workflow_schedule_activity(ctx, "step2", result1)
        
        # Step 3: Wait for completion
        # final_result = host.workflow_await_workflow(ctx, workflow_id, timeout_ms=60000)
        
        return json.dumps({'workflow_id': workflow_id, 'status': 'started'}).encode('utf-8'), None
    
    elif message_type == "query_workflow":
        request = json.loads(payload.decode('utf-8'))
        workflow_id = request.get('workflow_id')
        
        # Query workflow state
        # state = host.workflow_query_workflow(ctx, workflow_id)
        
        return json.dumps({'workflow_id': workflow_id, 'state': 'running'}).encode('utf-8'), None
```

**Use Cases**: Multi-step processes, long-running tasks, state machines

**See**: `examples/rust/apps/genomics_pipeline/` for complete workflow example

### 6. Service Pattern (Key-Value, Blob, Channels)

**Pattern**: Using framework services via WIT host functions

**Python Example - Key-Value Store**:
```python
# service_actor.py
def handle_request(from_actor: str, message_type: str, payload: bytes) -> tuple[bytes, str | None]:
    """Use Key-Value store for state management"""
    import json
    
    ctx = {"tenant-id": "", "namespace": ""}  # Default context
    
    if message_type == "store":
        request = json.loads(payload.decode('utf-8'))
        key = request.get('key')
        value = request.get('value')
        
        # Store value (using WIT host function)
        # host.keyvalue_put(ctx, key, json.dumps(value).encode())
        
        return json.dumps({'status': 'stored'}).encode('utf-8'), None
    
    elif message_type == "retrieve":
        request = json.loads(payload.decode('utf-8'))
        key = request.get('key')
        
        # Retrieve value
        # value_bytes = host.keyvalue_get(ctx, key)
        # value = json.loads(value_bytes.decode()) if value_bytes else None
        
        return json.dumps({'key': key, 'value': None}).encode('utf-8'), None
```

**Python Example - Blob Storage**:
```python
def handle_request(from_actor: str, message_type: str, payload: bytes) -> tuple[bytes, str | None]:
    """Use Blob storage for large objects"""
    import json
    
    ctx = {"tenant-id": "", "namespace": ""}
    
    if message_type == "upload":
        request = json.loads(payload.decode('utf-8'))
        blob_id = request.get('blob_id')
        data = request.get('data').encode()
        
        # Upload blob
        # blob_id = host.blob_upload(ctx, blob_id, data, metadata)
        
        return json.dumps({'blob_id': blob_id}).encode('utf-8'), None
    
    elif message_type == "download":
        request = json.loads(payload.decode('utf-8'))
        blob_id = request.get('blob_id')
        
        # Download blob
        # data = host.blob_download(ctx, blob_id)
        
        return json.dumps({'blob_id': blob_id, 'size': 0}).encode('utf-8'), None
```

**Python Example - Channels (Queues)**:
```python
def handle_request(from_actor: str, message_type: str, payload: bytes) -> tuple[bytes, str | None]:
    """Use Channels for task queues"""
    import json
    
    ctx = {"tenant-id": "", "namespace": ""}
    
    if message_type == "enqueue":
        request = json.loads(payload.decode('utf-8'))
        queue = request.get('queue')
        message = request.get('message')
        
        # Send to queue
        # host.channels_send_to_queue(ctx, queue, json.dumps(message).encode())
        
        return json.dumps({'status': 'enqueued'}).encode('utf-8'), None
    
    elif message_type == "dequeue":
        request = json.loads(payload.decode('utf-8'))
        queue = request.get('queue')
        
        # Receive from queue
        # message_bytes = host.channels_receive_from_queue(ctx, queue, timeout_ms=5000)
        # message = json.loads(message_bytes.decode()) if message_bytes else None
        
        return json.dumps({'queue': queue, 'message': None}).encode('utf-8'), None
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
# calculator_actor.py
"""
Calculator Actor - Demonstrates GenServer behavior (request-reply pattern).
See: examples/python/apps/calculator/calculator_actor.py
"""

def handle_request(from_actor: str, message_type: str, payload: bytes) -> bytes:
    """
    GenServer behavior - request-reply pattern.
    Returns response synchronously.
    """
    import json
    
    try:
        request = json.loads(payload.decode('utf-8'))
        operation = request.get('operation', '')
        operands = request.get('operands', [])
        
        # Perform calculation
        if operation == 'add':
            result = sum(operands)
        elif operation == 'multiply':
            result = 1
            for op in operands:
                result *= op
        else:
            return json.dumps({'error': f'Unknown operation: {operation}'}).encode('utf-8')
        
        # Return result (required for GenServer)
        return json.dumps({'result': result, 'operation': operation}).encode('utf-8')
        
    except Exception as e:
        return json.dumps({'error': str(e)}).encode('utf-8')

def snapshot_state() -> bytes:
    """Snapshot state for checkpointing"""
    import json
    return json.dumps({'last_operation': None}).encode('utf-8')

# componentize-py expects an Actor class
class Actor:
    @staticmethod
    def handle_request(from_actor: str, message_type: str, payload: bytes) -> bytes:
        return handle_request(from_actor, message_type, payload)
    
    @staticmethod
    def snapshot_state() -> bytes:
        return snapshot_state()
```

#### Building

```bash
componentize-py calculator_actor.py \
    -o calculator_actor.wasm \
    --wit ../../../wit/plexspaces-actor/actor.wit
```

**See**: 
- `examples/python/apps/calculator/calculator_actor.py` - GenServer example
- `examples/python/apps/bank_account/account_actor.py` - Durable actor
- `examples/python/apps/migrating_merlin/sweep_actor.py` - TupleSpace coordination

### TypeScript/JavaScript

**Compiler**: `javy`  
**WASM Size**: 500KB-2MB  
**Best For**: Web integration, rapid development

#### Setup

```bash
# Install Javy
cargo install javy-cli

# Or download from GitHub releases
curl -L https://github.com/bytecodealliance/javy/releases/download/v8.0.0/javy-arm-macos-v8.0.0.gz | gunzip > ~/.local/bin/javy
chmod +x ~/.local/bin/javy
```

#### Example Actor

```typescript
// greeter.ts
export function init(initialState: Uint8Array): void {
    // Initialize actor state
}

export function handleMessage(
    fromActor: string,
    messageType: string,
    payload: Uint8Array
): Uint8Array {
    if (messageType === "greet") {
        const name = new TextDecoder().decode(payload);
        const greeting = `Hello, ${name}!`;
        return new TextEncoder().encode(greeting);
    }
    return new TextEncoder().encode('{"error": "unknown message type"}');
}

export function snapshotState(): Uint8Array {
    // Serialize state for checkpointing
    return new TextEncoder().encode('{}');
}
```

#### Building

```bash
# Install dependencies (includes @plexspaces/sdk)
npm install

# Compile TypeScript to JavaScript
tsc -p .

# Bundle actor + SDK into one ESM file
node build-bundle.mjs  # Uses esbuild

# Build WASM component with jco (not Javy)
jco componentize actor_bundle.mjs --wit wit/plexspaces-actor -o actor.wasm --disable all
```

**SDK Simplification**: 
- WIT TypeScript types are automatically generated by the SDK during build (`npm run build` in SDK)
- Client code doesn't need to run `jco types` or import generated files
- SDK uses iterative JSON serialization to avoid WASM recursion issues
- Just extend `PlexSpacesActor` and implement handlers - SDK handles all WIT details

**See**: [examples/typescript/apps/bank_account](../examples/typescript/apps/bank_account/README.md) for a complete TypeScript example (SDK + jco, E2E)

### Rust

**Compiler**: `cargo` (wasm32-wasip2 target)  
**WASM Size**: 100KB-1MB  
**Best For**: Production, performance-critical

#### Setup

```bash
rustup target add wasm32-wasip2
```

#### Example Actor

```rust
// calculator_actor.rs
use std::collections::HashMap;

#[export_name = "init"]
pub extern "C" fn init(initial_state: *const u8, len: usize) {
    // Initialize actor state
}

#[export_name = "handle_message"]
pub extern "C" fn handle_message(
    from: *const u8, from_len: usize,
    msg_type: *const u8, msg_type_len: usize,
    payload: *const u8, payload_len: usize,
) -> *const u8 {
    // Handle incoming messages
    // Use WIT host functions via wasmtime::component::bindgen! macro
}

#[export_name = "snapshot_state"]
pub extern "C" fn snapshot_state() -> *const u8 {
    // Serialize state for checkpointing
}
```

#### Building

```bash
cargo build --target wasm32-wasip2 --release
```

**See**: `examples/rust/apps/nbody/` for Rust WASM; [WASM Deployment](wasm-deployment.md) for deploy steps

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

import (
    "encoding/json"
    "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"
)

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
host.KVPut("key", "value")
```

#### Building

```bash
tinygo build -target=wasi -o counter.wasm .
```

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

**State persistence**: TinyGo WASM actors are re-instantiated after every `handle()` call.
All mutable fields must be preserved via `WASMStateful`:

```go
type WASMStateful interface {
    MarshalStateWASM() string           // called after handle() — return JSON
    UnmarshalStateWASM(string) bool     // called before handle() — restore fields
}
```

**`plexspaces.SafeMarshal`** handles these types safely: `bool`, `int`, `int32`, `int64`,
`uint32`, `uint64`, `float32`, `float64`, `string`, `map[string]any`, `map[string]string`,
`[]string`, `[]int`, `[]int64`, `[]float64`. Unknown types emit `null`.

**Read-side helpers** (`WasmJSONFindObject`, `WasmJSONExtractStr`, `WasmJSONExtractInt`,
`WasmJSONFindArray`) parse JSON via byte-level scanning — no reflection, no allocations.

## Deployment

### HTTP Multipart Upload (Recommended)

For large WASM files (>5MB), use HTTP multipart upload:

```bash
zip -j /tmp/calculator-app.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -F "application_id=calculator-app" \
  -F "name=calculator" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

### CLI Tool

For small WASM files (<5MB), use the CLI:

```bash
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id calculator-app \
  --name calculator \
  --version 1.0.0 \
  --wasm calculator_actor.wasm
```

**Note**: CLI automatically uses HTTP for files >5MB.

See [WASM Deployment Guide](wasm-deployment.md) for complete deployment instructions.

## Multi-Tenancy

All WIT host functions support multi-tenancy via the `context` parameter:

```python
# Python example
ctx = {"tenant-id": "tenant-123", "namespace": "production"}

# Use context in host function calls
# host.keyvalue_put(ctx, "key", "value")
# host.tuplespace_write(ctx, tuple_data)
```

**Best Practices**:
- Use empty strings for default/internal context
- Use explicit tenant/namespace for multi-tenant isolation
- All operations are scoped to the provided context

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

**TypeScript (`javy` not found)**:
```bash
cargo install javy-cli
# Or download from GitHub releases
```

**Rust (target not installed)**:
```bash
rustup target add wasm32-wasip2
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
- [Javy](https://github.com/bytecodealliance/javy) - JavaScript/TypeScript to WASM compiler
- [TinyGo](https://tinygo.org/) - Go to WASM compiler
- [wasmtime](https://docs.wasmtime.dev/) - WASM runtime documentation
