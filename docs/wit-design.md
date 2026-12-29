# WIT Design

WIT (WebAssembly Interface Types) files describe the boundary between a WASM actor and the node: what the actor exports and which host functions it may call.
This page lists every file in `wit/plexspaces-actor/`, what each interface does, and why the boundary is shaped this way. How actors use it: [polyglot](polyglot.md).

## Contents

1. [Design rules](#1-design-rules)
2. [Worlds](#2-worlds)
3. [Files in actor-world](#3-files-in-actor-world)
4. [Files in the typed plexspaces-actor world](#4-files-in-the-typed-plexspaces-actor-world)
5. [Shared types](#5-shared-types)
6. [Changing a WIT file](#6-changing-a-wit-file)

---

## 1. Design rules

- **Bytes at the boundary.** `payload` is `list<u8>`. Actor messages carry JSON; structured framework requests (shard groups, registry, task records, pool handles) carry protobuf wire bytes whose models live in `proto/`. The SDKs do the encoding, so guests never hand-build it. Rejected alternative: rich WIT types for every call, because each new field would then need a WIT change in every language.
- **The host owns identity.** Tenant, namespace and node come from the deployment, not from the guest. A tenant or namespace written inside a request, or in the typed world's `context` record, is ignored. See [security](security.md).
- **One error type.** `actor-error` is a string. Host errors keep a stable prefix (for example `not-configured`, `invalid-argument`, `limit-exceeded`, `conflict`, `storage`) so SDKs can match on it.
- **Small interfaces.** The polyglot host surface is split into focused `host-*` files so a guest imports only what it uses and each interface can evolve alone.
- **Policy stays on the host.** Outbound HTTP, retries and circuit breaking run in the node, so behavior does not drift between languages ([services](services.md)).
- **ABI alignment.** Functions returning `result<u64, ...>` or `result<s64, ...>` need 8-byte aligned return areas. TinyGo's shared return buffer is typed `[2]uint64` for that reason; a misaligned buffer traps in the host call. New `host-*` interfaces should return 4-byte-aligned results (string, `list<u8>` or unit) where possible, as `host-tasks` does.

---

## 2. Worlds

A world is a named set of imports (host provides) and exports (actor provides). Both are defined in `world.wit`, package `plexspaces:actor@0.1.0`.

| World | Used by | Exports | Imports |
|---|---|---|---|
| `actor-world` | Every deployable actor (Go, Python, TypeScript, Rust SDKs) | `actor` | `host-logging`, `host-actor`, `host-kv`, `host-ts`, `host-locks`, `host-blob`, `host-pool`, `host-shard`, `host-http`, `host-durability`, `host-tasks`, `channels`, `outbox`, `registry` |
| `plexspaces-actor` | Typed, WIT-native actors (reference surface) | `native-actor` | `logging`, `messaging`, `tuplespace`, `channels`, `outbox`, `durability`, `workflow`, `blob`, `keyvalue`, `process-groups`, `locks`, `registry` |

```mermaid
flowchart LR
    G["Guest actor"] -->|"exports actor: init, handle, get-state, set-state"| N["Node (wasmtime)"]
    N -->|"imports host-kv, host-actor, host-shard, ..."| G
```

Build against `actor-world` (`wasm-tools component embed wit/plexspaces-actor -w actor-world ...`, or `jco componentize ... -n actor-world`). The host side is implemented in `crates/wasm-runtime` (`simple_component_host.rs` for `actor-world`, `component_host.rs` for the typed world, `host_functions.rs` bridging to services).

---

## 3. Files in actor-world

| File | Interface | What it does |
|---|---|---|
| `deployable-actor.wit` | `actor` | What a guest implements: `init(config)`, `handle(from-actor, msg-type, payload)`, `get-state()`, `set-state(state)` |
| `host-logging.wit` | `host-logging` | `log(level, message)`, `now-ms()` |
| `host-actor.wit` | `host-actor` | `send`, `ask` (with timeout), `self-id`, `spawn`, `stop`, `link`, `unlink`, `monitor`, `demonitor`, `send-after`, and process groups: `pg-join`, `pg-leave`, `pg-members`, `pg-broadcast` |
| `host-kv.wit` | `host-kv` | Key-value: `kv-get`, `kv-put`, `kv-delete`, `kv-list`, TTL variants, `kv-cas`, `kv-increment`, `kv-multi-get`, `kv-multi-put`; durable alarms: `alarm-set`, `alarm-get`, `alarm-delete` |
| `host-ts.wit` | `host-ts` | TupleSpace: `ts-write`, `ts-read`, `ts-take`, `ts-read-all` (protobuf requests) |
| `host-locks.wit` | `host-locks` | `lock-acquire`, `lock-release`, `lock-renew` with a lease in seconds |
| `host-blob.wit` | `host-blob` | `blob-upload`, `blob-download`, `blob-delete`, `blob-list` |
| `host-pool.wit` | `host-pool` | Elastic pool: `pool-checkout`, `pool-checkin`, `pool-get-metrics` |
| `host-shard.wit` | `host-shard` | Shard groups and collectives (`create-shard-group`, `bulk-update-shard-group`, `map-shard-group`, `scatter-gather`, `broadcast-shard-group`, `reduce-shard-group`, `all-reduce-shard-group`, `barrier-shard-group`), `spawn-actors`, and per-node `application-metrics-add`, `application-get-metrics`, `application-get-status` |
| `host-http.wit` | `host-http` | `http-fetch(link-name, method, path-and-query, request)` through a named service link |
| `host-durability.wit` | `host-durability` | The actor's own event log (`journal-append`, `journal-append-batch`, `journal-read`, `journal-last-sequence`, `journal-compact`, `is-replaying`) and replay-safe side effects (`side-effect-lookup`, `side-effect-record`, `side-effect-record-failure`) and `mark-changed`. Only works when the app declares the `durability` facet |
| `host-tasks.wit` | `host-tasks` | Background tasks: `task-submit(queue, method, payload, idempotency-key, delay-ms)`, `task-get`, `task-cancel`; tenant and namespace are the caller's |
| `channels.wit` | `channels` | Queues and pub/sub: `channel-send`, `channel-send-with-options`, `channel-receive`, `channel-publish`, `channel-subscribe`, `channel-unsubscribe`, `channel-ack`, `channel-nack`, `channel-create`, `channel-delete`, `channel-depth` |
| `outbox.wit` | `outbox` | Store-and-forward: `outbox-dispatch` (direct send first, outbox if configured), `outbox-status` |
| `registry.wit` | `registry` | Discovery: `register`, `unregister`, `lookup`, `lookup-by-alias`, `discover`, `heartbeat` (protobuf requests and paged responses) |

`host.wit` holds only a comment that points to these files. Files `actor-world` shares with the typed world: `channels.wit`, `outbox.wit`, `registry.wit`, `types.wit`.

---

## 4. Files in the typed plexspaces-actor world

These take a `context` record (tenant, namespace, headers) first, which the host ignores in favor of the deployment identity.

| File | Interface | What it does |
|---|---|---|
| `actor.wit` | `native-actor` | Exports: `init`, `handle-message`, `snapshot-state`, `shutdown`, plus optional behavior hooks `handle-call`, `handle-cast`, `handle-info`, `handle-event`, `handle-transition`, `get-state`, `post-init`, `pre-suspend`, `post-resume` |
| `messaging.wit` | `messaging` | `tell`, `ask`, `reply`, `forward`, `spawn`, `stop`, `link`, `unlink`, `monitor`, `demonitor`, `self-id`, `parent-id`, `now`, `sleep`, `send-after`, `cancel-timer` |
| `tuplespace.wit` | `tuplespace` | `write`, `write-with-ttl`, `read`, `read-blocking`, `read-all`, `take`, `take-blocking`, `count`, `subscribe`, `unsubscribe`, `compare-and-swap` with typed tuple and pattern fields |
| `keyvalue.wit` | `keyvalue` | `get`, `put`, `put-with-ttl`, `delete`, `exists`, `list-keys`, `compare-and-swap`, `increment`, `watch`, `unwatch` |
| `blob.wit` | `blob` | `upload`, `download`, `delete`, `exists`, `list-blobs`, `metadata`, `copy` |
| `locks.wit` | `locks` | `acquire`, `try-acquire`, `renew`, `release`, `get-lock` |
| `process-groups.wit` | `process-groups` | `create-group`, `delete-group`, `join-group`, `leave-group`, `get-members`, `get-local-members`, `list-groups`, `publish-to-group` |
| `durability.wit` | `durability` | `persist`, `persist-batch`, `checkpoint`, `get-sequence`, `get-checkpoint-sequence`, `is-replaying`, `cache-side-effect`, `read-journal`, `compact` |
| `workflow.wit` | `workflow` | `start-workflow`, `signal-workflow`, `query-workflow`, `await-workflow`, `schedule-activity`, `sleep`, `get-workflow-context` |
| `logging.wit` | `logging` | `log`, `log-with-fields`, `trace` to `error`, tracing spans (`start-span`, `end-span`, `add-span-event`) |
| `types.wit` | `types` | Shared types, below |

---

## 5. Shared types

From `types.wit`:

| Type | Definition |
|---|---|
| `actor-id` | `string` (canonical id) |
| `payload` | `list<u8>` |
| `actor-error` | `string` |
| `message-id`, `correlation-id` | `string` |
| `timestamp`, `duration-ms` | `u64` |
| `tuple-field` | variant: `string-val`, `int-val`, `float-val`, `bytes-val`, `bool-val`, `null-val` |
| `pattern-field` | variant: `exact`, `any`, `typed`, `predicate` |
| `message` | record: id, from-actor, msg-type, payload, correlation-id, timestamp, headers |
| `spawn-options` | record: actor-id, labels, mailbox-size, durable, supervisor |
| `context` | record: tenant-id, namespace, headers |

---

## 6. Changing a WIT file

1. Edit the file in `wit/plexspaces-actor/`; keep one canonical interface per capability.
2. Update the host implementation in `crates/wasm-runtime` and the guest wrappers in the SDKs (`sdks/go`, `sdks/python`, `sdks/typescript`, `sdks/rust`).
3. If a request or response is protobuf, change the `.proto` first and run `make proto`.
4. Rebuild the examples that use the call and run their `test.sh`.

Outbound service links and the HTTP client behavior (timeouts, retries, circuit breaker, secrets by environment variable name) are described in [services](services.md). Related: [wasm-deployment](wasm-deployment.md), [architecture](architecture.md).
