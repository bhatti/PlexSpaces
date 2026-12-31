# plexspaces-wasm-runtime

Runs actors written in Go, Python, TypeScript or Rust as WebAssembly components (wasmtime, Component Model), and gives them the host interfaces they call (messaging, key-value, channels, locks, blob, durability, timers, tasks).

The framework stays Rust; only the actor's business logic is WASM. Start with [WASM deployment](../../docs/wasm-deployment.md), [Polyglot actors](../../docs/polyglot.md) and [WIT design](../../docs/wit-design.md).

## How it fits together

```mermaid
flowchart LR
    node[node / application crate] -->|load_module, instantiate| rt[WasmRuntime]
    rt --> cache[ModuleCache: compiled components by hash]
    rt --> linkers[HostLinkers: linked once per engine]
    rt --> inst[WasmInstance: one Store per actor]
    inst -->|handle / get-state / set-state| guest[guest component]
    guest -->|host-* calls| hf[HostFunctions: tenant, namespace, service handles]
    hf --> svc[message sender, channels, kv, blob, locks, journal, outbox]
```

- **One Store per actor, for the actor's life.** The guest keeps its own state between messages, so a message costs one guest call, not a new Store (for Python, not a new interpreter). Stores are never shared between actors.
- **Fuel is per message** (refilled before each call). A guest *error* leaves the instance usable. A *trap* (out of fuel or memory, `unreachable`, wall-clock limit) leaves it unusable and surfaces as `WasmError::GuestTrapped`, so the actor stops and its supervisor restarts it.
- **Host linking is shared.** `HostLinkers` is built once per engine because linking costs more than instantiating; per-actor identity lives in the Store context.

## Key types

| Type | File | Role |
|---|---|---|
| `WasmRuntime` | `runtime.rs` | Compile and cache modules (`load_module`), create instances (`instantiate`) |
| `WasmInstance` | `instance.rs` | One actor's Store plus its guest exports |
| `HostFunctions` | `host_functions.rs` | Per-actor identity and optional service handles behind the host interfaces |
| `GuestMessageSender` | `host_functions.rs` | Trait the node implements to route guest `send`/`ask`/spawn/tasks |
| `component_host.rs`, `simple_component_host.rs` | | Host-interface implementations for the typed `plexspaces-actor` world and the deployable `actor-world` |
| `ModuleCache` | `module_cache.rs` | LRU by count and bytes |
| `OutboxScopes` | `outbox_scopes.rs` | AIMD concurrency limiter per (tenant, namespace) for `outbox-dispatch`; each actor holds its scope for life, the registry keeps weak references |
| `WasmDeploymentService`, `WasmRuntimeServiceImpl` | | gRPC module deploy and runtime service |

`WasmConfig::default()`: 64 MB memory, 8 MB stack, 10 billion fuel, no wall-clock limit, 10,000 table elements, at most 7 concurrent instantiations, durability off.

## Rules guests run under

- **Tenant and namespace are fixed at deploy time.** A `tenant-id` or `namespace` a guest names in a call is ignored. The namespace is the application's, so keys, blobs and locks are shared by all its actors; prefix them if you need private ones.
- **Grant.** A guest reaches its own namespace plus `ApplicationSpec.allowed_namespaces` (explicit names, at most 64) and only the declared service links; see [Security](../../docs/security.md).
- **Sender is always the calling actor.** A sender id in a guest request is overwritten.
- **`http-fetch` names a service link, never a URL**, and only links the application declared (`required_service_links`) work.
- **Unsupported calls say so.** `channel-ack`/`channel-nack` return `not-supported`; `channel-receive` is at-most-once; `channel-subscribe` delivers to the actor's own mailbox (at most 32 per actor, a full mailbox drops the message).
- **Alarms** are reminders named `__alarm__`, delivered at-least-once by the node's reminder service.

| Limit | Value |
|---|---|
| Module size | 128 MiB (`MAX_MODULE_BYTES`) |
| Module cache | 1000 modules, 1 GiB |
| Instances / memories / tables per Store | 256 / 128 / 128 |
| Pending `send_after` timers per actor | 1024 |
| `send_after` delay | 24 h; longer waits use the durable alarm |
| Guest `sleep` | clamped to 60 s |

## Use

```rust,no_run
use plexspaces_wasm_runtime::{WasmConfig, WasmRuntime};

# async fn run() -> Result<(), Box<dyn std::error::Error>> {
let runtime = WasmRuntime::new().await?;
let bytes = std::fs::read("actor.wasm")?;
let module = runtime.load_module("counter", "1.0.0", &bytes).await?;
// `runtime.instantiate(module, actor_id, &[], WasmConfig::default(), ...)` takes one
// optional handle per service; a guest calling an interface without a handle gets an error.
# Ok(()) }
```

Applications normally never call this directly: deploy the `.wasm` with `plexspaces deploy` and the node does it (see [WASM deployment](../../docs/wasm-deployment.md)).

## Features and dependencies

- Feature `component-model` (default).
- Depends on `proto`, `common`, `actor`, `service-traits`, `tuplespace`, `channel` (with `mailbox`, `outbox`), `journaling`, `keyvalue`, plus `wasmtime` and `wasmtime-wasi`. The `node` and `application` crates use it.

## Tests and benchmarks

Tests use the checked-in `tests/fixtures/calculator_actor.wasm`; a missing fixture fails the test. Concurrency tests assert results, not timing. Benchmarks (`benches/`) and their numbers are in [WASM performance](../../docs/wasm-performance.md).
