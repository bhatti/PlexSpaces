# PlexSpaces SDKs

PlexSpaces provides language-specific SDKs for building actors with minimal boilerplate. The SDKs are inspired by industry-leading frameworks like [Ray](https://docs.ray.io/en/latest/ray-core/api/doc/ray.remote.html), [Temporal](https://docs.temporal.io/), and [Orleans](https://learn.microsoft.com/en-us/dotnet/orleans/).

## SDK Architecture

The SDK is a **thin decorator layer** over the core framework crates. Core functionality -- actor registry, message routing, supervision, and state management -- lives in the main crates (`crates/actor`, which includes the behaviors, and `crates/services`). The SDK simplifies the developer experience by removing boilerplate: decorators like `@actor` and `@handler` generate the WIT interface glue, state serialization, and message dispatch that you would otherwise write by hand. This means the SDK adds no new runtime capabilities; it is purely a developer ergonomics layer that compiles down to the same WIT exports the framework already expects.

**Design Principles**:
- **Core Functionality**: All business logic and framework capabilities are in main crates
- **SDK as Decorator**: SDK provides annotations and helpers to reduce boilerplate
- **WASM Support**: SDK provides WASM wrappers for integration without RPC
- **gRPC APIs**: Can be built separately for remote access
- **No Duplication**: SDK doesn't reimplement core functionality, only simplifies usage

Across languages, the authoring vocabulary is shared deliberately: `actor`, `gen_server_actor`, `event_actor`, `fsm_actor`, `workflow_actor`, plus `handler`, `init_handler`, `run_handler`, `signal_handler`, and `query_handler`. Rust exposes these as macros, Python and TypeScript as decorators, and Go as typed definition helpers.

## Available SDKs

| Language | Status | Published | Build Target |
|----------|--------|-----------|--------------|
| **Python** | ✅ Available | [PyPI: plexspaces](https://pypi.org/project/plexspaces/) | WASM actors (componentize-py) |
| **TypeScript** | ✅ Available | [npm: @plexspaces/sdk](https://www.npmjs.com/package/@plexspaces/sdk) | WASM actors (jco componentize) |
| **Rust** | ✅ Available | [git: bhatti/PlexSpaces](https://github.com/bhatti/PlexSpaces/tags) | Native (embedded) + WASM actors |
| **Go** | ✅ Available | [git: bhatti/PlexSpaces](https://github.com/bhatti/PlexSpaces/tags) | WASM actors (TinyGo) |

## Installing SDKs

All SDKs are published and can be consumed from outside this repository — no local checkout required.

### Python

```bash
pip install "plexspaces~=0.1"
pip install "componentize-py>=0.12"   # required to build WASM
```

### TypeScript / Node

```bash
npm install @plexspaces/sdk
```

`package.json` (version-pinned):

```json
{
  "dependencies": {
    "@plexspaces/sdk": "^0.1.0"
  }
}
```

### Rust (git dependency)

Rust crates are published via git tags. Add to `Cargo.toml`:

```toml
# WASM app (no std, no native features)
plexspaces-sdk   = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3", default-features = false }
plexspaces-proto = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3", default-features = false }

# Embedded / native binary (full features)
plexspaces-sdk  = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3", features = ["native"] }
plexspaces-node = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3" }
```

See [GitHub tags](https://github.com/bhatti/PlexSpaces/tags) for the latest release.

### Go

Add to `go.mod` (requires TinyGo for WASM builds):

```
require github.com/bhatti/PlexSpaces/sdks/go v0.1.3
```

Or run:

```bash
go get github.com/bhatti/PlexSpaces/sdks/go@v0.1.3
```

The Go module tag format is `sdks/go/vX.Y.Z`. See [GitHub tags](https://github.com/bhatti/PlexSpaces/tags) for the latest `sdks/go/...` tag.

### Proto generation and typed SDK models

Contracts live under `proto/`. **`make proto`** regenerates **Rust** (prost/tonic via `buf`) **and** polyglot SDK outputs (Python, TypeScript, Go). Use **`make proto-install-deps`** once to install local plugins (`betterproto` in a Python venv, `ts-proto`, `protoc-gen-go`). Set **`VENV_PATH`** if the venv is not `~/venv`.

| Target | Purpose |
|--------|---------|
| `make proto` | Rust + Python + TypeScript + Go (full pipeline) |
| `make proto-buf` | Rust only |
| `make proto-polyglot` | Python + TypeScript + Go only (`buf.gen.python.yaml`, `buf.gen.typescript.yaml`, `buf.gen.go.yaml`) |

Generated code is **checked in** (same idea as `crates/proto/src/generated/`): e.g. `sdks/python/plexspaces/generated/`, `sdks/typescript/src/generated/proto/`, `sdks/go/plexspaces/proto/`.

- **Python**: Optional betterproto models; `workflow` imports `RetryConfig` from generated modules when present, with a small dataclass fallback for WASM guests that do not bundle `generated/`.
- **TypeScript**: `src/proto.ts` re-exports selected proto types for callers; the WIT JSON boundary at runtime is unchanged.
- **Go**: `HostError.ParseErrorDetail()` parses structured JSON from host errors into `ErrorDetail` when the payload is JSON.

### Virtual actor type registration (SDK parity)

For native Rust, **`spawn_with_facets`** calls **`register_virtual_actor_type_consistent`** so virtual actor metadata (including all facet configs) is registered for reactivation. WASM application deploy does the same from `app-config.toml` / child specs. **`VirtualActorManager::get_virtual_actor_type`** returns type-level metadata; it **persists** when an instance is deactivated (vacation) and is removed when the application is **undeployed**.

### Event actors as the channel abstraction

For application code, prefer **`event_actor`** as the primary abstraction for channel-style workloads:

- Use `event_actor` plus `handler(..., "cast")` for fire-and-forget event handling.
- Use directed messaging for point-to-point delivery: `host.send(...)` in Python and TypeScript, `host.Send(...)` in Go, and the native actor APIs in Rust.
- Use process-group broadcast for publish-style fan-out: `host.process_groups.broadcast(...)` in Python, `host.processGroups.broadcast(...)` in TypeScript, and `host.PG().Broadcast(...)` in Go.
- Keep queue/topic implementation details in framework services and host bindings. SDKs should present event-oriented APIs rather than separate business-logic implementations of channels.

### Cross-SDK consistency: TupleSpace and Process Groups

All language SDKs expose the same semantics for TupleSpace and process groups so that examples and docs can be translated 1:1.

**TupleSpace (list-in, list-out)** — Use a high-level helper so callers pass native lists and get native lists back; use `null`/`nil` in patterns for wildcards. Low-level string APIs remain for advanced use.

| Operation | Python | TypeScript | Go |
|-----------|--------|------------|-----|
| Write tuple | `host.ts.write([a, b, c])` | `host.ts.write([a, b, c])` | `host.TS().Write([]any{a, b, c})` |
| Take (destructive) | `host.ts.take(pattern)` → list or None | `host.ts.take(pattern)` → array or null | `host.TS().Take(pattern)` → ([]any, bool) |
| Read (non-destructive) | `host.ts.read(pattern)` → list or None | `host.ts.read(pattern)` → array or null | `host.TS().Read(pattern)` → ([]any, bool) |
| Read all | `host.ts.read_all(pattern)` → list of lists | `host.ts.readAll(pattern)` → array[] | `host.TS().ReadAll(pattern)` → [][]any |
| Wildcards | `None` in pattern | `null` in pattern | `nil` in pattern |

**Process group broadcast** — The host uses the `msg_type` argument for routing. Payload can be data-only (no need to put `op` or `msg_type` inside the payload).

| Language | API |
|----------|-----|
| Python | `host.process_groups.broadcast(group, "tasks_ready", {"ensemble_id": "e1", "num_tasks": 10})` |
| TypeScript | `host.processGroups.broadcast(group, "tasks_ready", { ensembleId: "e1", numTasks: 10 })` |
| Go | `host.PG().Broadcast(group, "tasks_ready", map[string]any{"ensemble_id": "e1", "num_tasks": 10})` |

**Rust**: Native (embedded) actors use `ActorContext::get_tuplespace()` and process group services from the node; WASM Rust actors use the same WIT host interface via `simple_actor::pg_first`.

### Cross-SDK consistency: Tier 1 Ergonomics Helpers

All language SDKs expose the following convenience helpers so that common patterns — finding a service actor, reading/writing structured KV data, and recording metrics — require no boilerplate.

#### `PG.First` / `pg_first` / `processGroups.first` / `first`

Return the first member of a named process group, or an error/null/None when the group is empty.

| Language | API |
|----------|-----|
| Python | `host.process_groups.first("svc:llm_router")` → `str \| None` |
| Python (strict) | `host.process_groups.first_or_raise("svc:llm_router")` → `str` or raises `RuntimeError` |
| TypeScript | `host.processGroups.first("svc:llm_router")` → `string \| null` |
| TypeScript (strict) | `host.processGroups.firstOrThrow("svc:llm_router")` → `string` |
| Go | `host.PG().First("svc:llm_router")` → `(string, error)` |
| Rust WASM | `pg_first("svc:llm_router")` → `Result<String, String>` |

```python
# Python — route to the first available LLM router
router_id = host.process_groups.first_or_raise("svc:llm_router")
host.send(router_id, "route", json.dumps({"prompt": prompt}))
```

#### `GetJSON` / `get_json` / `getJson` / `kv_get_json`

Retrieve a key from the KV store and deserialize it from JSON. Returns `None`/`null`/`Ok(None)` when the key is missing or the stored value is corrupt JSON.

| Language | API |
|----------|-----|
| Python | `host.kv.get_json(key)` → `Any \| None` |
| TypeScript | `host.kv.getJson<T>(key)` → `T \| null` |
| Go | `host.KV().GetJSON(key, &dest)` → `(bool, error)` (WASM builds decode only into `*string`/`*[]byte` (raw JSON) or a type with `UnmarshalJSON`) |
| Rust WASM | `kv_get_json::<T>(key)` → `Result<Option<T>, String>` |

#### `PutJSON` / `put_json` / `putJson` / `kv_put_json`

Serialize a value to JSON and store it under `key`. Raises/throws/returns an error on write failure.

| Language | API |
|----------|-----|
| Python | `host.kv.put_json(key, value)` |
| TypeScript | `host.kv.putJson(key, value)` |
| Go | `host.KV().PutJSON(key, value)` → `error` |
| Rust WASM | `kv_put_json(key, &value)` → `Result<(), String>` |

```go
// Go — store and retrieve a typed task record
type Task struct { Seq int `json:"seq"`; Kind string `json:"kind"` }
host.KV().PutJSON("task:pending:1", Task{Seq: 1, Kind: "summarize"})
var t Task
ok, _ := host.KV().GetJSON("task:pending:1", &t)
```

#### `IncrCounter` / `incr_counter` / `incrCounter`

Increment a single named application metric counter by 1. Errors are swallowed (metrics must not crash actors).

| Language | API |
|----------|-----|
| Python | `host.incr_counter(application_id, name)` |
| TypeScript | `host.incrCounter(applicationId, name)` |
| Go | `b.IncrCounter(host, name)` (on `*BaseActor`) |
| Rust WASM | `incr_counter(application_id, name)` |

#### `IncrCounters` / `incr_counters` / `incrCounters`

Increment one or more named counters in a single host call. `message_count` is set to the number of distinct counter names.

| Language | API |
|----------|-----|
| Python | `host.incr_counters(application_id, {"cache_hits": 5, "cache_misses": 2})` |
| TypeScript | `host.incrCounters(applicationId, { cacheHits: 5, cacheMisses: 2 })` |
| Go | `b.IncrCounters(host, map[string]int{"cache_hits": 5, "cache_misses": 2})` |
| Rust WASM | `incr_counters(application_id, &[("cache_hits", 5), ("cache_misses", 2)])` |

### Cross-SDK consistency: Channel

`Channel` is the host-provided queue and pub/sub primitive. It exposes two patterns over the same named channel:

- **Queue (point-to-point)** — `Send` / `Receive` / `Ack` / `Nack`. One consumer receives each message; unacked messages are redelivered.
- **Pub/sub (fan-out)** — `Publish` / `Subscribe` / `Unsubscribe`. All active subscribers receive each message.

The `ctx` parameter is accepted for ABI stability and ignored by the host: the actor's own tenant
and namespace always apply, so a guest cannot choose another scope.

| Operation | Python | Go |
|-----------|--------|----|
| Enqueue | `host.channel.send(ctx, name, msg_type, payload)` → `str` | `host.Ch().Send(ctx, name, msgType, payload)` → `(string, error)` |
| Dequeue | `host.channel.receive(ctx, name, timeout_ms)` → `dict \| None` | `host.Ch().Receive(ctx, name, timeoutMs)` → `(map, bool, error)` |
| Ack | `host.channel.ack(ctx, name, msg_id)` (unsupported: raises) | `host.Ch().Ack(ctx, name, msgID)` (unsupported: returns an error) |
| Nack | `host.channel.nack(ctx, name, msg_id, requeue)` (unsupported: raises) | `host.Ch().Nack(ctx, name, msgID, requeue)` (unsupported: returns an error) |
| Publish | `host.channel.publish(ctx, name, msg_type, payload)` → `str` | `host.Ch().Publish(ctx, name, msgType, payload)` → `(string, error)` |
| Subscribe | `host.channel.subscribe(ctx, name, filter)` (unsupported: raises) | `host.Ch().Subscribe(ctx, name, filter)` (unsupported: returns an error) |
| Unsubscribe | `host.channel.unsubscribe(subscription_id)` (unsupported) | `host.Ch().Unsubscribe(subscriptionID)` (unsupported) |
| Depth | `host.channel.depth(ctx, name)` → `int` | `host.Ch().Depth(ctx, name)` → `(uint64, error)` |

```go
// Go — task queue producer / consumer pattern
ctx := `{"tenant_id":"t1","namespace":"app"}`

// Producer: enqueue a task
msgID, err := host.Ch().Send(ctx, "tasks:analyze", "analyze", map[string]any{
    "doc_id": "d42",
    "model":  "summarizer",
})

// Consumer: dequeue and process. Receive consumes the message (at-most-once); Ack and Nack
// are not supported and return an error.
msg, ok, err := host.Ch().Receive(ctx, "tasks:analyze", 5000)
if ok {
    // process msg["payload"] …
}
```

```python
# Python — pub/sub fan-out to multiple subscribers
ctx = '{"tenant_id":"t1","namespace":"app"}'
host.channel.publish(ctx, "events:agent", "agent_chat", {"session": sid})
```

Channels are auto-created on first use; explicit `Create` is only needed to set capacity or TTL limits.

### Cross-SDK consistency: EventLog

`EventLog` is a monotonic, append-only, two-cursor log backed by the KV store. Embed it in actor state (it holds only a `watermark` integer) so it survives restarts. Multiple independent consumers each track their own read cursor in KV under `<prefix>cursor:<consumer_id>`.

**Append** — increments `watermark`, writes the entry as JSON to `<prefix>seq:<watermark>`. Rolls back `watermark` on KV write failure.

**Poll** — reads entries from `(cursor+1)..watermark` for a named consumer up to `limit`, then persists the new cursor. Returns `(events, new_cursor)`. Idempotent: a second call with the same consumer returns nothing new.

| Language | Embed | Append | Poll |
|----------|-------|--------|------|
| Python | `self.log = EventLog()` | `seq = self.log.append(host, "audit:", entry)` | `events, cur = self.log.poll(host, "audit:", "c1", limit=20)` |
| TypeScript | `log = new EventLog()` | `seq = this.log.append(host, "audit:", entry)` | `[events, cur] = this.log.poll(host, "audit:", "c1", 20)` |
| Go | `Log EventLog` (in state struct) | `seq, err := s.Log.Append(host, "audit:", entry)` | `events, cur, err := s.Log.Poll(host, "audit:", "c1", 20)` |
| Rust WASM | `log: EventLog` (in state struct, derive Serialize) | `let seq = state.log.append("audit:", &entry)?;` | `let (events, cur) = state.log.poll("audit:", "consumer-1", 20)?;` |

```python
# Python — audit log with two independent consumers
from plexspaces.host import EventLog

class MyActor:
    log: EventLog = state(default_factory=EventLog)

    @handler("record")
    def record(self, event: dict) -> dict:
        seq = self.log.append(host, "audit:", event)
        return {"seq": seq}

    @handler("poll_audit")
    def poll_audit(self, consumer_id: str) -> dict:
        events, cursor = self.log.poll(host, "audit:", consumer_id, limit=50)
        return {"events": events, "cursor": cursor}
```

```rust
// Rust WASM — EventLog embedded in actor state
use plexspaces_sdk::simple_actor::{EventLog, kv_put_json, kv_get_json};

#[derive(Serialize, Deserialize, Default)]
struct MyState {
    log: EventLog,
}

// append
let seq = state.log.append("audit:", &entry)?;

// poll (returns all new events since last call for this consumer)
let (events, new_cursor) = state.log.poll::<serde_json::Value>("audit:", "consumer-1", 20)?;
```

---

## Host Namespace APIs

The host API is organized into namespaces matching the WIT interfaces. Use the namespace accessor
objects as the primary API. The old flat methods (`host.kvGet`, `host.kv_get`, `host.alarmSet`,
etc.) remain available for backward compatibility but are **deprecated**.

### host.kv / host.KV() — Key-Value Storage

Equivalent to Cloudflare Durable Objects `this.state.storage` API.

| Python | Go | TypeScript | Description |
|---|---|---|---|
| `host.kv.get(key)` | `host.KV().Get(key)` | `host.kv.get(key)` | Get value by key |
| `host.kv.put(key, val)` | `host.KV().Put(key, val)` | `host.kv.put(key, val)` | Put value |
| `host.kv.delete(key)` | `host.KV().Delete(key)` | `host.kv.delete(key)` | Delete key |
| `host.kv.list(prefix)` | `host.KV().List(prefix)` | `host.kv.list(prefix)` | List keys |
| `host.kv.put_with_ttl(k,v,ttl)` | `host.KV().PutWithTTL(k,v,ttl)` | `host.kv.putWithTtl(k,v,ttl)` | Put with TTL |
| `host.kv.get_ttl(key)` | `host.KV().GetTTL(key)` | `host.kv.getTtl(key)` | Get remaining TTL |
| `host.kv.cas(key,exp,new)` | `host.KV().CAS(key,exp,new)` | `host.kv.cas(key,exp,new)` | Compare-and-swap |
| `host.kv.increment(key,n)` | `host.KV().Increment(key,n)` | `host.kv.increment(key,n)` | Atomic increment |
| `host.kv.multi_get(keys)` | `host.KV().MultiGet(keys)` | `host.kv.multiGet(keys)` | Batch read |
| `host.kv.multi_put(entries)` | `host.KV().MultiPut(entries)` | `host.kv.multiPut(entries)` | Batch write |

### host.alarm / host.Alarm() — Durable Alarms

Equivalent to Cloudflare Durable Objects `this.state.storage.setAlarm()` API.

| Python | Go | TypeScript | Cloudflare equivalent |
|---|---|---|---|
| `host.alarm.set(ts_ms)` | `host.Alarm().Set(ts_ms)` | `host.alarm.set(ts_ms)` | `this.state.storage.setAlarm(ts)` |
| `host.alarm.set_in(delay_ms)` | `host.Alarm().SetIn(delay_ms)` | `host.alarm.setIn(delay_ms)` | `this.state.storage.setAlarm(Date.now()+delay)` |
| `host.alarm.get()` | `host.Alarm().Get()` | `host.alarm.get()` | `this.state.storage.getAlarm()` |
| `host.alarm.delete()` | `host.Alarm().Delete()` | `host.alarm.delete()` | `this.state.storage.deleteAlarm()` |

When the alarm fires, the runtime delivers a `"__alarm__"` message to the actor's `handle()` function.

### host.durability / host.Durability() — Event log and replay-safe side effects

The actor's own durable event log and memoized side effects (WIT `host-durability`). The calls exist only when the application declares the `durability` facet (otherwise `not-configured`). A guest sees only its own actor's log; it never touches the facet's journal or checkpoints. Semantics, limits and rejected alternatives: [Durability: guest event log and side effects](durability.md#guest-event-log-and-side-effects-host-durability).

| Python | Go | TypeScript | Rust (free functions) |
|---|---|---|---|
| `host.durability.journal_append(type, data)` | `host.Durability().Append(type, data)` | `host.durability.append(type, data)` | `journal_append` |
| `host.durability.journal_append_batch(events)` | `host.Durability().AppendBatch(events)` | `host.durability.appendBatch(events)` | `journal_append_batch` |
| `host.durability.journal_read(from, limit)` | `host.Durability().Read(from, limit)` | `host.durability.read(from, limit)` | `journal_read` |
| `host.durability.journal_last_sequence()` | `host.Durability().LastSequence()` | `host.durability.lastSequence()` | `journal_last_sequence` |
| `host.durability.journal_compact(through)` | `host.Durability().Compact(through)` | `host.durability.compact(through)` | `journal_compact` |
| `host.durability.is_replaying()` | `host.Durability().IsReplaying()` | `host.durability.isReplaying()` | `is_replaying` |
| `host.durability.run_side_effect(name, fn)` | `host.Durability().RunSideEffect(name, fn)` | `host.durability.runSideEffect(name, fn)` | `run_side_effect` |

`run_side_effect` runs `fn` once: after a crash the journaled result (or failure) is returned and `fn` is not run again. It is built on the thin `side_effect_lookup` / `side_effect_record` / `side_effect_record_failure` calls. Host errors keep their stable prefix (`not-configured`, `invalid-argument`, `limit-exceeded`, `conflict`, `storage`, `side-effect-failed`, `side-effect-diverged`). Example: [durable_journal](../examples/go/apps/durable_journal/README.md).

### host.ts / host.TS() — TupleSpace (Linda model)

No Cloudflare equivalent. Unique PlexSpaces feature for Linda-model coordination.

| Python | Go | TypeScript | Description |
|---|---|---|---|
| `host.ts.write(tuple)` | `host.TS().Write(tuple)` | `host.ts.write(tuple)` | Write a tuple |
| `host.ts.take(pattern)` | `host.TS().Take(pattern)` | `host.ts.take(pattern)` | Take one match (destructive) |
| `host.ts.read(pattern)` | `host.TS().Read(pattern)` | `host.ts.read(pattern)` | Read one match (non-destructive) |
| `host.ts.read_all(pattern)` | `host.TS().ReadAll(pattern)` | `host.ts.readAll(pattern)` | Read all matches |

### host.locks / host.Locks() — Distributed Locks

No Cloudflare equivalent.

| Python | Go | TypeScript | Description |
|---|---|---|---|
| `host.locks.acquire(holder_id, lock_name, lease_duration_secs, timeout_ms)` (new `LockClient`) | `host.Locks().Acquire(...)` | `host.locks.acquire(holderId, lockName, leaseSecs, timeoutMs)` (new `LockClient` class) | Acquire a distributed lock |
| `host.locks.release(lock_id, holder_id, lock_version)` | `host.Locks().Release(...)` | `host.locks.release(lockId, holderId, lockVersion)` | Release a lock |
| `host.locks.renew(lock_id,tenant,ns,holder,version,lease)` | `host.Locks().Renew(...)` | `host.locks.renew(...)` | Renew lock lease |

### host.blob / host.Blob() — Blob/Object Storage

No direct Cloudflare equivalent (D1 is different).

| Python | Go | TypeScript | Description |
|---|---|---|---|
| `host.blob.upload(name, data, content_type)` (new `BlobClient`) | `host.Blob().Upload(path,data,ct)` | `host.blob.upload(name, data, contentType)` (new `BlobClient` class) | Upload blob bytes |
| `host.blob.download(path)` | `host.Blob().Download(path)` | `host.blob.download(path)` | Download blob bytes |
| `host.blob.delete(path)` | `host.Blob().Delete(path)` | `host.blob.delete(path)` | Delete blob |
| `host.blob.list(prefix)` | `host.Blob().List(prefix)` | `host.blob.list(prefix)` | List blobs by prefix |

### host.http / host.HTTP() — Outbound HTTP

Equivalent to Cloudflare `env.AI.run(...)` or any env binding fetch.

| Python | Go | TypeScript | Description |
|---|---|---|---|
| `host.http.fetch(link_name, method, path, body)` (new `ServiceHttpClient` property `host.http`) | `host.HTTP().Fetch(request)` | `host.http.fetch(linkName, method, path, body)` (new `ServiceHttpClient` property) | Outbound HTTP request |

### host.process_groups / host.PG() — Process Groups

| Python | Go | TypeScript | Description |
|---|---|---|---|
| `host.process_groups.join(group)` | `host.PG().Join(group)` | `host.processGroups.join(group)` | Join a process group |
| `host.process_groups.leave(group)` | `host.PG().Leave(group)` | `host.processGroups.leave(group)` | Leave a process group |
| `host.process_groups.broadcast(group,type,payload)` | `host.PG().Broadcast(group,type,payload)` | `host.processGroups.broadcast(group,type,payload)` | Broadcast to all members |
| `host.process_groups.members(group)` | `host.PG().Members(group)` | `host.processGroups.members(group)` | Get member IDs |
| `host.process_groups.first(group)` | `host.PG().First(group)` | `host.processGroups.first(group)` | First member or None/null |

**Background tasks.** `host-tasks` (`task-submit(queue, method, payload, idempotency-key, delay-ms)`, `task-get`, `task-cancel`) is part of `actor-world`: a guest submits to a queue configured in `runtime.tasks` in its own tenant and namespace and reads back an encoded `TaskRecord`; a node without task queues answers `background tasks are not enabled on this node`. The Rust embedded SDK has `TaskClient`; the guest SDKs wrap `host-tasks` as `host.tasks` (Python: `submit(queue, method, payload, idempotency_key=, delay_ms=)`, `get`, `cancel`), `host.Tasks()` (Go: `Submit(queue, method, payload, SubmitOptions{})`, `Get`, `Cancel`) and `host.tasks` (TypeScript: `submit(queue, method, payload, {idempotencyKey, delayMs})`, `get`, `cancel`). `get` returns the decoded record (status, attempts, result); host errors keep the host's text. The guest wrappers' mock hosts keep submitted tasks PENDING, since nothing runs them under test. See [Detailed design](detailed-design.md#background-tasks).

**Outbox.** `outbox_dispatch` tries the direct send first. When that gives up and the node runs an outbox (`runtime.outbox`), the message is stored for relayed, at-least-once delivery and counted as `queued` next to `accepted` and `rejected`; without an outbox it is `rejected`, never silently lost.

**Note:** `host-pool` and `host-shard` operations are currently accessible via flat methods on `Host` (e.g., `host.PoolCheckout(...)` in Go). Namespace accessor objects (`host.pool`, `host.shard`) will be added in a future release.

### Still available (deprecated)

The old flat methods remain for backward compatibility but are deprecated. Prefer namespace accessors for new code.

| Deprecated (Python) | Deprecated (Go) | Deprecated (TypeScript) | Use instead |
|---|---|---|---|
| `host.kv_get(key)` | `host.KVGet(key)` | `host.kvGet(key)` | `host.kv.get` / `host.KV().Get` / `host.kv.get` |
| `host.kv_put(key,val)` | `host.KVPut(key,val)` | `host.kvPut(key,val)` | `host.kv.put` / `host.KV().Put` / `host.kv.put` |
| `host.alarm_set(ts_ms)` | `host.AlarmSet(ts_ms)` | `host.alarmSet(ts_ms)` | `host.alarm.set` / `host.Alarm().Set` / `host.alarm.set` |
| `host.alarm_get()` | `host.AlarmGet()` | `host.alarmGet()` | `host.alarm.get` / `host.Alarm().Get` / `host.alarm.get` |
| `host.alarm_delete()` | `host.AlarmDelete()` | `host.alarmDelete()` | `host.alarm.delete` / `host.Alarm().Delete` / `host.alarm.delete` |
| `host.lock_acquire(...)` | `host.LockAcquire(...)` | `host.lockAcquire(...)` | `host.locks.acquire` / `host.Locks().Acquire` / `host.locks.acquire` |
| `host.blob_upload(...)` | `host.BlobUpload(...)` | `host.blobUpload(...)` | `host.blob.upload` / `host.Blob().Upload` / `host.blob.upload` |

---

## Python SDK

### Installation

```bash
# From PyPI (recommended)
pip install "plexspaces~=0.1"
pip install "componentize-py>=0.12"   # required to build WASM

# From source (development / contributing)
cd sdks/python
pip install -e ".[dev]"
```

### Quick Start

**1. Write your actor (no boilerplate!)**

```python
# bank_account.py
from plexspaces import actor, state, handler

@actor
class BankAccount:
    balance: int = state(default=0)
    account_id: str = state(default="")
    
    @handler("deposit")
    def deposit(self, amount: int) -> dict:
        self.balance += amount
        return {"balance": self.balance}
    
    @handler("withdraw")
    def withdraw(self, amount: int) -> dict:
        if amount > self.balance:
            return {"error": "insufficient_funds"}
        self.balance -= amount
        return {"balance": self.balance}
    
    @handler("balance", "get")
    def get_balance(self) -> dict:
        return {"balance": self.balance}
```

**2. Build to WASM**

```bash
plexspaces-py build bank_account.py -o bank_account_actor.wasm
```

**3. Deploy**

```bash
# The upload is a zip: the .wasm at the top level plus an optional app-config.toml.
# With auth enabled add: -H "Authorization: Bearer $TOKEN"
zip -j bank_account.zip bank_account_actor.wasm app-config.toml
curl -X POST http://localhost:8094/api/v1/applications/deploy \
  -F "application_id=bank-account" \
  -F "version=1.0.0" \
  -F "app_file=@bank_account.zip"
```

### Actor ID Format

All actors use the standardized format: `{id}//{actor_type}::{namespace}@{node_id}`
Client code should usually pass only the actor name to builder and SDK spawn helpers; the runtime constructs this canonical ID.

**Components**:
- `id`: Base actor identifier (can be ULID, client-provided, or empty)
- `actor_type`: Actor type from proto (required, e.g., "read-state-tracker", "GenServer")
- `namespace`: Optional namespace for multi-tenancy (required for WASM deployment)
- `node_id`: Node identifier (required)

**Delimiters**:
- `//`: Separates base ID from actor_type
- `::`: Separates actor_type from namespace
- `@`: Separates namespace from node_id

**Examples**:
- `user-123//read-state-tracker::orbit-read-state-ts@node-1` (full format)
- `account-alice//account::default@node-abc123`

**Internal Structured Form**:
```rust
use plexspaces_actor::ActorId;

let actor_id = ActorId::new(
    "user-123",
    "read-state-tracker",
    "orbit-read-state-ts",
    "node-1",
)?;
```

Client code should usually provide only the actor name or logical key and let the framework build the structured actor ID. The canonical string form is primarily for storage, routing boundaries, observability, and inter-node APIs.

### API Reference

#### Decorators

| Decorator | Description | Example |
|-----------|-------------|---------|
| `@actor` | Define a PlexSpaces actor class (GenServer) | `@actor class MyActor:` |
| `@actor(facets=[...])` | Actor with facet declaration | `@actor(facets=["durability"]) class DurableActor:` |
| `@event_actor` | Event-handler (GenEvent): fire-and-forget, no request-reply; ideal for channel-style consumers | `@event_actor class AuditLog:` |
| `@fsm_actor` | FSM actor (GenStateMachine): stateful transitions | `@fsm_actor class OrderFSM:` |
| `@fsm_actor(states=[...], initial="...")` | FSM actor with explicit state list and initial state | `@fsm_actor(states=["idle","running","done"], initial="idle") class OrderFSM:` |
| `@gen_server_actor` | Explicit GenServer (same as `@actor`) | `@gen_server_actor class Worker:` |
| `@workflow_actor` | Workflow/orchestration actor | `@workflow_actor class Pipeline:` |
| `@workflow_actor` + `AgentLoop` | Agent loop: OODA + trajectory + token budget (see `AgentLoop` below) | `@workflow_actor class ResearchAgent:` |
| `@handler(*msg_types)` | Route messages to this method | `@handler("deposit")` |
| `state(default=None, default_factory=None)` | Define persistent state field | `balance: int = state(default=0)` |
| `@init_handler` | Custom initialization handler | `@init_handler def on_init(self, config):` |
| `@run_handler` / `@signal_handler` / `@query_handler` | Workflow run, signal, and query entrypoints | `@signal_handler("cancel")` |

#### Behavior Types

All behavior decorators support an optional `facets` parameter:

| Decorator | Behavior | Use Case | Invocation |
|-----------|----------|----------|------------|
| `@actor` | GenServer | Request-reply actors (default) | Auto `call` |
| `@gen_server_actor` | GenServer | Explicit GenServer | Auto `call` |
| `@event_actor` | GenEvent | Fire-and-forget event handlers | `cast` |
| `@fsm_actor` | GenStateMachine | State machine workflows | Auto `call` |
| `@workflow_actor` | Workflow | Long-running orchestrations | Auto `call` |
**`AgentLoop` — Standalone Agent Harness Utility**

`AgentLoop` is a **plain class** (no class injection, no decorator magic) that provides structured step tracking, token budget enforcement, and suspend/resume helpers for agent harness workflows. Use it with `@workflow_actor` for durable agent execution.

```python
from plexspaces import workflow_actor, state, init_handler, run_handler, host
from plexspaces import AgentLoop, AgentStepKind, AgentConfig

@workflow_actor
class ResearchAgent:
    task: str = state(default="")

    @run_handler
    def run(self, task: str = "") -> dict:
        self.task = task
        config = AgentConfig(max_iterations=10, token_budget=4096)
        loop = AgentLoop(actor_id=host.actor_id(), config=config)

        while not loop.iteration_limit_reached() and not loop.budget_exceeded():
            obs    = loop.observe({"task": self.task})
            plan   = loop.orient(obs)
            action = loop.decide(plan)
            result = loop.act(action)
            loop.increment_iteration()
            if result.get("done"):
                break

        trajectory = loop.finalize_trajectory("completed", "task done")
        return trajectory.to_dict()
```

**`AgentLoop` methods** (Python SDK — same API across all SDKs):

| Method | Description |
|--------|-------------|
| `observe(input)` | Record an OBSERVE step |
| `orient(input)` | Record an ORIENT step |
| `decide(input)` | Record a DECIDE step |
| `act(input)` | Record an ACT step |
| `tool_call(name, args, result, started_at_ms)` | Record a TOOL_CALL step |
| `suspend(reason)` | Mark trajectory as SUSPEND |
| `budget_exceeded()` | True if tokens ≥ token_budget |
| `iteration_limit_reached()` | True if iterations ≥ max_iterations |
| `increment_iteration()` | Call once per OODA cycle (not per step) |
| `finalize_trajectory(outcome, detail)` | Close and return the `AgentTrajectory` |
| `get_trajectory()` | Return current in-progress trajectory |

**For execution tracing at the framework level**, use `ExecutionTraceFacet` (priority 85) via `facets = ["execution_trace"]` in app-config.toml — it records every method call automatically without any actor code changes.

**GenServer Auto-Invocation**: When using `@actor` or `@gen_server_actor`, request-reply handlers use call semantics automatically. You don't need to specify that explicitly:

```python
@gen_server_actor
class PaymentHandler:
    @handler("process_payment")  # Automatically uses call semantics
    def process_payment(self, amount: int) -> dict:
        return {"status": "ok", "amount": amount}
```

#### Facets

Facets declare what capabilities an actor expects. Use the `facets` parameter on any behavior decorator:

```python
@actor(facets=["durability"])
class DurableAccount:
    balance: int = state(default=0)

@fsm_actor(states=["idle", "processing", "done", "error"], initial="idle",
           facets=["durability", "registry"])
class OrderWorkflow:
    fsm_state: str = state(default="idle")  # auto-initialised from initial= if omitted
```

| Facet | WASM Behavior | Rust Behavior |
|-------|---------------|---------------|
| `durability` | `DurabilityFacet` with `get_state` / `set_state` adapter | `DurabilityFacet` attachment |
| `registry` | Service discovery via `RegistryFacet` in app-config | `RegistryFacet` attachment |

**WASM Durability**: WASM actors use the same `DurabilityFacet` lifecycle as native actors. The runtime automatically bridges the facet to the behavior's `get_state()` / `set_state()` implementation, so durable stop/reactivate restores the last checkpoint while non-durable stop/reactivate rebuilds from init-config. For full details, see [Durability: WASM Actor Durability](durability.md#wasm-actor-durability).

#### State Persistence

Fields decorated with `state()` are automatically:
- Serialized in `get_state()` (for checkpointing)
- Restored in `set_state()` (after restart)
- Persisted across actor restarts

```python
@actor
class Counter:
    count: int = state(default=0)           # Immutable default
    history: list = state(default_factory=list)  # Mutable default (use factory)
```

**State Serialization Safety (WASM JSON):** The SDK automatically handles float-to-string conversion for WASM JSON safety. When state is serialized via `get_state()`, the internal `_sanitize_payload_for_wasm` function converts float values to string representations to avoid JSON precision issues in WASM runtimes. When state is restored via `set_state()`, the `_desanitize_from_wasm` function converts them back. This is fully transparent to user code -- you read and write normal Python floats, and the SDK handles the round-trip safety automatically.

#### Message Handlers

Use `@handler()` to route messages to methods:

```python
@actor
class Calculator:
    @handler("add")
    def add(self, a: int, b: int) -> dict:
        return {"result": a + b}
    
    @handler("sub", "subtract")  # Multiple message types
    def subtract(self, a: int, b: int) -> dict:
        return {"result": a - b}
```

#### Host Functions

Access PlexSpaces capabilities via `host`:

```python
from plexspaces import actor, handler, host

@actor
class ChatRoom:
    @handler("send")
    def send_message(self, text: str) -> dict:
        # Log message
        host.info(f"Sending: {text}")
        
        # Broadcast to group
        host.process_groups.publish("chat-room", {"text": text})
        
        return {"status": "sent"}
```

| Function | Description |
|----------|-------------|
| **Messaging** | |
| `host.send(to, msg_type, payload)` | Send message to another actor (fire-and-forget) |
| `host.ask(to, msg_type, payload, timeout_ms)` | Request-reply: send and wait for response. Raises RuntimeError on timeout/error. |
| **Actor Identity** | |
| `host.self_id()` | Get own actor ID (e.g., `"account-alice"`) |
| **Actor Lifecycle** | |
| `host.spawn(module_ref, actor_id, init_config)` | Spawn a new actor. Returns spawned actor ID (auto-generated ULID if actor_id is empty). |
| `host.stop(actor_id)` | Stop an actor gracefully |
| **Linking & Monitoring (Erlang/OTP)** | |
| `host.link(actor_id)` | Bidirectional link: if either actor crashes, the other is notified |
| `host.unlink(actor_id)` | Remove a bidirectional link |
| `host.monitor(actor_id)` | Unidirectional monitor: receive DOWN notification when target exits. Returns monitor ref. |
| `host.demonitor(monitor_ref)` | Cancel a monitor |
| **Timers** | |
| `host.send_after(delay_ms, msg_type, payload)` | Send message to self after delay. Returns timer-id for tracking. |
| **Logging & Time** | |
| `host.log(level, message)` | Log a message |
| `host.info(message)` | Log info message |
| `host.debug(message)` | Log debug message |
| `host.warn(message)` | Log warning message |
| `host.error(message)` | Log error message |
| `host.now_ms()` | Get current timestamp (ms) |
| **Key-Value Storage** | |
| `host.kv.get(key)` | Get value bytes by key. SDKs decode protobuf or app-owned payloads from the returned bytes. |
| `host.kv.put(key, value)` | Store key-value bytes. SDKs typically encode/decode protobuf messages for shared models. |
| `host.kv.delete(key)` | Delete key. Returns success/error from the actor-world result. |
| `host.kv.list(prefix)` | List keys with prefix. Returns string keys. |
| `host.kv.put_with_ttl(key, value, ttl_seconds)` | Store key-value bytes with a TTL. Key expires after `ttl_seconds`. |
| `host.kv.get_ttl(key)` | Get remaining TTL in seconds. Returns 0 if no TTL or key not found. |
| `host.kv.cas(key, expected, new_value)` | Compare-and-swap: sets value only if current matches `expected`. Pass `None`/empty for `expected` when key must not exist. Returns bool. |
| `host.kv.increment(key, delta)` | Atomic increment by `delta`; creates key at `delta` if absent. Returns new value. |
| `host.kv.multi_get(keys)` | Fetch multiple keys in one call. Returns list of values (or `None` for missing). |
| `host.kv.multi_put(entries)` | Store multiple key-value pairs in one call. |
| **Durable Alarms** | |
| `host.alarm.set(timestamp_ms)` | Schedule a durable alarm at `timestamp_ms` (Unix ms). Replaces any existing alarm for this actor. When fired, delivers `"__alarm__"` message to `handle()`. |
| `host.alarm.set_in(delay_ms)` | Schedule alarm relative to now. Equivalent to `alarm.set(now_ms() + delay_ms)`. |
| `host.alarm.get()` | Returns the scheduled alarm timestamp (ms), or 0 if none. |
| `host.alarm.delete()` | Cancels the pending alarm (idempotent). |
| **TupleSpace** | |
| `host.ts.write(tuple)` | Write a tuple using protobuf `WriteRequest` / SDK tuple helpers. |
| `host.ts.read(pattern)` | Read one match (non-destructive) using protobuf `ReadRequest`. |
| `host.ts.take(pattern)` | Take one match (destructive) using protobuf `ReadRequest`. |
| `host.ts.read_all(pattern)` | Read all matches using protobuf tuple/pattern models. |
| **Distributed Locks** | |
| `host.locks.acquire(tenant_id, namespace, holder_id, lock_name, lease_secs, timeout_ms)` | Acquire lock. Returns the shared lock protobuf model. |
| `host.locks.release(lock_id, tenant_id, namespace, holder_id, lock_version)` | Release lock. Returns empty on success. |
| `host.locks.renew(lock_id, tenant_id, namespace, holder_id, lock_version, lease_secs)` | Renew lock lease. Returns the shared lock protobuf model. |
| **Blob Storage** | |
| `host.blob.upload(path, data, content_type)` | Upload blob bytes. Returns the stored blob id. |
| `host.blob.download(path)` | Download blob bytes. |
| `host.blob.delete(path)` | Delete blob. Returns success/error from the actor-world result. |
| `host.blob.list(prefix)` | List blob ids by prefix. |
| **Key-Value JSON helpers** | |
| `host.kv_get_json(key)` | Deserialize a JSON value from KV. Returns `None` if missing or corrupt. |
| `host.kv_put_json(key, value)` | Serialize a value to JSON and store it. Raises on write failure. |
| **Metrics helpers** | |
| `host.incr_counter(application_id, name)` | Increment a named counter by 1. Errors are swallowed. |
| `host.incr_counters(application_id, counters)` | Increment multiple counters: `{"cache_hits": 5, "cache_misses": 2}`. Errors are swallowed. |
| **Process Groups** | |
| `host.process_groups.join(group)` | Join a process group (uses self actor ID) |
| `host.process_groups.leave(group)` | Leave a process group |
| `host.process_groups.broadcast(group, msg_type, payload)` | Broadcast to all group members; `msg_type` is used for routing so payload can be data-only. |
| `host.process_groups.members(group)` | Get group member IDs |
| `host.process_groups.first(group)` | Return the first member of the group, or `None` if empty. |
| `host.process_groups.first_or_raise(group)` | Return the first member; raise `RuntimeError` if empty. |
| **EventLog** | |
| `EventLog()` | Monotonic append-only log backed by KV. Embed in actor state. |
| `log.append(host, prefix, entry)` | Append JSON entry; returns sequence number. Rolls back on KV failure. |
| `log.poll(host, prefix, consumer_id, limit)` | Return up to `limit` new events for a consumer; advances the consumer cursor. |
| **Channel (queue + pub/sub)** | |
| `host.channel.send(ctx, name, msg_type, payload)` | Enqueue (queue semantics). Returns message ID string. |
| `host.channel.send_with_options(ctx, name, msg_type, payload, delay_ms, ttl_ms, headers)` | Enqueue with delay, TTL, and custom headers. |
| `host.channel.receive(ctx, name, timeout_ms)` | Dequeue one message; the message is consumed (at-most-once). `timeout_ms = 0` polls without waiting. Returns `dict` or `None` on timeout. |
| `host.channel.ack(ctx, name, msg_id)` | Not supported: raises a `not-supported` error (receive already consumed the message). |
| `host.channel.nack(ctx, name, msg_id, requeue)` | Not supported: raises a `not-supported` error. |
| `host.channel.publish(ctx, name, msg_type, payload)` | Publish (pub/sub — all subscribers). Returns message ID. |
| `host.channel.subscribe(ctx, name, filter)` | Not supported: the guest ABI has no push delivery; poll with `receive`. |
| `host.channel.unsubscribe(subscription_id)` | Not supported (see `subscribe`). |
| `host.channel.depth(ctx, name)` | Return count of pending (unacked) messages. |
| **Elastic pool** | |
| `host.pool_checkout(pool_name, timeout_ms)` (Python) / `host.PoolCheckout` (Go) / `host.poolCheckout` (TS) | Checkout an actor from a named pool. Returns the shared `ActorHandle` protobuf model. |
| `host.pool_checkin(pool_name, actor_id, checkout_id, healthy)` | Checkin an actor to the pool. Use values from the handle returned by checkout. |
| `host.pool_get_metrics(pool_name)` | Get pool metrics as the shared `PoolMetrics` protobuf model. |
| **ShardGroup / Application Metrics** | |
| `host.create_shard_group(request)` | Create a shard group. Request uses proto field names such as `group_id`, `actor_type`, `shard_count`, and `placement`. |
| `host.bulk_update_shard_group(request)` | Bulk update shards. Request uses proto field names such as `group_id`, `updates`, `consistency_level`, `timeout_ms`, and `wait_for_responses`. |
| `host.map_shard_group(request)` | Map a query across shards. Request uses proto field names such as `group_id`, `query`, and `timeout_ms`. |
| `host.scatter_gather(request)` | Scatter/gather across shards. Request uses proto field names such as `group_id`, `query`, `aggregation`, `min_responses`, and `timeout_ms`. |
| `host.application_metrics_add(application_id, metrics)` | Merge a node-local application metrics delta using proto field names. |
| `host.application_get_status(application_id, node_id)` | Get application status and per-node metrics for a participating node. |

**Example**: [Parameter sweep (migrating_merlin)](../examples/python/apps/migrating_merlin/README.md) uses the pool API with tuple space (work queue) and fallback to process group; available in Python, Go, TypeScript, and Rust.

#### Ask Pattern (Request-Reply Between WASM Actors)

The `host.ask(to, msg_type, payload, timeout_ms)` function enables synchronous request-reply communication between WASM actors. Unlike `host.send()` (fire-and-forget), `host.ask()` blocks the caller until a response is received or the timeout expires.

```python
import json
from plexspaces import actor, handler, host, state

@actor
class TrainingWorker:
    worker_id: str = state(default="")

    @handler("train_step")
    def train_step(self) -> dict:
        # Request current weights from the parameter server
        result = host.ask(
            "parameter-server:ml-training",  # target actor (name:namespace)
            "get_weights",                    # message type
            json.dumps({"worker_id": self.worker_id}),  # payload
            5000                              # timeout in milliseconds
        )
        weights = json.loads(result)

        # ... perform training step with weights ...

        # Push gradient update (fire-and-forget)
        host.send("parameter-server:ml-training", "push_gradient",
                   json.dumps({"worker_id": self.worker_id, "gradient": [0.1, -0.2]}))

        return {"status": "step_complete"}
```

**Behavior:**
- Returns the response payload as a string on success.
- Raises `RuntimeError` if the target actor does not respond within `timeout_ms`.
- Raises `RuntimeError` if the target actor returns an error.
- The caller actor is blocked during the ask; other messages to it are queued.

#### Key-Value Storage (WASM)

WASM actors can persist data via the full keyvalue API including TTL, CAS, atomic increment, and batch reads/writes. Keys are scoped per actor. The node provides the shared SQL keyvalue store (SQLite by default; `runtime.keyvalue_provider` selects Redis or DynamoDB). See [WASM Deployment: Key-Value Storage](wasm-deployment.md#key-value-storage-wasm) and [Durable Alarms](wasm-deployment.md#durable-alarms-wasm).

#### TupleSpace (WASM)

WASM actors use **`host.ts`** for list-in, list-out TupleSpace coordination. Use `None` in patterns for wildcards:

```python
from plexspaces import actor, handler, host

@actor
class JobCoordinator:
    @handler("submit")
    def submit_job(self, job_id: str, tasks: list) -> dict:
        # Scatter: host.ts.write accepts Python list
        for i, task in enumerate(tasks):
            host.ts.write(["job", job_id, "task", i, task])
        return {"job_id": job_id, "tasks": len(tasks)}
    
    @handler("claim")
    def claim_task(self, job_id: str) -> dict:
        # Take one match; returns list or None
        t = host.ts.take(["job", job_id, "task", None, None])
        if t:
            return {"task_id": t[3], "data": t[4]}
        return {"task": None}
```

#### Blob Storage (WASM)

WASM actors can store binary data (images, documents, etc.) via S3-compatible blob storage:

```python
import base64
from plexspaces import actor, handler, host

@actor
class CdnCache:
    @handler("upload")
    def upload(self, path: str, data: str, content_type: str) -> dict:
        blob_id = host.blob.upload(path, data, content_type)
        if blob_id and blob_id.startswith("ERROR"):
            return {"error": blob_id}
        return {"status": "uploaded", "path": path}
    
    @handler("download")
    def download(self, path: str) -> dict:
        data = host.blob.download(path)
        if not data:
            return {"error": "not_found"}
        return {"data": data}  # base64-encoded
```

#### Distributed Locks (WASM)

WASM actors can use distributed locks for critical sections:

```python
from plexspaces import gen_server_actor, handler, host

@gen_server_actor
class PaymentHandler:
    @handler("refund")
    def process_refund(self, tx_id: str, amount: int) -> dict:
        lock_data = host.locks.acquire(self.actor_id, f"refund:{tx_id}", lease_duration_secs=30, timeout_ms=5000)
        if not lock_data or str(lock_data).startswith("ERROR"):
            return {"error": "lock_failed"}
        try:
            # Critical section - only one refund at a time
            return {"status": "refunded", "amount": amount}
        finally:
            host.locks.release(lock_data.lock_id, self.actor_id, lock_data.version)
```

### Local Blob Storage

The checked-in `release.yaml` used by [`scripts/server.sh`](../scripts/server.sh) uses the built-in local blob backend, so SDK examples can exercise blob APIs without extra services:

```yaml
runtime:
  blob:
    backend: local
    bucket: plexspaces-blobs
    endpoint: ""
    region: ""
    access_key_id: ""
    secret_access_key: ""
    use_ssl: false
    prefix: "/tmp/plexspaces-blobs"
```

### Embedded Object Store (Default S3-Compatible Backend)

The node auto-starts the embedded object store (`rustfs` binary) when no external endpoint is configured. No credentials or separate Docker container are required.

To override the binary used:
```bash
export EMBEDDED_OBJECT_STORE_BIN=/usr/local/bin/rustfs
```

To install `rustfs`:
```bash
cargo install rustfs
```

Configure in `release.yaml` (only needed to point at an external endpoint):

```yaml
runtime:
  blob:
    backend: embedded
    bucket: plexspaces-blobs
    endpoint: http://localhost:9000  # omit to use auto-started embedded store
    region: us-east-1
    use_ssl: false
    prefix: "/plexspaces"
```

### Low-Level WIT Actors versus the SDK

An actor can implement the WIT interface directly or use the SDK. Moving a directly written actor to the SDK replaces the boilerplate with annotations:

**Low-level WIT (150+ lines of boilerplate)**
```python
from wit_world import exports
from generated.bank_account_pb2 import AccountState, DepositRequest, DepositResponse

class Actor(exports.Actor):
    def __init__(self):
        self.state = AccountState()
    
    def handle(self, from_actor: str, msg_type: str, payload: bytes) -> bytes:
        request = DepositRequest()
        request.ParseFromString(payload)
        if msg_type == "deposit":
            self.state.balance += request.amount
            return DepositResponse(balance=self.state.balance).SerializeToString()
        raise ValueError(f"unknown operation: {msg_type}")
    
    def get_state(self) -> bytes:
        return self.state.SerializeToString()
    
    def set_state(self, state: bytes) -> None:
        self.state.ParseFromString(state)
```

**SDK (~20 lines)**
```python
from plexspaces import actor, state, handler

@actor
class BankAccount:
    balance: int = state(default=0)
    
    @handler("deposit")
    def deposit(self, amount: int) -> dict:
        self.balance += amount
        return {"balance": self.balance}
```

### Build Tool

The `plexspaces-py` CLI replaces manual `build.sh` scripts:

```bash
# Build single actor
plexspaces-py build myactor.py -o myactor.wasm

# Verbose output
plexspaces-py build myactor.py -v

# Custom WIT directory
plexspaces-py build myactor.py --wit-dir /path/to/wit
```

### Multi-Actor Modules

A single WASM module can contain multiple actor classes using the `ACTOR_ROLES` mapping. This allows you to deploy related actors together (e.g., a parameter server and its workers) while keeping them as separate logical actors.

```python
# ml_actors.py
import json
from plexspaces import actor, handler, host, state

@actor
class ParameterServer:
    weights: dict = state(default_factory=dict)

    @handler("get_weights")
    def get_weights(self, worker_id: str) -> dict:
        return {"weights": self.weights}

    @handler("push_gradient")
    def push_gradient(self, worker_id: str, gradient: list) -> dict:
        # Apply gradient update
        return {"status": "applied"}

@actor
class TrainingWorker:
    worker_id: str = state(default="")
    epoch: int = state(default=0)

    @handler("train_step")
    def train_step(self) -> dict:
        result = host.ask(
            "parameter-server:ml-training",
            "get_weights",
            GetWeightsRequest(worker_id=self.worker_id).SerializeToString(),
            5000,
        )
        # ... train ...
        return {"epoch": self.epoch}

# Map role names to actor classes
ACTOR_ROLES = {
    "parameter-server": ParameterServer,
    "training-worker": TrainingWorker,
}
```

When the WASM module is loaded, the runtime inspects `ACTOR_ROLES` to determine which actor class to instantiate based on the role specified at spawn time. Each role is an independent actor with its own state and message handlers, but they share the same WASM binary.

### HTTP Invocation with Timeout

When invoking actors via the HTTP API, you can specify a `timeout` query parameter for long-running operations. This is particularly useful for actors that perform expensive computation (e.g., ML training steps, data aggregation).

```bash
# Default timeout: 5 seconds (request-reply: /ask; add -H "Authorization: Bearer $TOKEN" when auth is enabled)
curl -X POST http://localhost:8094/api/v1/actors/default/my-actor/ask \
  -H "Content-Type: application/json" \
  -d '{"msg_type": "train", "payload": {"epochs": 10}}'

# Extended timeout: 30 seconds for long-running operations
curl -X POST "http://localhost:8094/api/v1/actors/default/my-actor/ask?timeout=30" \
  -H "Content-Type: application/json" \
  -d '{"msg_type": "train", "payload": {"epochs": 10}}'
```

| Parameter | Default | Max | Description |
|-----------|---------|-----|-------------|
| `timeout` | 5 seconds | 3600 seconds (1 hour) | How long the HTTP gateway waits for the actor response |

If the actor does not respond within the specified timeout, the HTTP API returns a `504 Gateway Timeout`. The actor itself continues running -- only the HTTP caller's wait is bounded.

### Leader-worker (multi-node)

Same API surface as Rust/TypeScript/Go. Use when driving multi-node from a Python script (entry node HTTP URL).

```python
from plexspaces import LeaderWorkerClient, list_worker_node_ids

# One-off list
node_ids = list_worker_node_ids("http://localhost:8091", page_size=100)

# Or use a client (required for spawn_actor_on_node)
client = LeaderWorkerClient("http://localhost:8091")
node_ids = client.list_worker_node_ids(cluster=None, page_size=100)
# Virtual actors: send to the canonical actor ID string (lazy); no ensure.
# Non-virtual: spawn on a specific node
actor_ref = client.spawn_actor_on_node(node_ids[0], "worker", "w-1")
```

---

## TypeScript SDK

The TypeScript SDK uses **inheritance** instead of decorators: extend `PlexSpacesActor<TState>` and implement `getDefaultState()` plus `on<Op>(payload)` handlers. The SDK owns actor-world protobuf encode/decode so TypeScript code stays aligned with the same contract used by Rust, Python, and Go.

### Installation

```bash
# From npm (recommended)
npm install @plexspaces/sdk

# From source (development / contributing)
cd sdks/typescript
npm install
npm run build
```

In an app `package.json`:

```json
{
  "dependencies": {
    "@plexspaces/sdk": "^0.1.0"
  }
}
```

### Quick Start

**1. Extend `PlexSpacesActor` and add handlers**

```ts
import { PlexSpacesActor } from "@plexspaces/sdk";

interface MyState { count: number; }

export class CounterActor extends PlexSpacesActor<MyState> {
  getDefaultState(): MyState { return { count: 0 }; }

  onIncrement(payload: Record<string, unknown>) {
    const amount = Number(payload.amount ?? 1);
    this.state.count += amount;
    return { count: this.state.count };
  }

  onGet() { return { count: this.state.count }; }
}

const instance = new CounterActor();
export const actor = {
  init: (c: string) => instance.init(c),
  handle: (from: string, msg: string, payload: string) => instance.handle(from, msg, payload),
  getState: () => instance.getState(),
  setState: (s: string) => instance.setState(s),
};
```

**2. Build to WASM**

- Compile: `tsc`
- Bundle actor + SDK into one ESM file (e.g. with esbuild)
- Build WASM: `jco componentize your-bundle.mjs --wit wit/plexspaces-actor -o actor.wasm --disable all`

The `--disable all` flag ensures the component only imports `plexspaces:actor/host` (no WASI), matching the PlexSpaces runtime linker.

**Note**: WIT TypeScript types are automatically generated by the SDK during build (`npm run build`). Client code doesn't need to generate or import these types - the SDK abstracts all WIT details away.

### API (TypeScript)

| API | Description |
|-----|-------------|
| `PlexSpacesActor<TState>` | Base class. `TState` is your state shape (plain object). |
| `getDefaultState(): TState` | Override to return initial state. |
| `onInit(config)` | Optional. Called from `init()` with parsed config. |
| `on<Op>(payload)` | Handler for message op (e.g. `onDeposit`, `onBalance`). The op is `payload.message_type`, else `payload.op`, else `payload.msg_type`, else the WIT message type; a method registered with `@handler("op")` wins over `on<Op>`. The payload is the parsed JSON object. |
| `protected state: TState` | Current state; read/write in handlers. |
| `protected json(obj)`, `error(message)` | Helpers that return a JSON string or an `"ERROR:<message>"` string. |

**FSM Actors (TypeScript)**: The TypeScript SDK offers two patterns for FSM actors. The decorator form requires `experimentalDecorators` in tsconfig; the class-based form uses static properties:

```typescript
// Decorator form (requires experimentalDecorators: true in tsconfig)
@fsm_actor({ states: ["idle", "processing", "done", "error"], initial: "idle" })
class OrderFSMActor { /* ... */ }

// Class-based form (no decorator required)
class OrderFSMActor extends PlexSpacesActor<State> {
  static readonly FSM_STATES = ["idle", "processing", "done", "error"] as const;
  static readonly FSM_INITIAL = "idle";

  getDefaultState(): State { return { fsmState: OrderFSMActor.FSM_INITIAL, ... }; }
}
```

Both forms record the states and the initial state in the actor's metadata (`getActorDefinition`).
The class-based form reads `FSM_STATES` / `FSM_INITIAL` when the actor is constructed and records them
exactly as the decorator does (behavior `GenStateMachine`); a value set by the decorator wins.
A class decorated `@actor`, `@event_actor` or `@workflow_actor` that also declares the statics
throws at construction; use `@fsm_actor` instead. A subclass copies its parent's metadata before
changing it, so the parent is never mutated.

The state list and initial state are declarative metadata in every SDK (TypeScript, Python, Rust
`FSM_STATES`/`FSM_INITIAL` consts) for introspection, tooling and, in Rust, compile-time checks.
The host does not enforce them: a transition to an undeclared state is the actor's own decision.
Enforcing them would need the lists in the actor definition contract (proto and WIT) first.

**Host Functions**: The TypeScript SDK uses WIT virtual imports for host functions. jco componentize wires up `plexspaces:actor/host@0.1.0` imports at build time. The SDK uses generated protobuf models for shared contracts and keeps actor-world encoding at the decorator layer. See [TypeScript SDK README](../sdks/typescript/README.md#host-functions) for details.

**Tier 1 helpers** — convenience wrappers available on the `host` singleton:

| Helper | API | Notes |
|--------|-----|-------|
| `host.kv.getJson<T>(key)` | `→ T \| null` | Returns `null` if missing or corrupt JSON |
| `host.kv.putJson(key, value)` | `→ void` (throws on error) | Serializes to JSON and stores |
| `host.incrCounter(appId, name)` | `→ void` | Increments one counter by 1; errors swallowed |
| `host.incrCounters(appId, counters)` | `→ void` | Increments multiple counters; errors swallowed |
| `host.processGroups.first(group)` | `→ string \| null` | First member of the group |
| `host.processGroups.firstOrThrow(group)` | `→ string` | Throws if the group is empty |
| `new EventLog(watermark?)` | — | Embed in actor state (serializable) |
| `log.append(host, prefix, entry)` | `→ number` | Sequence number; rolls back on KV failure |
| `log.poll(host, prefix, consumerId, limit?)` | `→ [events, cursor]` | Advances consumer cursor in KV |

**Serialization**: The actor-world boundary is protobuf-first. SDK decorators marshal generated protobuf messages to bytes and unmarshal replies so application code stays typed while the runtime stays aligned with the shared host contract.

Observability (metrics, tracing) for WASM actors is provided by the PlexSpaces runtime; the TypeScript SDK does not add its own. See [sdks/typescript/README.md](../sdks/typescript/README.md) and [examples/typescript/apps/bank_account](../examples/typescript/apps/bank_account/README.md) for a full example and E2E test.

### Leader-worker (multi-node)

Same API surface as Rust/Python/Go. Use when driving multi-node from Node or browser (entry node HTTP URL).

```ts
import { LeaderWorkerClient, listWorkerNodeIds } from "@plexspaces/sdk";

// One-off list
const nodeIds = await listWorkerNodeIds("http://localhost:8091", null, 100);

// Or use a client (required for spawnActorOnNode)
const client = new LeaderWorkerClient("http://localhost:8091");
const ids = await client.listWorkerNodeIds(undefined, 100);
// Virtual actors: send to the canonical actor ID string (lazy); no ensure.
const actorRef = await client.spawnActorOnNode(ids[0], "worker", "w-1");
```

---

## Rust SDK

The Rust SDK provides **Python-style annotations** to eliminate boilerplate. Use the same core macros across native Rust and deployable Rust WASM: `#[gen_server_actor]`, `#[handler("op")]`, and `#[plexspaces_handlers]`. For deployable Rust WASM actors on the `plexspaces:actor` WIT surface, use the WASM mode forms `#[gen_server_actor(wasm)]` and `#[plexspaces_handlers(wasm)]`.

**Location**: `sdks/rust/plexspaces-sdk` and `sdks/rust/plexspaces-sdk-macros`.

### Installation

Add to `Cargo.toml` — crates are published via git tags (see [releases](https://github.com/bhatti/PlexSpaces/tags)):

```toml
# Deployable WASM actor (wasm32 target, no std)
[dependencies]
plexspaces-sdk   = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3", default-features = false }
plexspaces-proto = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3", default-features = false }
prost            = "0.14"
wit-bindgen      = "0.51"

# Embedded / native binary (full features, includes node, tuplespace, etc.)
[dependencies]
plexspaces-sdk  = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3", features = ["native"] }
plexspaces-node = { git = "https://github.com/bhatti/PlexSpaces", tag = "v0.1.3" }
tokio           = { version = "1", features = ["full"] }
```

To check a Rust actor against the wasm32 target, build the SDK without default features: `cargo check -p plexspaces-sdk --target wasm32-wasip1 --no-default-features`.

### Handler dispatching (call/cast semantics)

- **Call** = request-reply (GET/ask): client expects a response.
- **Cast** = fire-and-forget (POST/tell): no response required.
- **GenServer uses call by default**: For `#[gen_server_actor]`, handlers automatically use "call" semantics - no second parameter needed. Handlers return `Result<Value, BehaviorError>` and SDK auto-sends reply.

### Annotations (mirroring Python SDK)

#### Actor Type Annotations

| Rust Annotation | Python Equivalent | Generated Code |
|-----------------|-------------------|----------------|
| `#[actor]` | `@actor` | `const FACETS`; use `#[plexspaces_handlers(custom)]` for dispatch |
| `#[actor(facets = ["durability"])]` | `@actor(facets=[...])` | Same + `FACETS` const for documentation |
| `#[actor(name = "custom_name")]` | `@actor` | Custom behavior type name for HTTP routing |
| `#[gen_server_actor]` | `@gen_server_actor` | `impl Actor` + delegates to `GenServer::route_message` |
| `#[gen_server_actor(facets = ["timer"])]` | `@gen_server_actor(facets=[...])` | Same with facets |
| `#[gen_server_actor(name = "webhook")]` | N/A | Custom type name for HTTP gateway routing |
| `#[event_actor]` | `@event_actor` | `impl Actor` with GenEvent behavior |
| `#[event_actor(name = "audit")]` | N/A | Custom type name for routing |
| `#[fsm_actor]` | `@fsm_actor` | `impl Actor` with GenStateMachine behavior |
| `#[fsm_actor(states = ["a","b"], initial = "a")]` | `@fsm_actor(states=[...], initial="...")` | Same + `FSM_STATES` and `FSM_INITIAL` consts |
| `#[workflow_actor]` | `@workflow_actor` | `impl Actor` with Workflow behavior |
| `#[gen_server_actor(wasm)]` | `@gen_server_actor` for Rust WASM apps | Marks a deployable Rust WASM request-reply handler |

#### Handler Annotations

| Rust Annotation | Python Equivalent | Generated Code |
|-----------------|-------------------|----------------|
| `#[handler("op")]` | `@handler("op")` | Route operation "op" to this method. Operation extracted from `payload.action`, `payload.op`, or `payload.msg_type` when `message_type` is "call"/"cast". When `message_type` is not "call"/"cast", uses `message_type` directly (GenServer=call) |
| `#[handler("op", call)]` | `@handler("op", "call")` | Explicit call semantics (request-reply) |
| `#[handler("op", cast)]` | `@handler("op", "cast")` | Explicit cast semantics (fire-and-forget) |
| `#[handler("*")]` | N/A | Catch-all handler (matches any operation). Useful for worker actors that process tasks based on `payload.action` |
| `#[init_handler]` | `@init_handler` | Called on actor initialization |
| `#[run_handler]` | N/A | Workflow main execution handler |
| `#[signal_handler("name")]` | N/A | Workflow signal handler |
| `#[query_handler("name")]` | N/A | Workflow query handler (read-only) |

#### Deployable Rust WASM Annotations

For deployable Rust WASM apps, keep the WIT guest wrapper thin and put role logic in annotated
leader/worker structs:

| Rust Annotation | Purpose |
|-----------------|---------|
| `#[gen_server_actor(wasm)]` | Marks a leader/worker struct as a deployable Rust WASM request-reply handler |
| `#[plexspaces_handlers(wasm)]` | Generates `ActorWorldHandlers` dispatch from `#[handler]` methods |

These macros are intended for the same role-oriented patterns used by the Rust WASM app examples
such as `heat_diffusion` and `genomics_pipeline`. The outer app still chooses the role, but the
role-specific message handling uses the same annotation style as the native SDK instead of
hand-written operation matching in each module.

#### Dispatch Annotations

| Rust Annotation | Generated Code |
|-----------------|----------------|
| `#[plexspaces_handlers]` | `impl GenServer` dispatch from `#[handler]` methods |
| `#[plexspaces_handlers(gen_server)]` | Same as above (explicit) |
| `#[plexspaces_handlers(event)]` | `impl EventHandler` dispatch for GenEvent actors |
| `#[plexspaces_handlers(custom)]` | `impl Actor` dispatch for Custom behavior actors |
| `#[plexspaces_handlers(fsm)]` | FSM dispatch based on state and event |
| `#[plexspaces_handlers(workflow)]` | `impl Workflow` with run/signal/query handlers |

**Note**: For `#[gen_server_actor]`, all handlers default to "call" - no second parameter needed (like Python).

### API Summary

| API | Description |
|-----|-------------|
| `#[gen_server_actor]` | Attribute on struct: generates `impl Actor` with GenServer behavior |
| `#[actor]` | Attribute on struct: generates `impl Actor` with Custom behavior |
| `#[handler("op")]` | Attribute on method: marks as handler (GenServer defaults to call) |
| `#[plexspaces_handlers]` | Attribute on impl block: generates dispatch from `#[handler]` methods |
| `spawn(ctx, sl, id, ns, actor)` | Spawn actor using declared facets from annotation |
| `spawn_with_facets(ctx, sl, id, ns, actor, facets)` | Spawn actor with explicit facets |
| `spawn_with_storage(ctx, sl, id, ns, actor, storage)` | Spawn durable actor with storage backend |
| `create_facets(&["timer", "durability"], &config, sl).await` | Create facet instances from names (convenience helper; `create_facets_with_storage` also takes the journal storage) |

### Tier 1 WASM Actor Helpers (`simple_actor`)

The following free functions and types are available in `plexspaces_sdk::simple_actor` for deployable Rust WASM actors. They wrap the WIT `host::*` functions with ergonomic Rust types. None of these require the `native` feature flag — they compile for WASM targets.

| API | Description |
|-----|-------------|
| `pg_first(group)` | `→ Result<String, String>` — first member of the process group |
| `kv_get_json::<T>(key)` | `→ Result<Option<T>, String>` — deserialize JSON from KV; `None` if missing |
| `kv_put_json(key, &value)` | `→ Result<(), String>` — serialize to JSON and store |
| `incr_counter(app_id, name)` | `→ ()` — increment one counter by 1; errors are logged and swallowed |
| `incr_counters(app_id, &[("name", delta)])` | `→ ()` — increment multiple counters; errors are logged and swallowed |
| `EventLog { watermark: i64 }` | Monotonic append-only log backed by KV. Derive `Serialize`/`Deserialize`. |
| `log.append(prefix, &entry)` | `→ Result<i64, String>` — append JSON entry; rolls back watermark on failure |
| `log.poll::<T>(prefix, consumer_id, limit)` | `→ Result<(Vec<T>, i64), String>` — return new events for a consumer |

```rust
// Rust WASM — Tier 1 helpers in a deployable actor
use plexspaces_sdk::simple_actor::{
    pg_first, kv_get_json, kv_put_json, incr_counter, incr_counters, EventLog,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default)]
struct MyState {
    audit_log: EventLog,
}

// Route to the first available LLM router
let router = pg_first("svc:llm_router")?;

// Store and retrieve a typed record
kv_put_json("task:1", &Task { seq: 1, kind: "summarize".into() })?;
let task: Option<Task> = kv_get_json("task:1")?;

// Record metrics (never panics)
incr_counter("my-app", "tasks_processed");
incr_counters("my-app", &[("cache_hits", 5), ("cache_misses", 2)]);

// Append to an audit log and poll events
let seq = state.audit_log.append("audit:", &entry)?;
let (events, cursor) = state.audit_log.poll::<serde_json::Value>("audit:", "consumer-1", 20)?;
```

**Note**: For examples and production code, prefer using `Node` or SDK spawn helpers instead of calling `ActorFactory` directly. The SDK helpers delegate to the framework-owned actor spawn path and return canonical typed refs without exposing mailbox or registry internals to application code.

### Durable side effects (Rust `ctx.run`)

`ActorContext::run(name, effect_type, op)` runs an external call, a random number or a clock read exactly once across crashes. It is available on every `ActorContext`:

```rust
use plexspaces_journaling::SideEffectType;

#[handler("charge")]
async fn charge(&mut self, ctx: &ActorContext, _msg: &Message) -> Result<serde_json::Value, BehaviorError> {
    let receipt: Vec<u8> = ctx
        .run("payment", SideEffectType::SideEffectTypeExternalCall, || async {
            payment_api.charge(self.order_id).await // Result<Vec<u8>, E: Into<Box<dyn Error + Send + Sync>>>
        })
        .await
        .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
    Ok(json!({ "receipt": receipt.len() }))
}
```

- **With the `durability` facet**: the result is journaled when the operation completes. If the message is replayed after a restart, `run` returns the journaled result and does not call the operation. Steps are identified by their order within the message (the first `run` is step 0), so names may repeat; a replayed handler that asks for a different step than was journaled fails with `SideEffectError::Diverged`. A failed operation is journaled and fails the same way on replay.
- **Without the facet** (or with `cache_side_effects: false`): `run` just runs the operation.
- **Semantics**: effectively-once for each step that completed before a crash; the one step (and message) in flight at the crash may run again, so pass idempotency keys. See [Durability](durability.md#delivery-semantics).
- **Errors**: `SideEffectError::{Failed, Diverged, NotJournaled, OutsideMessage, StaleStep, Journal}`.

The capability is the `SideEffectRecorder` trait in `plexspaces-service-traits`; the durability facet installs its implementation on the actor's context before it replays the journal. The trait has two required steps, `claim(name)` (journaled outcome, or a live step token) and `record(step, name, type, outcome)` (journals the live outcome), and `run` is built on them, so the step logic exists once. Decision: two calls with an opaque step token instead of a closure because a WASM guest cannot hand the host an operation; the token ties a `record` to the message that claimed it (`StaleStep` otherwise), so a late or repeated record cannot journal into the wrong step. Rejected: `lookup`/`record` on hidden step state, where a missing or doubled record journals the wrong step.

### Workflow retry (polyglot SDKs)

Retry for WASM guests is defined by proto `RetryConfig` (plexspaces.workflow.v1) and applied by the language helper; the Rust SDK has no retry helper, so retry loops belong in the handler or the operation passed to `ctx.run`.

- **Contract**: `max_attempts` 0 or unset = 1 attempt; otherwise retry up to `max_attempts`. Defaults when unset: `initial_interval_ms` 100, `backoff_rate` 2, `max_interval_ms` 30000.
- **TypeScript**: `withRetry(fn, config?)` with `RetryConfig`. Immediate retries (no delay in WASM). Omitted config = 3 attempts; `max_attempts: 1` = one attempt. `defaultRetryConfig()` returns single-attempt config.
- **Python**: `with_retry(fn, retry_config=None)`. Immediate retries. `default_retry_config()` returns single-attempt dict.
- **Go**: `WithRetry(fn, config)`. Immediate retries. `DefaultRetryConfig()` returns single-attempt config.

### Message Creation Helpers

The SDK provides helper functions for creating messages with correct invocation semantics:

| Function | Description | Use With |
|----------|-------------|----------|
| `call_message(payload)` | Create request-reply message (`message_type = "call"`) | `actor_ref.ask(&ctx, …)` |
| `cast_message(payload)` | Create fire-and-forget message (`message_type = "cast"`) | `actor_ref.tell(&ctx, …)` |
| `new_message(invocation, payload)` | Create message with custom invocation type | Either |

**Example:**
```rust
use plexspaces_actor::RequestContext;
use plexspaces_sdk::{call_message, cast_message, json};
use std::time::Duration;

let ctx = RequestContext::new_without_auth("tenant-id".into(), "namespace".into());

// Request-reply: use call_message() with ask()
let request = call_message(json!({ "action": "get_balance" }));
let reply = actor_ref
    .ask(&ctx, request, Duration::from_secs(5))
    .await?;

// Fire-and-forget: use cast_message() with tell()
let event = cast_message(json!({ "event": "user_login", "user_id": "123" }));
actor_ref.tell(&ctx, event).await?;
```

**Message Routing Design:**
- `message_type` = "call" or "cast" (invocation type, set by the API or SDK helper you choose)
- When `message_type` is "call"/"cast", operation is extracted from `payload.action`, `payload.op`, or `payload.msg_type`
- When `message_type` is not "call"/"cast", operation is `message_type` itself
- Handlers match on extracted operation name, not on `message_type`

**Why invocation matters:**
- GenServer's `route_message()` dispatches based on `message_type`
- `"call"` routes to `handle_request()` (request-reply, reply expected)
- `"cast"` routes to `handle_request()` (fire-and-forget, reply optional)
- `"info"` routes to `handle_info()` (async message, no reply)
- **Note**: GenServer uses a single `handle_request()` method for both call and cast; the difference is whether a reply is expected (call) or optional (cast)

### Unified ShardGroup Client (Data-Parallel Actors)

The Rust SDK provides unified abstractions for ShardGroup (data-parallel actors) inspired by the [Data-Parallel Actors (DPA) paper](https://www.micahlerner.com/2022/06/04/data-parallel-actors-a-programming-model-for-scalable-query-serving-systems.html). The primary SDK path is in-process and ServiceLocator-backed so embedded and WASM usage stays on the framework-owned implementation instead of making remote calls.

**Key Features**:
- **Unified API**: Same high-level API for embedded and WASM/local usage
- **Boilerplate Removal**: Auto RequestContext, JSON conversion, error handling
- **Resource-Based Routing**: Labels flow to DataParallelConfig.placement.required_labels (NodePlacement) for scheduler node matching
- **`ParallelClient`** (`plexspaces_sdk::parallel`): `create_worker_pool`, `parallel_map`, `parallel_reduce`, `parallel_update` and `map_reduce` over a shard group; `connect` (gRPC) or `from_service_locator(locator, tenant, namespace)`. Worker-pool labels become `NodePlacement.required_labels` over registry nodes; no labels means the default placement.
- **Canonical API**: `ShardGroupClient` and `UnifiedShardGroupClient` provide map, scatter-gather, and bulk update operations over the same core service traits

**Example: Unified ShardGroup Client**

```rust
use plexspaces_sdk::{json, ShardGroupClientTrait, UnifiedShardGroupClient};
use std::collections::HashMap;
use plexspaces_proto::actor::v1::{
    ConsistencyLevel, NodePlacement, NodePlacementStrategy, PartitionStrategy,
    ShardGroupAggregationStrategy,
};

// In-process / WASM-local path (uses ServiceLocator directly)
let mut client = UnifiedShardGroupClient::from_service_locator(service_locator, "acme", "workers").await?;

// Create ShardGroup (worker pool)
let mut labels = HashMap::new();
labels.insert("cluster".to_string(), "prod".to_string());
labels.insert("zone".to_string(), "us-west-1".to_string());
let placement = NodePlacement {
    strategy: NodePlacementStrategy::NodePlacementStrategyFromRegistry as i32,
    cluster: "prod".to_string(),
    node_ids: vec![],
    required_labels: labels,
    avoid_node_ids: vec![],
    resource_requirements: None,
    affinity_labels: HashMap::new(),
};

let group = client.create_shard_group(
    "worker-pool-1".to_string(),
    "worker".to_string(),
    4, // 4 shards
    PartitionStrategy::PartitionStrategyHash,
    Some(placement),
).await?;

// Bulk update: route tasks to workers based on partition key
let mut updates = HashMap::new();
updates.insert("key-1".to_string(), json!({"action": "increment", "value": 1}));
updates.insert("key-2".to_string(), json!({"action": "increment", "value": 2}));

let bulk_resp = client.bulk_update(
    "worker-pool-1".to_string(),
    updates,
    ConsistencyLevel::ConsistencyLevelEventual,
    false, // fire-and-forget
).await?;

// Parallel map: query all workers
let map_resp = client.map(
    "worker-pool-1".to_string(),
    json!({"action": "get_all_keys"}),
).await?;

// Scatter-gather: aggregate results
let scatter_resp = client.scatter_gather(
    "worker-pool-1".to_string(),
    json!({"action": "get_total_count"}),
    ShardGroupAggregationStrategy::ShardGroupAggregationConcat,
    2, // min responses
).await?;
```

**Example: ShardGroup Operations**

```rust
use plexspaces_sdk::{json, ShardGroupClientLocal, ShardGroupClientTrait};
use plexspaces_proto::actor::v1::{
    ConsistencyLevel, PartitionStrategy, ShardGroupAggregationStrategy,
};

let mut client = ShardGroupClientLocal::new(service_locator.clone(), "acme", "workers").await?;

let group = client.create_shard_group(
    "pool-1".to_string(),
    "worker".to_string(),
    4,
    PartitionStrategy::PartitionStrategyHash,
    None,
).await?;
let pool_id = group.config.expect("config").group_id;

let map_resp = client.map(
    pool_id.clone(),
    json!({"action": "get_all"}),
).await?;

let aggregated = client.scatter_gather(
    pool_id.clone(),
    json!({"action": "get_total"}),
    ShardGroupAggregationStrategy::ShardGroupAggregationConcat,
    2,
).await?;

let mut updates = HashMap::new();
updates.insert("key-1".to_string(), json!({"action": "increment"}));
let stats = client.bulk_update(
    pool_id,
    updates,
    ConsistencyLevel::ConsistencyLevelEventual,
    false,
).await?;
```

**Architecture**:
- **Core Functionality**: Lives in `crates/services/src/actor_service/mod.rs` (ActorService trait)
- **SDK Decorators**: `UnifiedShardGroupClient` wraps ActorService and removes boilerplate
- **Transport Boundary**: Local SDK usage stays in-process via ServiceLocator; remote gRPC APIs are built separately on top of the same proto/service contracts
- **Labels Flow**: ShardGroup config.placement.required_labels (NodePlacement) → ActorResourceRequirements.placement → NodeSelector → Node placement

For WASM apps using the actor-world WIT world, node-local benchmark counters should be recorded
through `application-metrics-add` and read back with `application-get-status`. The SDK/WIT layer is
only the decorator; the authoritative per-node application metrics live in the application manager
inside the main Rust framework crates.

**Cross-SDK WASM parity**: Python, TypeScript, Go, and Rust WASM all expose the same shard-group
host surface through the actor-world WIT world:
- `create-shard-group`
- `bulk-update-shard-group`
- `map-shard-group`
- `scatter-gather`
- `broadcast-shard-group`
- `reduce-shard-group`
- `all-reduce-shard-group`
- `barrier-shard-group`
- `spawn-actors`
- `application-metrics-add`
- `application-get-status`
- `http-fetch`

These WASM-facing SDK wrappers are transport decorators only. They encode/decode the generated
protobuf request and response models and delegate to the underlying framework `ActorService` /
application-manager implementations through the WIT host boundary.

**Batching for efficiency**: Because each `scatter-gather` call is one gRPC round-trip shared across
all shards, processing multiple logical work items per call amortises coordination overhead. Pass a
`batch_size` field in your scatter-gather payload so each shard processes `N` items per message.
This is the primary lever for improving the granularity ratio (`Gran = compute_time / coord_time`).
See [Scaling Benchmarks](detailed-design.md#scaling-benchmarks-and-parallel-efficiency) for
details on Gran, Eff%, and the strong vs. weak scaling model.

See [Data Parallel Worker Example](../examples/rust/apps/data_parallel_worker/README.md) for a complete data-parallel actors demonstration.

### Leader-worker (multi-node, one run)

Multi-node parallelization is **one logical run** with work **split across nodes**. The **first node** that receives the run is the **leader**; it distributes work to workers on the same or other nodes.

**Rust SDK** (host-side, in-process): `plexspaces_sdk::leader_worker` provides:

| API | Purpose |
|-----|---------|
| `list_worker_node_ids(ctx, service_locator, cluster, page_size)` | Returns node IDs from the registry (after ConnectNodes). Leader uses this to distribute work. |
| `spawn_actor_on_node(ctx, service_locator, node_id, spec)` | Calls the target node’s **`SpawnActor`** RPC with the **`ActorSpawnSpec`** you pass (identity, role, args, facets, config, labels) and returns the canonical actor ref. An empty `spec.namespace` is taken from `ctx`; the server refuses a spec that names another tenant than the caller's. |

**Virtual actors are lazy**: They are created on first message receive. The leader does not call any “ensure” or pre-create step. Deploy the worker type as virtual on all nodes, then send directly to the canonical actor ID for the shard, such as `chunk-1//worker::default@node-B`; the target node creates the actor when it receives the first message. This is consistent across all runtimes (Rust, Python, TypeScript, Go).

Core lives in main crates: NodeRegistry, ActorService, scheduling/placement, and the node registry. The SDK is a thin wrapper over these framework-owned services.

**Cross-SDK parity**: All four SDKs expose the same leader-worker API. **Rust** (in-process): `list_worker_node_ids(ctx, service_locator, cluster, page_size)`, `spawn_actor_on_node(ctx, service_locator, node_id, ...)`. **Python**: `LeaderWorkerClient(entry_http_url)`, `client.list_worker_node_ids(cluster=..., page_size=...)`, `client.spawn_actor_on_node(node_id, actor_type, ...)`, plus `list_worker_node_ids(entry_http_url, ...)`. **TypeScript**: `LeaderWorkerClient`, `listWorkerNodeIds()`, `spawnActorOnNode()`. **Go**: `NewLeaderWorkerClient(entryHTTPURL)`, `ListWorkerNodeIds()`, `SpawnActorOnNode()` (and `ListWorkerNodeIds` convenience). Virtual actors are lazy in all; no ensure step.

### Elastic pool (checkout/checkin)

The framework provides a single unified elastic pool: the **ElasticPool** implementation in `crates/elastic-pool`, exposed via the **ElasticPoolService** trait in core. The node registers a **PoolRegistry** with the ServiceLocator from `runtime.pools` ([Installation](installation.md#worker-pools)); pools are scoped by tenant and namespace and their workers are real actors. The SDK decorator **ElasticPoolClient** obtains the service from the ServiceLocator and exposes checkout/checkin, metrics, and scale without adding business logic.

- **Core**: `ElasticPoolService` trait and `PoolServiceError` in `plexspaces-service-traits`; every method takes a `RequestContext`.
- **Implementation**: `crates/elastic-pool` — `ElasticPool` (one pool), `PoolRegistry` (implements ElasticPoolService for every scope).
- **SDK**: `ElasticPoolClient::from_service_locator(service_locator)` — thin wrapper that calls the registered service.

```rust
use plexspaces_sdk::ElasticPoolClient;
use std::time::Duration;

let client = ElasticPoolClient::from_service_locator(service_locator.clone());
let handle = client.checkout(&ctx, "my-pool", Duration::from_secs(5)).await?;
// use actor via handle.actor_id...
client.checkin(&ctx, "my-pool", &handle.actor_id, &handle.checkout_id, true).await?;
```

Node setup: define the pool templates under `runtime.pools`; a scope's pool is created on its first checkout of that name (or explicitly with `create_pool`).

**WASM host API**: The actor-world WIT exposes `pool-checkout`, `pool-checkin`, and `pool-get-metrics` so that Python, Go, TypeScript, and Rust WASM actors can use the same pool service. The same host also exposes shard-group helpers for deployable apps: `create-shard-group`, `bulk-update-shard-group`, `map-shard-group`, `broadcast-shard-group`, `reduce-shard-group`, `all-reduce-shard-group`, `barrier-shard-group`, `scatter-gather`, `spawn-actors`, `application-metrics-add`, `application-get-status`, and `http-fetch`. The runtime injects the framework `ActorService`, application manager, outbound HTTP client, and `ElasticPoolService` into `HostFunctions`, so the WIT surface stays a thin decorator over the core crates. Failures use WIT `result<_, actor-error>` and successful payloads are protobuf wire bytes for the generated SDK models.

### Example: GenServer with annotations (webhook_handler-style)

```rust
use plexspaces_sdk::{
    gen_server_actor, plexspaces_handlers, handler,
    ActorContext, BehaviorError, Message, spawn_with_facets, call_message, json, Value,
};

// Step 1: Annotate struct with #[gen_server_actor]
// Generates: impl Actor { behavior_type() = GenServer; handle_message() -> route_message() }
#[gen_server_actor]
struct WebhookHandler {
    deliveries: Vec<String>,
}

// Step 2: Annotate impl with #[plexspaces_handlers]
// Generates: impl GenServer { handle_request() = dispatch by payload.action }
#[plexspaces_handlers]
impl WebhookHandler {
    // GenServer handlers default to "call" - no second param needed
    // Return Result<Value, ...>, SDK serializes and sends reply automatically
    #[handler("deliver")]
    async fn deliver(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        let id = ulid::Ulid::new().to_string();
        self.deliveries.push(id.clone());
        Ok(json!({ "id": id, "action": "delivered" }))
    }

    #[handler("list")]
    async fn list(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<Value, BehaviorError> {
        Ok(json!({ "deliveries": self.deliveries, "total": self.deliveries.len() }))
    }
}

// Spawn with facets using SDK helper
let actor_ref = spawn_with_facets(&ctx, service_locator, actor_id, "webhooks", WebhookHandler::new(), vec![]).await?;

// Send request-reply message using call_message()
let request = call_message(json!({ "action": "deliver", "url": "https://example.com" }));
let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
```

### Example: Custom actor with fire-and-forget handlers (session_manager-style)

```rust
use plexspaces_sdk::{
    actor, plexspaces_handlers, handler,
    ActorContext, BehaviorError, Message, spawn_with_facets, cast_message, TimerFacet, json,
};

// Step 1: Annotate struct with #[actor]
// Generates: impl Actor { behavior_type() = Custom("SessionActor") }
#[actor(facets = ["timer"])]
struct SessionActor {
    user_id: String,
    is_active: bool,
}

// Step 2: Annotate impl with #[plexspaces_handlers(custom)]
// Generates: impl Actor { handle_message() = dispatch by msg.message_type }
#[plexspaces_handlers(custom)]
impl SessionActor {
    // cast semantics: fire-and-forget, no reply
    #[handler("timer_fired", cast)]
    async fn handle_timer_fired(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<(), BehaviorError> {
        let timer_name = String::from_utf8_lossy(&msg.payload);
        if timer_name == "idle_timeout" {
            self.is_active = false;
        }
        Ok(())
    }

    #[handler("activity", cast)]
    async fn handle_activity(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<(), BehaviorError> {
        // Reset idle timer, etc.
        Ok(())
    }
}

// Spawn with TimerFacet using SDK helper (timers fire TimerFired messages via the node's ActorService)
let actor_service = service_locator.get_actor_service().await?;
let timer_facet = TimerFacet::new(json!({}), 50, actor_service);
let actor_ref = spawn_with_facets(&ctx, sl, "user-123", "sessions", SessionActor::new("user-123"), vec![Box::new(timer_facet)]).await?;

// Send fire-and-forget message using cast_message()
let activity_event = cast_message(json!({ "event": "user_activity" }));
actor_ref.tell(&ctx, activity_event).await?;
```

### Timer vs Reminder: Transient vs Durable Scheduling

PlexSpaces follows the **Orleans model** for time-based operations:

| Facet | Durability | Storage | Message Type | Use Case |
|-------|------------|---------|--------------|----------|
| `TimerFacet` | **Transient** (in-memory) | None | `timer_fired` | Heartbeats, timeouts, health checks |
| `ReminderFacet` | **Durable** (persisted by the node) | Node journal storage | `ReminderFired` | Billing, SLA, scheduled tasks |

**The naming convention IS the API contract:**
- **Timer** = transient, fast, no persistence overhead, lost on crash
- **Reminder** = durable, stored by the node, survives crashes and deactivation

Every reminder is durable: there is no per-reminder persistence flag. Reminders are owned by the
**node**, not by the facet. One reminder dispatcher per node polls the journal storage for due
reminders of every tenant, leases each one so that several nodes sharing a database never deliver
it twice at the same time, sends `ReminderFired` under the reminder's own tenant and namespace
(activating the virtual actor first if it is deactivated), and then reschedules or deletes it.
Delivery is **at least once**: a failed send is retried after its lease expires (30 s, then 60 s,
120 s, ... up to one hour) and the reminder is deleted after 10 consecutive failed attempts; a
handler slower than the lease can see a duplicate, so keep `ReminderFired` handlers idempotent.
Registering a reminder wakes the dispatcher, so near-term reminders do not wait for its 1 s poll.
The facet only registers, lists and cancels; detaching it or exiting the actor leaves the
reminders in place (cancel them with `unregister_reminder`).

```rust
use plexspaces_journaling::{ReminderRegistration, TimerFacet};

// TimerFacet - TRANSIENT (no storage required)
let actor_service = service_locator.get_actor_service().await?;
let timer_facet = TimerFacet::new(json!({}), 50, actor_service.clone());

// ReminderFacet - DURABLE: build it from the node's facet registry, which wires it to the
// node's journal storage and reminder dispatcher
let registry = service_locator.get_facet_registry().await?.inner_clone();
let reminder_facet = registry.create_facet("reminder", json!({})).await?;

// Spawn actor with both facets
let actor_ref = spawn_with_facets(
    &ctx, sl, actor_id, "billing", BillingActor::new(),
    vec![Box::new(timer_facet), reminder_facet]
).await?;

// Registration goes through a concrete `ReminderFacet` (actor, tenant and namespace are filled
// in; a registration naming another actor, tenant or namespace is rejected). `interval` must be
// > 0 and at most 315,576,000,000 s; `first_fire_time: None` fires at once.
reminder_facet.register_reminder(ReminderRegistration {
    reminder_name: "monthly_billing".into(),
    interval: Some(Duration { seconds: 30 * 24 * 3600, nanos: 0 }),
    ..Default::default()
}).await?;
```

**When to use Timer vs Reminder:**

| Use Timer (transient) | Use Reminder (durable) |
|-----------------------|------------------------|
| Heartbeats / health checks | Billing cycles |
| Session timeouts | SLA enforcement |
| Debouncing / throttling | Trial expiration |
| High-frequency events | Scheduled reports |
| Non-critical operations | Any operation that MUST happen |

---

## Node Connectivity (Health-Aware Connection)

The SDK provides `NodeClient` for production-grade node connectivity with health checks, retry logic, and graceful error handling. For server-side behavior (node startup `cluster_seed_nodes`, application deploy `seed_nodes`, connect timeout, and cluster matching), see [Services Reference](services.md#node-connectivity-and-seed-nodes) and [Architecture](architecture.md#node-connectivity-and-seed-nodes).

### Health-Aware Connection (Kubernetes + Erlang-inspired)

**Architecture**:
- **Core Logic**: `NodeService` and `SystemService` in `crates/services` (core APIs)
- **SDK Wrapper**: `NodeClient` in `sdks/rust/plexspaces-sdk` (convenience with retry/backoff)

**Health Check Flow**:
1. **Liveness Check** (optional): Uses core `SystemService.liveness_probe()` API
2. **Connection**: Uses core `NodeServiceClient.connect()` API  
3. **Ping Verification**: Uses core `NodeService.ping()` API
4. **Readiness Wait** (optional): Uses core `SystemService.readiness_probe()` API

**Production-Grade Features**:
- ✅ Exponential backoff with jitter (prevents thundering herd)
- ✅ Health-aware retries (checks liveness before retrying)
- ✅ Readiness polling (waits for node to be ready)
- ✅ Parallel health checks for multiple nodes
- ✅ Graceful degradation (partial success handling)
- ✅ Detailed error messages for troubleshooting

### Basic Usage

```rust
use plexspaces_sdk::NodeClient;
use std::time::Duration;

// Simple: Uses defaults (checks liveness, waits for readiness); anonymous plaintext,
// only for a node with auth off
let mut node_client = NodeClient::connect("http://localhost:8000").await?;

// Authenticated and encrypted: one `GrpcClientConfig` carries the bearer token and TLS/mTLS
// settings for every channel the client opens (NodeService, SystemService probes)
use plexspaces_sdk::GrpcClientConfig;
let grpc = GrpcClientConfig::new()
    .with_bearer_token(jwt)
    .with_tls_files("certs/ca.pem", Some(("certs/client.pem", "certs/client.key")))?;
let mut node_client = NodeClient::connect_with_grpc_config("node-1.example.com:9001", grpc).await?;
// A token is refused over plaintext unless `.allow_insecure_transport()` (local development).
// `ShardGroupClientGrpc::connect(addr, &grpc)` takes the same config.

// Connect to multiple nodes with health checks
let resp = node_client.connect_nodes(
    vec![
        "http://localhost:8092".to_string(),
        "http://localhost:8093".to_string(),
    ],
    None, // cluster name (optional)
    30,   // timeout seconds
).await?;

// Check results
println!("Connected: {:?}", resp.connected);
println!("Failed: {:?}", resp.failed);

// List connected nodes
let list_resp = node_client.list_connected_nodes(None).await?;
for node in list_resp.nodes {
    println!("Node: {} @ {}", node.node_id, node.node_address);
}
```

### Advanced Configuration

```rust
use plexspaces_sdk::{NodeClient, HealthCheckConfig};
use std::time::Duration;

// Custom health check configuration
let config = HealthCheckConfig {
    max_retries: 10,
    initial_delay: Duration::from_millis(500),
    max_delay: Duration::from_secs(10),
    health_check_timeout: Duration::from_secs(5),
    check_liveness: true,        // Check liveness before connecting
    wait_for_readiness: true,    // Wait for readiness after connecting
    readiness_timeout: Duration::from_secs(60),
    readiness_poll_interval: Duration::from_millis(500),
};

let mut node_client = NodeClient::connect_with_health_check(
    "http://localhost:8000",
    config,
).await?;

// Connect multiple nodes with custom config
let resp = node_client.connect_nodes_with_health_check(
    vec!["http://localhost:8092".to_string()],
    None,
    30,
    config,
).await?;
```

### Health Check Semantics (Kubernetes-inspired)

- **Liveness**: Is the node alive? (should we retry?)
  - Checks: gRPC server responsive, not deadlocked
  - Used for: Retry decisions, failure detection
  - Endpoint: `SystemService.liveness_probe()`

- **Readiness**: Is the node ready? (can we use it?)
  - Checks: Critical dependencies healthy, not overloaded
  - Used for: Connection decisions, load balancing
  - Endpoint: `SystemService.readiness_probe()`

### Retry Strategy (Erlang-inspired)

- **Exponential Backoff**: `delay = min(min(initial * 2^attempt, max) + jitter, max)` (the exponent is capped at 10)
- **Jitter**: up to 25% of the delay, derived from the attempt number (deterministic, not random)
- **Parallel Health Checks**: Uses `futures::join_all` for efficiency
- **Graceful Degradation**: Continues with available nodes if some fail

### Error Handling

```rust
match NodeClient::connect("http://localhost:8000").await {
    Ok(client) => {
        println!("Connected successfully");
    }
    Err(e) => {
        eprintln!("Connection failed: {}", e);
        // Error messages include:
        // - Liveness check failures
        // - Connection timeouts
        // - Readiness timeout details
    }
}
```

### Multi-Node Connection Flow

When connecting to multiple nodes, the SDK:

1. **Pre-checks liveness** for all nodes in parallel (avoids unnecessary attempts)
2. **Filters out dead nodes** before calling core API
3. **Calls core ConnectNodes API** for alive nodes (registers seed addresses immediately and lets SWIM reconcile node identity + heartbeat)
4. **Returns combined results** (connected + failed with detailed reasons)

This production-grade approach ensures:
- ✅ Efficient connection attempts (only alive nodes)
- ✅ Detailed error reporting (why each node failed)
- ✅ Partial success handling (some nodes may connect while others fail)
- ✅ Better user experience (clear error messages for troubleshooting)

### Example: Workflow actor (durable workflows)

```rust
use plexspaces_sdk::{
    workflow_actor, plexspaces_handlers, run_handler, signal_handler, query_handler,
    ActorContext, BehaviorError, Message, json,
};

// Step 1: Annotate struct with #[workflow_actor]
// Generates: impl Actor { behavior_type() = Workflow; handle_message() -> route_workflow_message() }
#[workflow_actor(facets = ["durability"])]
struct PaymentWorkflow {
    order_id: String,
    status: String,
    amount: i64,
}

// Step 2: Annotate impl with #[plexspaces_handlers(workflow)]
// Generates: impl Workflow { run(), signal(), query() }
#[plexspaces_handlers(workflow)]
impl PaymentWorkflow {
    // Main workflow execution (exclusive, one at a time)
    #[run_handler]
    async fn run(&mut self, ctx: &ActorContext, input: Message) -> Result<Message, BehaviorError> {
        let payload: serde_json::Value = serde_json::from_slice(&input.payload)?;
        self.order_id = payload["order_id"].as_str().unwrap_or("").to_string();
        self.amount = payload["amount"].as_i64().unwrap_or(0);
        self.status = "processing".to_string();
        
        // Wrap external calls in ctx.run(name, effect_type, || async { .. }) so they are journaled
        // and not repeated when the workflow message is replayed after a crash.
        
        self.status = "completed".to_string();
        Ok(Message {
            payload: serde_json::to_vec(&json!({ "status": "completed", "order_id": self.order_id }))?,
            ..Default::default()
        })
    }
    
    // Signal handler: external events that modify state
    #[signal_handler("cancel")]
    async fn on_cancel(&mut self, _ctx: &ActorContext, _data: Message) -> Result<(), BehaviorError> {
        self.status = "cancelled".to_string();
        Ok(())
    }
    
    // Query handler: read-only (can be concurrent)
    #[query_handler("status")]
    async fn get_status(&self, _ctx: &ActorContext, _params: Message) -> Result<Message, BehaviorError> {
        Ok(Message {
            payload: serde_json::to_vec(&json!({
                "order_id": self.order_id,
                "status": self.status,
                "amount": self.amount,
            }))?,
            ..Default::default()
        })
    }
}
```

### Example: Event actor (fire-and-forget)

```rust
use plexspaces_sdk::{
    event_actor, plexspaces_handlers, handler,
    ActorContext, BehaviorError, Message,
};

// Step 1: Annotate struct with #[event_actor]
// Generates: impl Actor { behavior_type() = GenEvent; handle_message() -> handle_event() }
#[event_actor]
struct AuditLogger {
    logs: Vec<String>,
}

// Step 2: Annotate impl with #[plexspaces_handlers(event)]
// Generates: impl EventHandler { handle_event() = dispatch by event type }
#[plexspaces_handlers(event)]
impl AuditLogger {
    // Event handlers are fire-and-forget (no reply)
    #[handler("user_login", cast)]
    async fn on_user_login(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<(), BehaviorError> {
        let payload: serde_json::Value = serde_json::from_slice(&msg.payload)?;
        let user_id = payload["user_id"].as_str().unwrap_or("unknown");
        self.logs.push(format!("User {} logged in", user_id));
        Ok(())
    }
    
    #[handler("user_logout", cast)]
    async fn on_user_logout(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<(), BehaviorError> {
        let payload: serde_json::Value = serde_json::from_slice(&msg.payload)?;
        let user_id = payload["user_id"].as_str().unwrap_or("unknown");
        self.logs.push(format!("User {} logged out", user_id));
        Ok(())
    }
}
```

### Rust examples using the SDK

- **webhook_handler** — `#[gen_server_actor]`, `#[plexspaces_handlers]`, HTTP deliver/list; `examples/rust/embedded/webhook_handler/`
- **session_manager** — `#[actor]`, `#[plexspaces_handlers(custom)]`, TimerFacet; `examples/rust/apps/session_manager/`
- **timeseries_forecasting** — uses `spawn_with_behavior_type` for BehaviorRegistry-based actors (pipeline by type name); see its README for when to use BehaviorRegistry vs SDK `spawn`

Going forward, new Rust examples should use these SDK annotations and `spawn` / `spawn_with_facets` where applicable. See [Examples](../examples/README.md) and [Detailed Design - Behaviors](detailed-design.md#behaviors).

---

## Go SDK

The Go SDK uses **TinyGo** to compile actors to WASM components. Actors implement a simple `Actor` interface with JSON-based state management. The SDK provides `BaseActor` for zero-boilerplate state serialization and `ActorRouter` for multi-actor modules.

**Location**: `sdks/go/plexspaces/`

### Leader-worker (multi-node)

Same API surface as Rust/Python/TypeScript. Use when driving multi-node from a Go program (entry node HTTP URL). The `leader_worker` package is excluded from WASM builds (`//go:build !wasm`).

```go
import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

client := plexspaces.NewLeaderWorkerClient("http://localhost:8091")
ids, err := client.ListWorkerNodeIds("", 100, "")
// Virtual actors: send to the canonical actor ID string (lazy); no ensure.
actorRef, err := client.SpawnActorOnNode(ids[0], "worker", "w-1", nil, nil, nil)

// Or one-off list:
ids, err := plexspaces.ListWorkerNodeIds("http://localhost:8091", "", 100)
```

### Installation

Add the module to your `go.mod` (see [releases](https://github.com/bhatti/PlexSpaces/tags) for the latest `sdks/go/vX.Y.Z` tag):

```bash
go get github.com/bhatti/PlexSpaces/sdks/go@v0.1.3
```

Or edit `go.mod` directly:

```
module github.com/your-org/your-app

go 1.25

require github.com/bhatti/PlexSpaces/sdks/go v0.1.3
```

Then run `go mod tidy` before building with TinyGo.

**Build toolchain:**

```bash
# TinyGo required (0.36+)
brew install tinygo  # macOS
# or see https://tinygo.org/getting-started/install/

# wasm-tools required for Component Model
cargo install wasm-tools
```

### Quick Start

**1. Write your actor**

```go
package main

import (
    "fmt"

    "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"
)

type Counter struct {
    plexspaces.BaseActor
    Count int `json:"count"`
}

func (c *Counter) Handle(from, msgType, payloadJSON string) string {
    switch msgType {
    case "increment":
        c.Count++
        return fmt.Sprintf(`{"count":%d}`, c.Count)
    case "get":
        return fmt.Sprintf(`{"count":%d}`, c.Count)
    default:
        return `{"error":"unknown operation"}`
    }
}

func init() {
    plexspaces.Register(&Counter{})
}

func main() {}
```

**2. Build to WASM**

```bash
tinygo build -target=wasi -o counter_core.wasm .
wasm-tools component embed wit/ -w actor-world counter_core.wasm -o counter_embedded.wasm
wasm-tools component new counter_embedded.wasm --adapt wasi_snapshot_preview1.reactor.wasm -o counter.wasm
```

**3. Deploy**

```bash
# The upload is a zip: the .wasm at the top level plus an optional app-config.toml.
# With auth enabled add: -H "Authorization: Bearer $TOKEN"
zip -j counter.zip counter.wasm app-config.toml
curl -X POST http://localhost:8094/api/v1/applications/deploy \
  -F "application_id=counter" \
  -F "version=1.0.0" \
  -F "app_file=@counter.zip"
```

### Actor Interface

```go
type Actor interface {
    Init(configJSON string) string
    Handle(fromActor, msgType, payloadJSON string) string
    GetState() string
    SetState(stateJSON string) string
}
```

`BaseActor` provides default `Init`, `GetState`, and `SetState` implementations using JSON serialization. You only need to implement `Handle`.

### Multi-Actor Modules (ActorRouter)

```go
func init() {
    router := plexspaces.NewActorRouter()
    router.Route("chat-room", NewChatRoom)
    router.Route("rate-limiter", NewRateLimiter)
    plexspaces.Register(router)
}
```

At `Init` the router selects the actor from the framework-supplied config: first an exact match of `actor_type` with a route key, then an exact match of `role`, then a route key that is a prefix of `role` (for example the role `"sensor-dc-zone-a"` matches the key `"sensor"`). With no match, `Init` returns an `ERROR: no actor registered for actor_type=... role=...` string.

**Actor Definition Helpers**

Use `RouteDefinition` with typed definition builders when you need explicit behavior metadata (e.g., FSM state lists, facets):

| Helper | Behavior | Description |
|--------|----------|-------------|
| `DefineActor(factory, facets...)` | GenServer | Default actor with optional facets |
| `GenServerActor(factory, facets...)` | GenServer | Explicit GenServer |
| `EventActor(factory, facets...)` | GenEvent | Fire-and-forget event handler |
| `FSMActor(factory, facets...)` | GenStateMachine | FSM actor |
| `FSMActorDef(factory, FSMOpts{...})` | GenStateMachine | FSM actor with state list and initial state |
| `WorkflowActorDefinition(factory, facets...)` | Workflow | Durable workflow actor |

```go
// Register FSM actor with explicit state metadata
router.RouteDefinition("order_fsm", plexspaces.FSMActorDef(
    NewOrderFSM,
    plexspaces.FSMOpts{
        States:  []string{"idle", "processing", "done", "error"},
        Initial: "idle",
        Facets:  []string{"durability"},
    },
))
```

### Host Functions

Access PlexSpaces capabilities via the `Host` singleton:

| Function | Description |
|----------|-------------|
| **Messaging** | |
| `host.Send(to, msgType, payload)` | Fire-and-forget message |
| `host.Ask(to, msgType, payload, timeoutMs)` | Request-reply; the reply is decoded like Python/TypeScript: a JSON object is a `map[string]any` (integers are `int64`), text that is not JSON stays a string |
| `host.SelfID()` | Get own actor ID |
| **Actor Lifecycle** | |
| `host.Spawn(moduleRef, actorName, role, args)` | Create actor; returns `(actorID, error)` |
| `host.Stop(actorID)` | Terminate actor |
| `host.Link(actorID)` / `host.Unlink(actorID)` | Erlang-style linking |
| `host.Monitor(actorID)` / `host.Demonitor(ref)` | Unidirectional monitoring |
| **Timers** | |
| `host.SendAfter(delayMs, msgType, payload)` | Delayed message |
| **Logging & Time** | |
| `host.Log(level, msg)` / `host.Info(msg)` / `host.Warn(msg)` / `host.Error(msg)` | Structured logging |
| `host.NowMs()` | Current timestamp (ms) |
| **Key-Value Storage** | |
| `host.KV().Get(key)` / `host.KV().Put(key, value)` / `host.KV().Delete(key)` / `host.KV().List(prefix)` | Key-value operations (namespace accessor) |
| `host.KV().PutWithTTL(key, value, ttl)` / `host.KV().GetTTL(key)` | TTL operations |
| `host.KV().CAS(key, expected, new)` / `host.KV().Increment(key, n)` | Atomic operations |
| `host.KV().MultiGet(keys)` / `host.KV().MultiPut(entries)` | Batch operations |
| `host.KV().GetJSON(key, &dest)` | Deserialize a JSON value from KV. Returns `(bool, error)` — false when missing. In WASM builds `dest` must be `*string`/`*[]byte` (raw JSON) or implement `UnmarshalJSON` (decode with the `WasmJSON*` helpers); other types return an error. |
| `host.KV().PutJSON(key, value)` | Serialize a value to JSON and store it. Returns `error`. |
| **Durable Alarms** | |
| `host.Alarm().Set(ts_ms)` / `host.Alarm().SetIn(delay_ms)` | Schedule alarm (absolute / relative) |
| `host.Alarm().Get()` / `host.Alarm().Delete()` | Read or cancel pending alarm |
| **TupleSpace** | |
| `host.TS().Write(tuple)` / `host.TS().Read(pattern)` / `host.TS().Take(pattern)` / `host.TS().ReadAll(pattern)` | Linda-style coordination (namespace accessor) |
| **Distributed Locks** | |
| `host.Locks().Acquire(...)` / `host.Locks().Release(...)` / `host.Locks().Renew(...)` | Distributed locks with leases (namespace accessor) |
| **Blob Storage** | |
| `host.Blob().Upload(id, data, contentType)` / `host.Blob().Download(id)` / `host.Blob().Delete(id)` / `host.Blob().List(prefix)` | S3-compatible storage (namespace accessor) |
| **Outbound HTTP** | |
| `host.HTTP().Fetch(request)` | Outbound HTTP request (namespace accessor) |
| **Process Groups** | |
| `host.PG().Join(group)` / `host.PG().Leave(group)` / `host.PG().Members(group)` / `host.PG().Broadcast(group, msgType, payload)` | Distributed pub/sub |
| `host.PG().First(group)` | Return the first member of the group, or error if empty. |
| **Metrics helpers** | |
| `b.IncrCounter(host, name)` | Increment a named counter by 1 (on `*BaseActor`). Errors are swallowed. |
| `b.IncrCounters(host, counters)` | Increment multiple counters: `map[string]int{"cache_hits": 5}`. Errors are swallowed. |
| **EventLog** | |
| `EventLog{}` | Embed in actor state struct. Holds only `Watermark int64`. |
| `log.Append(host, prefix, entry)` | Append JSON entry; returns sequence number. Rolls back on KV failure. |
| `log.Poll(host, prefix, consumerID, limit)` | Return up to `limit` new events for a consumer; advances the consumer cursor. |
| **Channel (queue + pub/sub)** | |
| `host.Ch().Send(ctx, name, msgType, payload)` | Enqueue a message (queue semantics — one consumer receives it). Returns message ID. |
| `host.Ch().SendWithOptions(ctx, name, msgType, payload, delayMs, ttlMs, headers)` | Enqueue with delay, TTL, and custom headers. |
| `host.Ch().Receive(ctx, name, timeoutMs)` | Dequeue one message (waits up to `timeoutMs`; 0 polls); the message is consumed (at-most-once). Returns `(msg, ok, err)`. |
| `host.Ch().Ack(ctx, name, msgID)` | Not supported: returns a `not-supported` error. |
| `host.Ch().Nack(ctx, name, msgID, requeue)` | Not supported: returns a `not-supported` error. |
| `host.Ch().Publish(ctx, name, msgType, payload)` | Publish (pub/sub — all subscribers receive it). Returns message ID. |
| `host.Ch().Subscribe(ctx, name, filter)` | Not supported: the guest ABI has no push delivery; poll with `Receive`. |
| `host.Ch().Unsubscribe(subscriptionID)` | Not supported (see `Subscribe`). |
| `host.Ch().Create(ctx, name, maxSize, ttlMs)` | Create a channel (no-op if already exists). |
| `host.Ch().Delete(ctx, name)` | Delete a channel and all pending messages. |
| `host.Ch().Depth(ctx, name)` | Return number of pending (unacked) messages. |

### TinyGo WASM JSON Safety (`SafeMarshal`)

TinyGo's `encoding/json` has two known crashes in WASM builds:

1. **`float64` in `map[string]any`** → `strconv.genericFtoa` WASM trap
2. **Nested `map[string]any`** → `fmtsort.Sort` function-table mis-dispatch → `base64.decodeQuantum` trap

The Go SDK provides `plexspaces.SafeMarshal` to avoid both. Use it as the `marshal` helper in your actor code:

```go
// Replace standard marshal in your actor file:
func marshal(v any) string {
    return plexspaces.SafeMarshal(v)  // safe for float64 and nested maps
}

// Float64 values and nested maps marshal safely:
return marshal(map[string]any{
    "granularity_ratio": 2.8,      // float64 ✅
    "results": []map[string]any{   // nested via []map[string]any ✅
        {"shards": 4, "speedup": 1.0},
        {"shards": 8, "speedup": 1.88},
    },
})
```

`SafeMarshal` handles: `nil`, `bool`, `int`/`int32`/`int64`, `uint`/`uint32`/`uint64`, `float32`/`float64`, `string`, `map[string]any`, `[]any`, `[]map[string]any`, `[]string`, `[]int`, `[]int64`, `[]float64`, `map[string]string`. For other types the native build falls back to `encoding/json`; the WASM build (which must not link `encoding/json`) writes `null`. Map keys are written unsorted.

**SDK parity**: Python actors use `json.dumps` (CPython runtime, no TinyGo bugs). TypeScript actors use `JSON.stringify`. Rust actors use `serde_json`. These do not have TinyGo's broken `strconv.genericFtoa` or `fmtsort.Sort` paths — `SafeMarshal` is a Go/TinyGo-only helper.

For details and workarounds see [WASM Deployment: TinyGo JSON Traps](wasm-deployment.md#float64-in-mapstringany-causes-wasm-trap-critical).

### WASM Component Model Architecture

The Go SDK implements the WASM Component Model canonical ABI directly in `exports.go`:

- **`cabi_realloc`**: Memory allocation for host-to-guest string passing
- **Qualified export names**: `plexspaces:actor/actor@0.1.0#init`, `#handle`, `#get-state`, `#set-state`
- **Raw uint32 signatures**: String parameters as `(ptr, len)` pairs, returns via 8-byte return area
- **`cabi_post_*` cleanup functions**: Called by host after reading return values

This eliminates the need for `--dummy-names legacy` in `wasm-tools component embed` and ensures proper matching between TinyGo exports and the WIT interface.

### Testing

The SDK includes comprehensive tests that run natively (not in WASM) using stub implementations of all host functions. Tests cover:
- Actor interface and BaseActor state round-trip
- ActorRouter prefix matching and longest-match-wins logic
- Host function stubs for all capabilities (KV, PG, Locks, Blobs, TupleSpace)
- Error handling and HostError type
- `SafeMarshal`: float64 values, nested maps, `[]map[string]any`, NaN/Inf, special string escapes, all primitive types

### Examples

| Example | Pattern | Actors | Features |
|---------|---------|--------|----------|
| `migrating_erlang_otp` | Erlang GenServer | 1 (RateLimiter) | Sliding window algorithm, benchmarking |
| `migrating_cloudflare_workers` | Cloudflare Durable Objects | 2 (ChatRoom, RateLimiter) | ActorRouter, KV store, fan-out |
| `migrating_gosiris` | Gosiris Actor Model | 2 (Sensor, Aggregator) | Process groups, polling, anomaly detection |

---

## Collective / Parallel Shard-Group APIs

All SDKs expose five collective operations that map directly to MPI-style
primitives.  These are high-level wrappers over shard groups; the framework
handles fan-out, reduction, and broadcast internally.  Business logic stays in
`crates/actor/src/parallel.rs`; the SDK layers pass through to the actor
service without duplicating reduction logic.

### MPI → PlexSpaces API Mapping

| MPI Operation | PlexSpaces API | Semantics |
|---------------|---------------|-----------|
| `MPI_Bcast` | `BroadcastShardGroup` | Leader → all shards (fan-out) |
| `MPI_Scatter` + `MPI_Gather` | `ScatterGather` | Per-shard query, aggregate results |
| `MPI_Reduce` | `ReduceShardGroup` | Map + built-in reduction; result at leader |
| `MPI_Allreduce` | `AllReduceShardGroup` | Reduce + broadcast result to ALL shards |
| `MPI_Barrier` | `BarrierShardGroup` | Synchronise all shards at a named point |
| `MPI_Comm_spawn` | `SpawnActors` | Batch actor creation (N replicas via `instances_count`) |

### Barrier

`BarrierShardGroup` drains the group's mailboxes: each shard acknowledges a framework barrier
message in mailbox order, so every message sent to it earlier has been processed when it acks.
It is a per-coordinator drain, not a rendezvous between coordinators.

| Request field | Meaning |
|---------------|---------|
| `barrier_id` | Required, names the barrier; rounds are tracked per id |
| `round` | `0` = next round; the next round or a repeat of the last completed one is accepted, anything else is `FAILED_PRECONDITION`. Coordinators passing the same explicit round all succeed. |
| `min_acks` | Shards that must ack, `0` = all; the call returns at that quorum |
| `timeout_ms` | Time each shard has to ack |

The response (a dict in the Go/Python/TypeScript SDKs, the proto response in Rust) has `round`
(the round that ran), `arrived_shards` and `missing_shard_ids` (actor ids of shards that had not
acked at return, non-empty only when `min_acks` is below the shard count) next to
`shard_responses` and `stats`. A failed barrier records no round, so retry with the same round.
Groups are scoped to the caller's tenant and namespace; another scope's group is `NOT_FOUND`.

### Built-in Reductions

`ReduceShardGroup` and `AllReduceShardGroup` accept these `reduction` strings:
`"sum"`, `"min"`, `"max"`, `"product"`, `"concat"`, `"bool_and"`, `"bool_or"`.

### Cross-SDK Examples

The same benchmark across all four SDKs — see
`examples/go/apps/mpi_collectives/README.md` for the full architecture and
sequence diagrams.

**Go (WASM)**
```go
// Phase 1: MPI_Bcast
host.BroadcastShardGroup(plexspaces.BroadcastShardGroupRequest{
    GroupID: groupID,
    Message: map[string]any{"round": r, "scale": scale},
    MinAcks: workerCount, TimeoutMs: 30000,
})

// Phase 3: MPI_Reduce
resp, _ := host.ReduceShardGroup(plexspaces.ReduceShardGroupRequest{
    GroupID: groupID, MapFunction: map[string]any{"round": r},
    Target: "partial_sum", Reduction: "sum",
    MinResponses: workerCount, TimeoutMs: 30000,
})
total := resp["result"].(float64)

// Phase 4: MPI_Allreduce (reduce + broadcast "event" to all workers)
host.AllReduceShardGroup(plexspaces.AllReduceShardGroupRequest{
    GroupID: groupID, MapFunction: map[string]any{"round": r},
    Target: "partial_sum", Reduction: "sum",
    MinResponses: workerCount, TimeoutMs: 30000,
})
// Workers receive message_type="event" with payload=global_sum

// Phase 5: MPI_Barrier (rounds are sequential per barrier_id; Round 0 = next)
host.BarrierShardGroup(plexspaces.BarrierShardGroupRequest{
    GroupID: groupID, BarrierID: "round-barrier",
    Round: 0, MinAcks: workerCount, TimeoutMs: 30000,
})
```

**Python (WASM)**
```python
# MPI_Reduce
resp = host.reduce_shard_group({
    "group_id": group_id, "message_type": "partial_reduce",
    "map_function": {"round": r},
    "target": "partial_sum", "reduction": "sum",
    "min_responses": worker_count,
})
total = resp["result"]
```

**TypeScript (WASM)**
```typescript
const resp = host.reduceShardGroup({
    groupId: groupId, messageType: "partial_reduce",
    mapFunction: { round: r },
    target: "partial_sum", reduction: "sum",
    minResponses: workerCount,
});
const total = resp.result;
```

**Rust (SDK)**
```rust
let resp = shard_client.reduce(
    &group_id,
    call_message(json!({ "round": r })),
    CollectiveReduction::CollectiveReductionSum,
    Some("partial_sum"),
    worker_count,
).await?;
```

### Worker-side Dispatch

Workers dispatch on `message_type` in their `Handle` method:

```go
func (w *WorkerActor) Handle(from, msgType, payload string) string {
    switch msgType {
    case "apply_broadcast":  // BroadcastShardGroup
        ...
    case "process_scatter_chunk": // ScatterGather
        ...
    case "partial_reduce":   // ReduceShardGroup / AllReduceShardGroup map phase
        return marshal(map[string]any{"partial_sum": w.LastPartialSum, ...})
    case "event":            // AllReduceShardGroup broadcast-back
        // payload is the JSON-encoded reduced value (e.g. 42.5)
        w.LastReducedSum = parseFloat(payload)
        ...
    }
}
```

`AllReduceShardGroup` broadcasts the reduction result back to all workers with
`message_type="event"` and header `plexspaces-collective-op=all-reduce-result`.

---

## Remote API Boundary

Remote access is provided by the framework's proto-first HTTP/gRPC APIs, not by reimplementing framework behavior inside the SDKs. The intended layering is:

- **Core crates** own business logic, actor lifecycle, routing, durability, placement, and coordination.
- **SDKs** are local decorators that remove boilerplate for embedded and WASM usage through ServiceLocator and WIT.
- **Remote clients** are generated or hand-authored against the proto contracts and call the thin HTTP/gRPC service layer when out-of-process access is required.

This keeps local SDK use fast and consistent, preserves one implementation of the framework semantics, and lets Python, TypeScript, Go, and Rust share the same proto-first data model for remote interoperability.

This allows external applications to interact with PlexSpaces without being WASM actors.

---

## Comparison with Other Frameworks

| Feature | PlexSpaces SDK | Ray | Temporal | Orleans |
|---------|---------------|-----|----------|---------|
| Decorator | `@actor` | `@ray.remote` | `@workflow.defn` | Interface |
| State | `state()` | Class attrs | N/A | Grain state |
| Handlers | `@handler()` | Methods | `@activity.defn` | Methods |
| Build | WASM | Python | Docker | .NET |
| Runtime | PlexSpaces | Ray Cluster | Temporal Server | Orleans Silo |
| Multi-language | ✅ WASM | Python only | ✅ | .NET only |

---

## SDK Directory Structure

```
sdks/
├── README.md              # Overview
├── python/
│   ├── plexspaces/        # SDK package
│   │   ├── generated/     # Proto-generated (betterproto); from make proto / make proto-python
│   │   ├── __init__.py    # Exports
│   │   ├── decorators.py  # @actor, @handler, state()
│   │   ├── workflow.py    # RetryConfig + helpers (uses generated when available)
│   │   ├── runtime.py     # WIT wrapper generator
│   │   └── host.py        # Host function wrappers
│   ├── plexspaces_cli/    # CLI tool
│   │   └── build.py       # plexspaces-py build
│   ├── examples/          # SDK examples
│   ├── tests/             # Unit tests (pytest)
│   ├── pyproject.toml     # Package config
│   └── README.md          # Python SDK docs
├── typescript/            # TypeScript SDK (inheritance-based)
│   ├── src/
│   │   ├── generated/proto/  # ts-proto output; from make proto / make proto-typescript
│   │   ├── proto.ts       # Re-exports selected proto types
│   │   ├── actor.ts       # PlexSpacesActor base class
│   │   ├── host.ts        # Host function wrappers
│   │   └── index.ts       # Exports
│   ├── package.json
│   └── README.md          # TypeScript SDK docs
├── rust/                  # Rust SDK (native and WASM actor decorators; workspace members)
│   ├── plexspaces-sdk/    # Re-exports, spawn helpers, typed refs, WASM-safe SDK surface
│   └── plexspaces-sdk-macros/  # #[actor], #[gen_server_actor], #[plexspaces_handlers], etc.
└── go/                    # Go SDK (TinyGo WASM actors)
    └── plexspaces/
        ├── proto/         # Generated Go packages (make proto / make proto-go)
        ├── actor.go       # Actor interface + BaseActor
        ├── host.go        # Host function wrappers (Host singleton); ParseErrorDetail
        ├── host_imports.go # WIT wasmimport directives (TinyGo)
        ├── host_stubs.go  # Native/test stub implementations
        ├── exports.go     # WASM Component Model canonical ABI exports
        ├── router.go      # ActorRouter for multi-actor modules
        └── plexspaces_test.go # Unit tests
```

---

## See Also

- [Python SDK README](../sdks/python/README.md) - Python SDK details
- [TypeScript SDK README](../sdks/typescript/README.md) - TypeScript SDK details
- [Go SDK README](../sdks/go/README.md) - Go SDK entry point
- [Testing Guide](testing.md) - `make test` (workspace + polyglot SDK tests)
- [WASM Deployment Guide](wasm-deployment.md) - Deploying WASM actors (Python, TypeScript, Rust, Go)
- [Polyglot Development Guide](polyglot.md) - WASM development in multiple languages
- [Getting Started](getting-started.md) - Quick start guide
- [Examples](../examples/README.md) - Example gallery (including Rust SDK examples)
- [Architecture](architecture.md) - System architecture
- [Detailed Design](detailed-design.md) - Behaviors (crates/actor/src/behavior), facets (BuiltInFacetType, impl locations)
- [Actor crate README](../crates/actor/README.md) - Actor crate; behaviors live in `crates/actor/src/behavior/` (call/cast and GenServer default)
