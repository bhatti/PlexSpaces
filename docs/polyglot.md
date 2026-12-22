# Polyglot WASM Actors

You can write actors in Go, Python, TypeScript or Rust, compile them to WebAssembly (WASM), and upload them to a running node. They all use the same host functions, so a Go actor and a Python actor can message each other.
This page explains how that works, shows one minimal actor per language, lists the host functions and the limits. Building and shipping is in [wasm-deployment](wasm-deployment.md); the WIT files are in [wit-design](wit-design.md).

## Contents

1. [How it works](#1-how-it-works)
2. [Choosing a language](#2-choosing-a-language)
3. [Minimal actors](#minimal-actors)
4. [Build and run](#4-build-and-run)
5. [Host functions](#host-functions)
6. [Tenant and namespace](#6-tenant-and-namespace)
7. [Known limits](#7-known-limits)
8. [Troubleshooting](#8-troubleshooting)
9. [References](#9-references)

---

## 1. How it works

**WASM** is a sandboxed binary format. **WIT** (WebAssembly Interface Types) describes which functions a WASM component exports to the node and imports from it. The node runs components with wasmtime.

**Trap**: the WASM engine aborts the call (out of memory, out of fuel, `unreachable`). **Fuel**: a per-message instruction budget. **Store**: wasmtime's per-instance state.

A deployed actor is a WASM **component**. The node calls four functions on it; the component calls host functions (key-value, tuplespace, messaging, ...) that the node provides.

```mermaid
flowchart LR
    M["Mailbox"] --> N["Node: wasmtime"]
    N -->|"handle(from, msg_type, payload)"| G["Your WASM actor"]
    G -->|"host calls: kv, ts, ask, ..."| N
    N --> S["Framework services"]
```

### The two WIT worlds

A **world** is a named set of imports and exports. Both are in `wit/plexspaces-actor/world.wit`.

| World | For | Exports | Imports |
|---|---|---|---|
| `actor-world` | Every deployable actor (Go, Python, TypeScript, Rust SDKs) | `actor`: `init`, `handle`, `get-state`, `set-state` | Small `host-*` interfaces, plus `channels`, `outbox`, `registry` |
| `plexspaces-actor` | Typed native-style actors (reference surface) | `native-actor` | Typed `logging`, `messaging`, `tuplespace`, `keyvalue`, `blob`, `locks`, `workflow`, ... |

Use `actor-world`. Its payloads are bytes: the SDKs pass JSON for actor messages, and protobuf bytes for structured framework requests (shard groups, registry, task records). The SDK hides the encoding. Details: [wit-design](wit-design.md).

### One message, step by step

```mermaid
sequenceDiagram
    participant C as Caller
    participant R as Runtime
    participant A as WASM actor
    C->>R: ask(actor, "add", {"operands":[1,2]})
    R->>A: handle(from, "add", payload)
    A->>R: host call, for example kv-put
    R-->>A: result
    A-->>R: {"result":3}
    R-->>C: reply
```

- **One instance per actor.** Each actor has its own component instance and its own wasmtime Store for its whole life. `init` runs once at birth; every later message is one `handle` call on the same instance, so fields in guest memory survive between messages. Instances are never shared between actors, which keeps tenants isolated.
- **One message at a time** per actor, like every actor ([actor-system](actor-system.md)).
- **A trap crashes the actor.** An `Err` returned from `handle` is an ordinary failure and the actor continues. A trap (out of fuel, out of memory, `unreachable`) poisons the instance; the supervisor restarts the actor with a fresh one. With the `durability` facet it replays its journal; without it, in-memory state is lost.
- **State snapshots.** `get-state` and `set-state` are used for checkpoints, durable recovery and migration, not around every message. Keep snapshots small. See [durability](durability.md).
- **Supervision.** Deployed actors run under a supervisor tree declared in `app-config.toml` ([wasm-deployment](wasm-deployment.md#app-configtoml-keys)).

---

## 2. Choosing a language

| Language | Toolchain | Built size (this repo's examples) | Per-actor memory | Pick it for |
|---|---|---|---|---|
| Rust | `cargo` (`wasm32-wasip1`) + `wasm-tools` | `calculator` 14 MB (not run through `wasm-opt`) | 79 KiB physical / 188 KiB RSS | Speed, many actors |
| Go | TinyGo + `wasm-tools` | about 1 MB | about 1.2 MiB RSS | Small binaries, quick iteration |
| TypeScript | esbuild + `jco componentize` | `bank_account` 12 MB | about 8 MiB RSS | Web and API logic |
| Python | `componentize-py` via `plexspaces-py` | `calculator` 47 MB | 1.2 MiB physical / 7.6 MiB RSS | ML and data code |

Sizes are `ls -lh` of the example builds on 2026-12-21. Memory and latency numbers, dates and caveats are in [wasm-performance](wasm-performance.md); run `wasm-opt` to shrink files ([wasm-deployment](wasm-deployment.md#size-limits-and-optimization)).

---

## Minimal actors

Each actor below handles a couple of operations. They are shortened from the real examples named in each heading; every example directory has `build.sh`, `app-config.toml` and `test.sh`.

### Python (from `examples/python/apps/calculator`)

```python
from plexspaces import actor, state, handler

@actor
class Calculator:
    last_result: float = state(default=None)       # saved in checkpoints

    @handler("add")
    def add(self, operands: list = None) -> dict:
        self.last_result = sum(operands or [])
        return {"result": self.last_result, "operation": "add"}

    @handler("get")
    def get(self) -> dict:
        return {"last_result": self.last_result}
```

Handler arguments are the JSON payload keys; the return value is sent back as JSON. Behavior decorators: `@actor`, `@gen_server_actor`, `@event_actor`, `@fsm_actor`, `@workflow_actor`, `@init_handler`.

### TypeScript (from `examples/typescript/apps/bank_account`)

```ts
import { ActorRouter, PlexSpacesActor } from "@plexspaces/sdk";

interface State extends Record<string, unknown> { balance: number }

class Account extends PlexSpacesActor<State> {
  getDefaultState(): State { return { balance: 0 }; }

  protected onDeposit(payload: Record<string, unknown>): Record<string, unknown> {
    const amount = Number(payload.amount ?? 0);
    if (amount <= 0) return { success: false, error: "invalid_amount" };
    this.state.balance += amount;
    return { success: true, balance: this.state.balance };
  }
  protected onBalance(): Record<string, unknown> { return { balance: this.state.balance }; }
}

const router = new ActorRouter({ bank_account_wasm: () => new Account() });
export const actor = {
  init: (c: string) => router.init(c),
  handle: (from: string, msgType: string, payload: string) => router.handle(from, msgType, payload),
  getState: () => router.getState(),
  setState: (s: string) => router.setState(s),
};
```

A method named `on<Op>` handles operation `<op>` (`onDeposit` handles `deposit`). `this.state` is saved and restored for you. The key of `ActorRouter` (`bank_account_wasm`) is the `actor_type` in `app-config.toml`.

### Go (pattern from `examples/go/apps/migrating_aws_durable_lambda`)

```go
package main

import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

var host = plexspaces.NewHost()

type Counter struct {
	plexspaces.BaseActor
	Value int `json:"value"` // exported fields are saved by plexspaces-statefile
}

func NewCounter() *Counter { a := &Counter{}; a.SetSelf(a); return a }

func (c *Counter) Init(configJSON string) string { return "" }

func (c *Counter) Handle(from, msgType, payloadJSON string) string {
	switch msgType {
	case "add":
		c.Value++
		return plexspaces.SafeMarshal(map[string]any{"value": c.Value})
	case "get":
		return plexspaces.SafeMarshal(map[string]any{"value": c.Value})
	default:
		return plexspaces.SafeMarshal(map[string]any{"error": "unknown operation", "op": msgType})
	}
}

func init() { plexspaces.Register(NewCounter()) }

func main() {}
```

Registration happens in `init()`; `main` stays empty. Handlers get and return JSON strings. Several actor types in one module: `plexspaces.NewActorRouter()` with `router.Route("counter", func() plexspaces.Actor { ... })`, then `plexspaces.Register(router)`. Behavior metadata helpers: `GenServerActor(...)`, `EventActor(...)`, `FSMActor(...)`, `WorkflowActorDefinition(...)`.

### Rust (from `examples/rust/apps/calculator/src/lib.rs`)

```rust
#[gen_server_actor(wasm)]
#[derive(Default)]
struct CalculatorActor;

#[plexspaces_handlers(wasm)]
impl CalculatorActor {
    // WASM-mode handlers are byte-oriented: (&mut self, from_actor, payload) -> bytes.
    #[handler("calculate")]
    fn calculate_op(&mut self, _from_actor: &str, payload: &[u8]) -> Result<Vec<u8>, String> { /* ... */ }
}

struct Bridge;
impl Guest for Bridge {          // Guest is generated by wit_bindgen::generate! for actor-world
    fn init(config: Vec<u8>) -> Result<(), String> { /* ActorWorldHandlers::init(...) */ }
    fn handle(from: String, msg_type: String, payload: Vec<u8>) -> Result<Vec<u8>, String> {
        CalculatorActor::default().handle_operation(&from, &msg_type, &payload)
    }
    fn get_state() -> Result<Vec<u8>, String> { /* serialize your state */ }
    fn set_state(state: Vec<u8>) -> Result<(), String> { /* restore */ }
}
export!(Bridge);
```

The bridge creates a fresh handler struct per message, so the example keeps mutable state in a `static` (`OnceLock<Mutex<...>>`). Initialise `wit_bindgen::generate!({ path: "../../../../wit/plexspaces-actor", world: "actor-world" })` once at the top of the crate. Native (non-WASM) Rust actors use the same macros without `wasm`: [sdk](sdk.md#rust-sdk).

---

## 4. Build and run

| Language | Build step (see each example's `build.sh`) | Output |
|---|---|---|
| Python | `plexspaces-py build calculator_actor.py -o calculator_actor.wasm --wit-dir wit/plexspaces-actor` | one component, bundles the Python runtime |
| TypeScript | `npm run build` (tsc + esbuild bundle), then `jco componentize bundle.mjs --wit wit/plexspaces-actor -n actor-world -o x.wasm --disable all` | `--disable all` is required: the node does not provide the WASI imports jco would add |
| Go | `go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile`, then `tinygo build -target=wasi -o core.wasm .`, `wasm-tools component embed wit/plexspaces-actor -w actor-world core.wasm -o emb.wasm`, `wasm-tools component new emb.wasm --adapt wasi_snapshot_preview1=<reactor adapter> -o x.wasm` | the adapter (a small glue file that lets a plain WASM module become a component) is `wasi_snapshot_preview1.reactor.wasm` shipped in `@bytecodealliance/jco/lib`; TinyGo also needs `wasm-opt` (binaryen: `brew install binaryen`) |
| Rust | `cargo build --release --target wasm32-wasip1`, then the same two `wasm-tools component` steps | `rustup target add wasm32-wasip1` first |

Then zip the `.wasm` with `app-config.toml` and `POST` it to `/api/v1/applications/deploy`, or run the example's script:

```bash
cd examples/python/apps/calculator && ./test.sh 8091   # builds, deploys, calls, checks
```

Full deploy flow, config keys, multi-node and auth: [wasm-deployment](wasm-deployment.md). To call a deployed actor over HTTP: `POST /api/v1/actors/{application_id}/{name}:{ActorType}/ask` with a JSON body naming the operation (`{"op":"add","operands":[1,2]}`), or the same URL without `/ask` for fire-and-forget.

---

## Host functions

Host functions are how an actor reaches framework services. Names below are the WIT functions; each SDK wraps them in namespaces (`host.kv.get` in Python and TypeScript, `host.KV().Get` in Go). Everything is scoped to the actor's tenant and namespace.

| Area (WIT file) | Functions | Use for |
|---|---|---|
| Actors (`host-actor`) | `send`, `ask`, `self-id`, `spawn`, `stop`, `link`, `unlink`, `monitor`, `demonitor`, `send-after`, `pg-join`, `pg-leave`, `pg-members`, `pg-broadcast` | Messaging, supervision links, timers, process groups |
| Key-value (`host-kv`) | `kv-get`, `kv-put`, `kv-delete`, `kv-list`, `kv-put-with-ttl`, `kv-get-ttl`, `kv-cas`, `kv-increment`, `kv-multi-get`, `kv-multi-put`; alarms: `alarm-set`, `alarm-get`, `alarm-delete` | State, counters, caches. A fired alarm arrives as an `__alarm__` message |
| TupleSpace (`host-ts`) | `ts-write`, `ts-read`, `ts-take`, `ts-read-all` | Linda-style coordination: `take` removes a match, `read` does not |
| Locks (`host-locks`) | `lock-acquire`, `lock-renew`, `lock-release` | Mutual exclusion with a lease |
| Blob (`host-blob`) | `blob-upload`, `blob-download`, `blob-delete`, `blob-list` | Large objects (S3-compatible store) |
| HTTP (`host-http`) | `http-fetch` | Outbound calls through a named, pre-approved **service link** ([services](services.md)) |
| Shards (`host-shard`) | `create-shard-group`, `bulk-update-shard-group`, `map-shard-group`, `scatter-gather`, `broadcast-shard-group`, `reduce-shard-group`, `all-reduce-shard-group`, `barrier-shard-group`, `spawn-actors`, `application-metrics-add`, `application-get-metrics`, `application-get-status` | Data-parallel work and per-node counters ([sdk](sdk.md#shard-groups)) |
| Pool (`host-pool`) | `pool-checkout`, `pool-checkin`, `pool-get-metrics` | Elastic worker pools |
| Durability (`host-durability`) | `journal-append`, `journal-read`, `journal-compact`, `is-replaying`, `side-effect-lookup`, `side-effect-record` | Event log and replay-safe side effects; needs the `durability` facet ([sdk](sdk.md#hostdurability--hostdurability--event-log-and-replay-safe-side-effects)) |
| Tasks (`host-tasks`) | `task-submit`, `task-get`, `task-cancel` | Background tasks on a queue from `runtime.tasks` |
| Logging (`host-logging`) | `log`, `now-ms` | Logs and the clock |
| Channels, outbox, registry | `channel-send`, `channel-receive`, `channel-publish`, `channel-subscribe`, ...; `outbox-dispatch`, `outbox-status`; `register`, `lookup`, `discover`, ... | Queues and pub/sub, store-and-forward, service discovery |

Notes:

- `ask` between actors takes a canonical id (`name//type::namespace@node`) and a timeout in ms. The reply is the target's JSON result.
- `outbox-dispatch` tries a direct send first. If that gives up and the node runs an outbox (`runtime.outbox`), the message is stored for relayed, at-least-once delivery and counted as `queued`; without an outbox it is `rejected`, never lost silently.
- Registry payloads are protobuf messages from `plexspaces.object_registry.v1` (the SDKs encode them). The host injects tenant and namespace; a tenant or namespace inside a request is ignored, and a `register` naming another namespace is refused. `discover` returns one page (`page_size` default 100, max 1000; follow `next_page_token` while `has_more`), so use `discover_all` / `DiscoverAll` / `discoverAll` when you need every match. Object types are lowercase names (`actor`, `tuplespace`, `service`, `vm`, `application`, `workflow`, `node`, `process_group`); health statuses are `healthy`, `degraded`, `dead`, `starting`, `stopping`, `unknown`.
- Channels are best modeled as **event actors**: send to one, or fan out with a process-group broadcast.
- Cross-language names for every call are in the SDK READMEs; the Tier 1 helpers (`first`, `get_json`, `incr_counter`, `EventLog`) are in [sdk](sdk.md#cross-sdk-consistency-tier-1-ergonomics-helpers).

---

## 6. Tenant and namespace

Guest code never names a tenant. The node fills in the tenant from the deploy token and the namespace from the `application_id`; both are applied to every host call. A guest can message and spawn only inside its own namespace unless the app lists `allowed_namespaces` in `app-config.toml`; a denied send fails with `namespace is not allowed for this caller`. See [security](security.md).

---

## 7. Known limits

| Limit | Value | What to do |
|---|---|---|
| Memory per instance | 64 MB (`WasmConfig.limits.max_memory_bytes`) | Stream or chunk data; do not hold 100k events in a TinyGo or Rust guest |
| CPU per message | Fuel budget, default 10 billion units, refilled for each message | Debug builds burn far more fuel; use release builds. A message over budget traps with `all fuel consumed` |
| Wall clock per call | `max_execution_time`, off by default | Set it if guests block in long host calls |
| Payloads | JSON for actor messages; protobuf bytes for framework requests | No raw binary in actor JSON; use the blob store for large data |
| Floats in JSON | `NaN` and `Infinity` are not valid JSON | Sanitize before returning (state snapshots are sanitized for you) |
| Instances | Capped concurrent instantiations (`max_concurrent_instantiations`) | A spawn burst queues instead of exhausting memory |
| Upload | 200 MB zip | `wasm-opt`, or choose Go or Rust |

**Fuel depends on the runtime version.** Wasmtime 48 counts about 15 times more units for the same work than version 25, and Python start-up alone costs 16 to 32 million units. Re-measure a tuned `max_fuel` after a runtime upgrade.

### TinyGo rules

TinyGo is a small Go runtime for WASM. Some standard-library paths break it.

- Build responses with `plexspaces.SafeMarshal(map[string]any{...})`. It handles `float64`, nested maps and the common slice types; any type it does not know is written as `null`. Raw `json.Marshal` on a map with a `float64` or a nested map can trap (`strconv` or `fmtsort` frames in the backtrace). Several examples use `encoding/json` and pass; treat `SafeMarshal` as the safe default, and read-side helpers (`WasmJSONExtractStr`, `WasmJSONExtractInt`, `WasmJSONFindArray`, `WasmJSONSplitArray`) as the allocation-free option.
- Never pass `NaN` or `Inf` to a marshaler: guard divisions and clamp with a `safeFloat` helper.
- Do not import `regexp` (traps at runtime) and do not format maps with `fmt` verbs (`%v`). Prefer `strconv` over `fmt.Sprintf`.
- Avoid allocating slices inside hot loops and very large struct slices inside `map[string]any`; reuse buffers and keep per-call work small.
- Passing `[]string` to a `list<string>` import needs the SDK helper (for example `host.Outbox().Dispatch`); do not pass a JSON string.
- State: embed `plexspaces.BaseActor` and run `plexspaces-statefile` before `tinygo build` (every example's `build.sh` does). It generates `MarshalStateWASM` and `UnmarshalStateWASM` from exported struct fields (saved by their `json` tag; `json:"-"` skips one). Unsupported field types (channels, funcs, `sync.Mutex`, maps with non-string keys) stop generation and name the field.
- Shard replies: `host.ScatterGather` returns one map per shard whose reply is a JSON string inside; use `plexspaces.ShardResponseBody(entry)` to get it as a map.
- A TinyGo backtrace lists frames from lowest address; the last frame is your function. Binary-search by adding early returns.

### Python rules

- Python 3.12 is recommended; newer versions (3.14) had runtime memory bugs in componentize-py (`*_dealloc` traps), seen with `hashlib`, complex `json.dumps` returns and helper-function calls. If you hit one, avoid those calls and see `examples/python/README.md` and `examples/python/apps/feature_flags`. This is unverified on current builds.
- The component bundles the Python runtime, so files are tens of MB and the first spawn is slower (see [wasm-performance](wasm-performance.md)).

### TypeScript rules

- Always `--disable all` with `jco componentize`.
- The SDK serializes iteratively to avoid WASM recursion limits; keep payloads shallow.

---

## 8. Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| `wasm trap: all fuel consumed` | Message too heavy or debug build | Release build, smaller work per message, or raise `max_fuel` |
| Trap with `unreachable` and TinyGo frames | `NaN` or `Inf`, nested maps through raw `json.Marshal`, `regexp` | See TinyGo rules |
| `Actor not found` (`code 5`) | Wrong id order in the URL or app not deployed on that node | Use `name:Type`; deploy to every node ([wasm-deployment](wasm-deployment.md#multi-node-deployment)) |
| `No spec for behavior class ... matches role` | Several child specs share one `actor_type` | Pass the `role`, or give each its own type |
| Fields reset after a restart | No durability facet, or Go state hooks missing | Add the `durability` facet; run `plexspaces-statefile` |
| `exceeded max_execution_time` | Guest blocked in a host call | Shorter ask timeouts or a larger limit |
| Deploy returns `400` | Bad `app-config.toml` key or id | The error names the key; see the keys table |
| Replies look nested (`{"actor_id", "payload": {...}}`) | The gateway wraps replies | Read `payload`; it may itself be a JSON string |

---

## 9. References

- [wasm-deployment](wasm-deployment.md): build, package, deploy, undeploy, config, multi-node.
- [wit-design](wit-design.md): every WIT file and interface.
- [sdk](sdk.md): Rust SDK and the cross-language helpers.
- [wasm-performance](wasm-performance.md): measured spawn, memory and latency.
- [actor-system](actor-system.md), [durability](durability.md), [security](security.md), [examples](../examples/README.md).
- SDK READMEs: [go](../sdks/go/README.md), [python](../sdks/python/README.md), [typescript](../sdks/typescript/README.md).
