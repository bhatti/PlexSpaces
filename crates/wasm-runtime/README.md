# WASM Runtime - WebAssembly Component Model Runtime

**Purpose**: Provides WebAssembly Component Model runtime for **actor implementation** (not framework runtime). Enables polyglot, sandboxed, and portable actor execution with dynamic deployment.

## Overview

This crate implements WASM as the **actor implementation layer** (like AWS Lambda function code):
- **Framework = Rust**: Provides services, runtime, infrastructure (journaling, TupleSpace, etc.)
- **Actors = WASM**: Provides business logic, polyglot support (Rust, Go, Python, JavaScript)
- **Separation**: Code (WASM module) and state (actor data) are separate for fast migration

## Key Design Principles

- **WASM = Actor Implementation**: WASM modules specify actor business logic, not framework
- **Code Caching**: WASM modules cached everywhere, only state migrates (10ms vs 500ms)
- **Polyglot Support**: Rust, JavaScript (Javy), Go (TinyGo), Python (componentize-py)
- **Sandboxing**: a guest can only call the host interfaces the host links, in the tenant and
  namespace it was deployed with, and `http-fetch` only reaches the service links its
  application declared (there is no per-actor capability allow-list)
- **Resource Limits**: Memory, fuel (gas), table size, stack size, and caps on instances,
  memories and tables per store (see "Limits" below)
- **32x Memory Efficiency**: 2MB per actor vs JavaNow's 64MB

## Key Components

### WasmRuntime

Main runtime for loading and instantiating WASM modules (`src/runtime.rs`; cheap to clone):

```rust
#[derive(Clone)]
pub struct WasmRuntime {
    engine: Engine,                                       // shared wasmtime engine
    module_cache: Arc<RwLock<ModuleCache>>,               // LRU cache of compiled modules, by hash
    compile_gates: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>, // one compilation per hash at a time
    instantiation_cap: Arc<Semaphore>,                    // caps concurrent (re)instantiations; not held during guest init()
    linkers: Arc<HostLinkers>,                            // host surface linked once per engine, reused by every instance
    outbox_scopes: Arc<OutboxScopes>,                     // outbox state per (tenant, namespace)
}
```

`WasmRuntime` links the host surface once per engine (`HostLinkers`) and every instance reuses it; each actor still gets a fresh instance.

### HostFunctions

The state behind the host interfaces a guest can call (`src/host_functions.rs`). The identity
fields are fixed at deploy time and a guest cannot override them; the services are optional
handles injected at instantiation (a host without a handle answers that interface with an error):

```rust
pub struct HostFunctions {
    pub tenant_id: String,         // from the ApplicationSpec; never taken from the guest
    pub default_namespace: String,
    pub node_id: String,           // from NodeConfig; pins a guest's application registrations
    pub node_grpc_address: String, // the advertised address, from NodeConfig
    // Optional handles, injected by `instantiate`: message sender, channel service, key-value
    // store, process-group registry, lock manager, object registry, journal storage, blob
    // service, elastic pool service, outbound HTTP client, allowed service links, timers.
}
```

### ResourceLimits

Memory, fuel, table and stack limits for sandboxing (the proto message `ResourceLimits`):

```rust
pub struct ResourceLimits {
    pub max_memory_bytes: u64,
    pub max_stack_bytes: u64,
    pub max_fuel: u64,
    pub max_execution_time: Option<Duration>, // wall clock per guest call; fuel bounds instructions
    pub max_table_elements: u32,
}
```

## Usage Examples

### Basic Usage: Load and Execute WASM Module

```rust
use plexspaces_wasm_runtime::{WasmRuntime, WasmConfig, ResourceLimits};

// Create runtime with default config
let runtime = WasmRuntime::new().await?;

// Load WASM module (Component Model format)
let module_bytes = std::fs::read("actor.wasm")?;
let module = runtime.load_module("counter-actor", "1.0.0", &module_bytes).await?;

// Configure resource limits
let config = WasmConfig {
    limits: ResourceLimits {
        max_memory_bytes: 16 * 1024 * 1024,  // 16MB
        max_fuel: 10_000_000_000,            // 10 billion fuel units
        ..Default::default()
    },
    // Links `host-http.http-fetch` may use: the ones the application declares in
    // `required_service_links`. The default is none.
    grant: plexspaces_common::AppGrant {
        allowed_service_links: ["payments-api".to_string()].into_iter().collect(),
        ..Default::default()
    },
    ..Default::default()
};

// Instantiate actor. Every service handle is optional; a guest that calls an interface
// whose handle is None gets an error from that call.
let actor_id = plexspaces_actor::ActorId::new("actor-001", "counter", "my-namespace", "node-1")?;
let initial_state = vec![]; // Empty state for new actor
let instance = runtime
    .instantiate(
        module,
        actor_id,
        &initial_state,
        config, // `durability_enabled` here decides whether the instance checkpoints state
        None, // channel_service
        None, // message_sender
        None, // tuplespace_provider
        None, // keyvalue_store
        None, // process_group_registry
        None, // lock_manager
        None, // object_registry
        None, // journal_storage
        None, // blob_service
        None, // elastic_pool_service
        None, // outbound_http_client
    )
    .await?;
```

`WasmRuntime::instantiate` is the one instantiation path. `WasmRuntimeTrait` (the ServiceLocator seam) is typed module management only: count, load (returns the content hash), contains, list, evict.

### Polyglot Support

```rust
// Rust actor (compiled to WASM)
let rust_module = runtime.load_module("rust-actor", "1.0.0", &rust_wasm_bytes).await?;

// TypeScript actor (compiled with Javy)
let ts_module = runtime.load_module("ts-actor", "1.0.0", &ts_wasm_bytes).await?;

// Go actor (compiled with TinyGo)
let go_module = runtime.load_module("go-actor", "1.0.0", &go_wasm_bytes).await?;

// Python actor (compiled with componentize-py)
let py_module = runtime.load_module("py-actor", "1.0.0", &py_wasm_bytes).await?;
```

## Dependencies

This crate depends on:
- `plexspaces_proto`, `plexspaces_common`: generated types and shared helpers
- `plexspaces_actor`: actor abstraction, `ActorId`, and the service traits the host functions call
- `plexspaces_service_traits`, `plexspaces_tuplespace`, `plexspaces_channel`,
  `plexspaces_journaling`, `plexspaces_keyvalue`, `plexspaces_blob`: the services behind the host interfaces
- `wasmtime`: WebAssembly runtime (Component Model support)
- `wasmtime_wasi`: WASI preview 2 implementation

Channel host calls go through `plexspaces_actor::ChannelService` (types such as `MessageStream`
come from its re-export, so there is no direct `futures` dependency). They are scoped to the
tenant/namespace injected at deploy time. Dev-dependencies only: `plexspaces-channel` (the
tests use the real tenant-scoped `ChannelServiceImpl` rather than mocks that could bypass
scoping) and `futures` (tests consume topic streams).

Channel semantics for guests: `channel-receive` consumes the message (at-most-once) and
`timeout-ms = 0` is a non-blocking poll. `channel-ack` and `channel-nack` return a
`not-supported` error (counted with `outcome="unsupported"` in
`plexspaces_wasm_channel_operations_total`) instead of pretending to succeed.
`channel-subscribe` delivers topic messages to the actor's own mailbox: the actor's
`handle-message` receives each one with the publisher's message type (`filter`: empty, an exact
type, or a prefix ending in `*`). Delivery is at-most-once (a full mailbox drops the message,
counted in `plexspaces_wasm_channel_subscription_dropped_total`), at most 32 subscriptions per
actor, and every subscription ends with the instance. It needs the node's message sender
(`not-supported` without one); `channel-unsubscribe` of an unknown id is `not-found`. Calls from a `HostFunctions` without a tenant are rejected by the channel service.
The channel `RequestContext` and the metric counter handles are built once per actor.

## Tenant scope of host calls

A guest cannot choose its tenant or namespace. Key-value, blob, lock, process-group, registry,
channel and durability host calls all run in the tenant and namespace injected at deploy time
(`HostFunctions::request_context`); the `tenant-id` and `namespace` of the WIT `context` argument
and of registry request messages are ignored, and an instance without a deploy-time tenant is not
created (`WasmError::InstantiationError`).

The namespace is the application's, shared by all actors of the application: the `host-kv`,
`host-blob`, `host-locks` and process-group interfaces of the actor-world host use the
application namespace of the actor id (`ActorId::namespace()`), so keys, blobs and locks are
**not** private to one actor. An actor that needs private keys prefixes them itself.

Registry calls (`register`, `unregister`, `lookup`, `discover`, `heartbeat`, `lookup-by-alias`)
always run in the deployed namespace. A request that names another namespace is answered as if
it named the deployed one (`lookup`, `discover`), and a `register` whose registration names a
different namespace is refused by the registry; nothing can be read or written across
namespaces. Messages a guest sends (`send`, `ask`, `forward`, timers, process-group broadcasts,
shard-group calls) always carry the actor's own id as the sender: a sender id in a guest request
is overwritten, and `forward`'s `original-sender` is not used as the sender.

## Namespace grant of host calls

`WasmConfig.grant` (a `plexspaces_common::AppGrant`) replaces the positional service-link set: it reaches `WasmInstance::new` and `HostFunctions::with_grant`. `HostFunctions::request_context`, the simple host's `make_context` and the component host's registry context are all `RequestContext::deployed_code(tenant, namespace, extras)`: restricted (`auth_enabled` true, not admin, not internal) to the application's namespace plus the declared `allowed_namespaces`, so process groups, channels and derived contexts refuse any other namespace. See [Security](../../docs/security.md#namespaces-confine-api-callers-and-deployed-code).

## Outbound HTTP (`host-http.http-fetch`)

The guest names a service link, never a URL. Links are node-wide and carry the operator's
credentials, so an actor may only use the links its application declares in
`ApplicationSpec.required_service_links`; the application passes them in
`WasmConfig::grant.allowed_service_links`. An undeclared link, or any link when the application declares
none, is refused with `service link '<name>' is not declared by this application` before any
network call. The client (`plexspaces-http-client`) additionally refuses guest headers that the
host controls (`Host`, `Authorization`, the link's own headers, `Connection`,
`Transfer-Encoding`, `Content-Length`, other hop-by-hop headers, `X-Forwarded-*`), follows
redirects only within the link's origin, caps request and response bodies at 16 MiB (the response
is cut off while streaming, and `Content-Length` is checked first), and rejects a
`path_and_query` that is longer than 8 KiB, has control characters or climbs out with `..`.

## Limits

| Limit | Value | Where |
|---|---|---|
| Module size | 128 MiB (`runtime::MAX_MODULE_BYTES`), `ResourceLimitExceeded` | `load_module` |
| Module cache | 1000 modules and 1 GiB of source (`module_cache::DEFAULT_MAX_CACHE_BYTES`), least recently used evicted; a hit takes only the read lock | `ModuleCache` |
| Instances / memories / tables per store | 256 / 128 / 128 (`runtime::MAX_*_PER_STORE`) | `store_limits` |
| Pending `send_after` timers per actor | 1024 (`MAX_PENDING_TIMERS_PER_ACTOR`) | `HostFunctions::reserve_timer` |
| `send_after` delay | 24 h (`MAX_TIMER_DELAY_MS`); longer waits use the durable alarm | `HostFunctions::reserve_timer` |
| Native-world `sleep` / workflow `sleep` | clamped to 60 s (`MAX_GUEST_SLEEP_MS`) | `clamp_guest_sleep_ms` |

Compilation runs on a blocking thread (`spawn_blocking`) and picks `Component::new` or
`Module::new` from the binary's header instead of trying a module first.

## Durable alarms

`alarm-set` stores the alarm as the reserved reminder `__alarm__` (time validated with
`plexspaces_journaling::validate_fire_time`) and wakes the node's `ReminderService`
(`WasmConfig::reminder_wake`), which is the only deliverer: at-least-once, with no per-alarm
timer task. `alarm-get` reports the lease expiry while a delivery is in flight.

## Outbox (`outbox-dispatch`, `outbox-status`)

Guest dispatches go through one AIMD concurrency limiter per tenant/namespace
(`OutboxScopes`, owned by the `WasmRuntime`; at most 1024 scopes, least recently used idle scope
evicted first). `RESOURCE_EXHAUSTED` from the target halves the limit and is retried with
exponential backoff (`RetryPolicy`, default 3 retries); a saturated limiter is waited on with the
same backoff; any other delivery error leaves the limit unchanged. When the direct send gives up
(limiter saturated, target at capacity after the retries, or another delivery error) the message
is stored in the node outbox through `GuestMessageSender::send_message_durable` and counted as
`queued` next to `accepted` and `rejected`; without a node outbox, or when the namespace grant
refuses the target, it is `rejected`.

## Background tasks (`task-submit`, `task-get`, `task-cancel`)

`host-tasks` (part of `actor-world`) forwards to `GuestMessageSender::task_submit/task_get/
task_cancel`, which the application crate serves over the node's `BackgroundTaskService` in the
calling actor's own tenant and namespace. A sender without those methods, or a node without
`runtime.tasks`, answers `TASKS_UNAVAILABLE` ("background tasks are not enabled on this node").

Metrics, all labelled with `tenant_id` and `namespace` only:

| Metric | Meaning |
|---|---|
| `plexspaces_wasm_outbox_dispatch_total` | Dispatch requests |
| `plexspaces_wasm_outbox_dispatch_success_total` | Messages delivered |
| `plexspaces_wasm_outbox_limiter_wait_total` | Waits because the limiter was at capacity |
| `plexspaces_wasm_outbox_backpressure_total` | `RESOURCE_EXHAUSTED` rejections from targets |
| `plexspaces_wasm_outbox_status_total` | `outbox-status` calls |

The limiter itself also emits the channel crate's `ConcurrencyLimiter` series (limit, in-flight,
acquire rejections), scoped the same way.

## Testing rules

Tests follow the rules in [Testing](../../docs/testing.md#test-rules):

- A missing precondition is a hard failure, never an early `return;`. The calculator component is
  the checked-in `tests/fixtures/calculator_actor.wasm`
  (`plexspaces_test_utils::fixtures::calculator_wasm_bytes()`), so
  `tests/suite/{concurrent_messages_tests,sequential_calls_tests,wasm_reentrance_safety_tests,
  wasm_component_integration}.rs` have no skip path: instantiation and message errors and
  timeouts fail the test. The calculator reports metrics through the host, so those tests
  install a test-local `GuestMessageSender` that accepts `merge_application_metrics`.
- Concurrency tests assert observable results (every request gets the sum of its own operands,
  no Wasmtime concurrent-limit error), not elapsed time.
- "Nothing woke the service" checks poll `Notify::notified()` once with `now_or_never`, not a 1 ms
  timeout.
- Servers bind port 0 (`grpc_integration.rs`); fixed-looking `http://host:8000` strings are
  never-dialled address values.
- Error assertions name the error kind or code instead of a bare `is_err()`.

## Dependents

This crate is used by:
- `plexspaces_node`: Node spawns WASM actors
- `plexspaces_application`: WASM applications
- `plexspaces_services`: the WASM deployment service

The root `plexspaces` crate does not re-export this runtime.

## References

- [PlexSpaces Architecture](../../docs/architecture.md) - System design overview
- [Detailed Design](../../docs/detailed-design.md) - Component details
- [Getting Started Guide](../../docs/getting-started.md) - Quick start with WASM actors
- [Use Cases](../../docs/use-cases.md) - Real-world WASM applications
- Implementation: `crates/wasm-runtime/src/`
- Tests: `crates/wasm-runtime/tests/`
- WIT definitions: `wit/plexspaces-actor/actor.wit`
- Inspiration: WebAssembly Component Model, wasmCloud

