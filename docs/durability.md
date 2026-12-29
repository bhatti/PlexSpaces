# Durability and Journaling

A durable actor survives a crash. Every message it handles is written to a journal first, so after a restart the runtime rebuilds its state by replaying the journal.
Durability is optional: an actor without the `durability` facet pays no journaling cost.
Code: `crates/journaling/src` (facet, storage), `crates/actor/src/actor_instance/replay.rs` (replay glue).

## Contents

- [Concepts](#concepts)
- [Turning durability on](#turning-durability-on)
- [How a message is journaled and replayed](#how-a-message-is-journaled-and-replayed)
- [Skipping unchanged messages](#skipping-unchanged-messages)
- [Side effects with `ctx.run`](#side-effects-with-ctxrun)
- [Checkpoints, truncation, schema versions](#checkpoints-truncation-schema-versions)
- [Delivery semantics](#delivery-semantics)
- [Durable mailbox (channel-backed)](#durable-mailbox-channel-backed)
- [WASM Actor Durability](#wasm-actor-durability)
- [Reminders](#reminders)
- [Storage backends](#storage-backends)
- [Failure cases](#failure-cases)
- [DurabilityConfig](#durabilityconfig)

Related: [actor system](actor-system.md), [message routing](message-routing.md), [SDK](sdk.md), [polyglot](polyglot.md), [concepts](concepts.md).

---

## Concepts

| Term | Meaning |
|---|---|
| **Journal** | Append-only log per actor. Each entry has a sequence number that is never reused. |
| **DurabilityFacet** | The facet (plug-in) that writes the journal around each handler call and restores state on start. |
| **Checkpoint** | A snapshot of the actor's state. Recovery loads the newest one and replays only the journal after it. |
| **Replay** | Re-running journaled messages through the actor's own `handle_message` to rebuild state. |
| **Side effect** | Anything outside the actor: an HTTP call, a database write, a random number. |
| **`ctx.run`** | Wraps a side effect so its result is journaled and returned from the journal on replay instead of running again. |

Replay only gives the same state if handlers are **deterministic**: same messages in, same state out. Put anything non-deterministic (clock, random, network) inside `ctx.run`.

---

## Turning durability on

Declare the facet on the actor and spawn it with journal storage. Adapted from `examples/rust/embedded/bank_account`:

```rust
use plexspaces_sdk::{gen_server_actor, spawn_with_storage, JournalStorage, SqliteJournalStorage};
use std::sync::Arc;

#[gen_server_actor(facets = ["durability"])]
struct BankAccount { /* state */ }

let storage: Arc<dyn JournalStorage> = Arc::new(SqliteJournalStorage::new(":memory:").await?);
let account = spawn_with_storage(&ctx, service_locator, "account-123", "accounts",
                                 BankAccount::new("account-123"), storage).await?;
```

Use a file path or PostgreSQL instead of `":memory:"` in production. `ctx` is a `RequestContext` with a real tenant and namespace.

For checkpoints the actor's behavior implements two hooks (defaults do nothing): `capture_checkpoint_state` returns the bytes to save, `restore_checkpoint_state` loads them back (`crates/actor/src/actor_types.rs`). Without them, recovery relies on journal replay alone.

**Tenant scope.** The journal is partitioned by the tenant and namespace the actor was spawned under. Two tenants can use the same actor id and never see each other's entries. An actor attached without a tenant fails to activate.

---

## How a message is journaled and replayed

```mermaid
sequenceDiagram
    participant L as Actor loop
    participant F as DurabilityFacet
    participant J as JournalStorage
    participant H as Handler
    L->>F: before_method
    F->>J: append MessageReceived
    L->>H: handle message
    H->>F: ctx.run step finishes
    F->>J: append SideEffectExecuted
    H-->>L: result
    L->>F: after_method (or on_error)
    F->>J: append MessageProcessed
    Note over F,J: crash and restart
    F->>J: load checkpoint, read entries after it
    F->>H: replay each message in order
    H->>F: ctx.run returns journaled result
```

**Normal run.** The facet journals `MessageReceived` (payload and headers), then each `ctx.run` step as it completes, then `MessageProcessed`. If the handler failed, `MessageProcessed` records the failure. The entry is also closed if a later facet rejects the message, so recovery never replays a message the handler did not run.

**Recovery** (in the facet's `on_attach`):

1. Load the latest checkpoint, check its schema version, decompress it.
2. Restore state through the checkpoint hook.
3. Read only the journal entries after the checkpoint.
4. Replay each message through the handler, in order. Messages whose original run failed are skipped. The message in flight at the crash is replayed and finishes live.
5. Each `ctx.run` step is answered from the journal. A step that had not completed runs for the first time.
6. Rebuild durable promises from the same entries.

If any step fails (incompatible checkpoint, a completed message that no longer replays, storage error), activation fails and the facet stays detached. While a replay runs the actor's replay signal is set, so a behavior can suppress external effects (`ActorReplayHandler` in `replay.rs`).

---

## Skipping unchanged messages

By default every message is journaled, so a heartbeat that changes nothing still writes two rows. With `journal: "on_change"` the facet holds `MessageReceived` back and writes the message only if:

- the handler ran a `ctx.run` step, or
- the handler called `ctx.mark_changed()`, or
- the handler failed.

A kept message is written as one batch (`MessageReceived`, any steps, `MessageProcessed`). Any other message writes nothing, so it also does not count toward the next checkpoint.

With `cache_side_effects: false`, `ctx.run` steps are not journaled, so they do not keep a message either; call `mark_changed()` for such messages.

Recovery replays only journaled messages, so **a handler that changes state without calling `mark_changed()` loses that change after a crash** until the next checkpoint captures the state. Use `on_change` only for actors whose handlers say when they change state; keep `all` otherwise.

On a file SQLite journal one unchanged heartbeat costs about 110 µs and two rows in `all` mode and about 0.2 µs and no rows in `on_change` mode (`actor_bench --sections durable`, see [performance](performance.md#durable-facet-cost-per-message---sections-durable)).

## Side effects with `ctx.run`

```rust
// needs a `plexspaces-journaling` dependency in Cargo.toml
use plexspaces_journaling::SideEffectType;

#[handler("charge")]
async fn charge(&mut self, ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
    let receipt = ctx
        .run("payment", SideEffectType::SideEffectTypeExternalCall, || async {
            payment_api.charge(payment_id, amount, idempotency_key).await // Result<Vec<u8>, E>
        })
        .await
        .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
    Ok(json!({ "ok": true }))
}
```

- Types: `SideEffectType` has `ExternalCall`, `DatabaseQuery`, `FileIo`, `RandomGeneration`, and more (`journaling.proto`).
- Without the durability facet, `ctx.run` just runs the operation, so one handler works for durable and non-durable actors.
- **Step identity** is position inside the message: first `ctx.run` is step 0, next is step 1. Names may repeat. On replay the name must match the journaled step, otherwise replay fails with `SideEffectError::Diverged` (the handler is not deterministic). A step that was never journaled in a completed message fails with `NotJournaled`. The other `SideEffectError` variants are `Failed`, `OutsideMessage` (called outside a message), `StaleStep`, `OutOfOrder` and `Journal`; see [SDK](sdk.md).
- A step whose operation failed is journaled with its error and fails the same way on replay.
- Set `cache_side_effects: false` and `ctx.run` runs every time and journals nothing.

---

## Checkpoints, truncation, schema versions

- **When**: after a message, once `checkpoint_interval` entries (messages, steps, promises) were written since the last checkpoint, or `checkpoint_timeout_secs` passed. Also on graceful stop and when a linked actor's EXIT signal is handled, unless one exists at the current sequence.
- **Why**: recovery cost is bounded by the interval, not the actor's lifetime.
- **Compression**: optional zstd or snappy, behind the Cargo features `compression-zstd` / `compression-snappy`.
- **Retention**: keeps the newest `checkpoint_retention_count` (default 2; `0` keeps all). DynamoDB keeps one per actor.
- **Truncation**: with `auto_truncate`, entries up to the checkpoint's sequence are deleted. Pending durable promises are re-journaled first. Sequence numbers still never repeat.
- **Schema versioning**: each checkpoint is stamped with `state_schema_version`. A checkpoint with a newer or missing version is rejected on load, so bump the version when your state layout changes incompatibly.

**Durable promises**: `create_promise` / `resolve_promise` journal under one lock, so a promise id is created once and resolves once (`JournalError::Conflict` otherwise). At most 10,000 may be pending; the latest 1024 resolved ones are kept in memory.

---

## Delivery semantics

| Situation | Guarantee |
|---|---|
| Message in flight at a crash | At-least-once: replayed and finished live |
| `ctx.run` step completed before the crash | Effectively once: journaled result returned, operation not re-run |
| `ctx.run` step in flight at the crash | At-least-once: may run again, so make it idempotent |
| Handler returned an error | Journaled as failed, not re-run on recovery |
| Journal sequence | Never reused, even after truncation |

Pass an idempotency key to external APIs (as in the example above) because an in-flight step can run twice.

---

## Durable mailbox (channel-backed)

A separate feature from the facet: the actor's **inbox** can live in a durable channel so queued messages survive a restart. Enable with `ActorConfig.enable_persistence` (`actor_runtime.proto`). Creation fails with `MailboxError::PersistenceUnavailable` if the channel backend cannot persist, acknowledge and redeliver, rather than silently falling back to memory.

```mermaid
sequenceDiagram
    participant P as Producer
    participant C as Durable channel
    participant M as Mailbox
    participant A as Actor
    P->>C: send (persisted)
    C->>M: claim for visibility timeout
    M->>A: deliver
    A-->>M: handler ok
    M->>C: ack (delete)
    A-->>M: handler error
    M->>C: nack (requeue or dead letter)
```

### Delivery guarantee

- **At-least-once**: a claimed message that is neither acked nor nacked becomes visible again when the claim expires (`ChannelConfig.visibility_timeout`, default 30 s).
- **Failure**: nack requeues with `delivery_count + 1`, or dead-letters once the retry policy is spent.
- **Dedup (opt-in)**: with `ActorConfig.mailbox.idempotency.enabled`, a redelivered message whose `idempotency_key` already completed is acked and skipped. Handlers must still be idempotent: a crash can fall between the side effect and the ack.
- Control messages (`__EXIT__`, `__DOWN__`) bypass the channel.

Channel providers, the full queue contract and the persistence table: [channel README](../crates/channel/README.md#queue-contract).

---

## WASM Actor Durability

Go, Python, TypeScript and Rust-WASM actors use the same facet. The runtime asks the guest for its state through the WIT interface (`wit/plexspaces-actor/deployable-actor.wit`):

```wit
get-state: func() -> result<payload, actor-error>;      // protobuf bytes
set-state: func(state: payload) -> result<_, actor-error>;
```

### Durability Facet Parameter (Polyglot SDKs)

Enable it by declaring `facets=["durability"]` in the SDK and setting `durability_enabled` in the deployment's WASM config (`WasmConfig`, default off). Python sketch (see `examples/python/apps/bank_account`):

```python
def get_state(self) -> bytes:   return self.state.SerializeToString()
def set_state(self, b: bytes):  self.state.ParseFromString(b)
```

### Guest event log and side effects (`host-durability`)

A guest can also keep its own event log and memoize side effects (`wit/plexspaces-actor/host-durability.wit`; host code `crates/wasm-runtime/src/guest_journal.rs`). Calls fail with `not-configured` unless the application declared the `durability` facet. SDK names: [SDK guide](sdk.md#hostdurability--hostdurability--event-log-and-replay-safe-side-effects).

| Call | Meaning |
|---|---|
| `journal-append` / `journal-append-batch` | Append events; returns the (last) sequence. Max 100 events per batch, 256 KiB per event, 256 bytes per event type |
| `journal-read(from, limit)` | Up to 100 events with sequence >= `from`; `next_sequence` is 0 on the last page |
| `journal-last-sequence` | Newest sequence, 0 if empty |
| `journal-compact(through)` | Delete events through the sequence; the newest always stays |
| `is-replaying` | True during crash replay and while the instance is re-created after a message |
| `side-effect-lookup` / `side-effect-record` / `side-effect-record-failure` | Two-phase memoization |
| `mark-changed` | Keep this message in a `journal: "on_change"` journal (a side effect does it too); Go `MarkChanged`, Python `mark_changed`, TypeScript `markChanged`, Rust `mark_changed` |

Design decisions:

- **Only your own log.** A guest sees its own actor's events (the `actor_events` table), scoped by the deploy-time tenant and namespace, never by names the guest passes. It cannot touch the facet's journal or checkpoints.
- **Appends are no-ops while replaying**, so re-running a handler never duplicates events.
- **Two-phase side effects**, because a guest cannot hand the host a closure: `side-effect-lookup(name)` returns the journaled result, or `none` meaning "run it, then record it". Order within a message identifies the step; a different effect than the journal holds fails with `side-effect-diverged`. Without a durable recorder, lookup returns `none` and record does nothing, so the same guest code runs anywhere.
- **`init()` is outside the message's scope.** The instance is re-created between a message's start and its handler; an effect in `init()` runs unjournaled and cannot steal a step from the message.
- **Errors** have stable prefixes: `not-configured`, `invalid-argument`, `limit-exceeded`, `conflict`, `storage`, `side-effect-failed`, `side-effect-diverged`. Storage detail goes to the host log only.
- **Growth cap**: 10,000 events per actor (`MAX_LOG_EVENTS`). A further append fails with `limit-exceeded` until the guest compacts. The cap is soft: concurrent appends can overshoot slightly.
- **Storage** is the node's journal storage (SQLite or PostgreSQL, from `runtime.db`).

---

## Reminders

A **reminder** wakes an actor at a future time and survives restarts. `ReminderFacet` registers them (`register_reminder`, `unregister_reminder`, `list_reminders`) in the actor's tenant and namespace; a node-owned `ReminderService` polls for due ones about every second, activates a deactivated virtual actor if needed, and sends `ReminderFired`.

- **Delivery is at-least-once.** A dispatcher first claims a due reminder with a lease (compare-and-set on the fire time), so only one of several nodes sharing the database delivers it. A failed send is retried after the lease expires; a slow handler can see a duplicate, so handlers must be idempotent.
- **Retry is bounded**: after 10 consecutive failed attempts the reminder is deleted.
- Run NTP on all nodes: clock skew far below the lease is assumed.
- Contrast with `TimerFacet`: timers are transient (cancelled when the actor detaches or exits), reminders are durable.
- Details and metrics: [journaling README](../crates/journaling/README.md), `plexspaces_journaling_reminders_total` in [metrics](metrics.md). Example: `examples/rust/embedded/reminders`.

---

## Storage backends

All backends implement the `JournalStorage` trait (`crates/service-traits/src/journal_storage.rs`), which holds entries, checkpoints, events and reminders.

| Backend | Type | Cargo feature | Notes |
|---|---|---|---|
| SQLite | `SqliteJournalStorage` | `sqlite-backend` (default) | `":memory:"` for tests, file path for single node |
| PostgreSQL | `PostgresJournalStorage` | `postgres-backend` | Shared, multi-node |
| DynamoDB | `DynamoDBJournalStorage` | `ddb-backend` | One checkpoint per actor; some global statistics unsupported. Keys are length-prefixed `tenant/namespace/actor`; key schema, GSIs and limits (400 KB items, 100-row batches) are in `crates/journaling/src/storage/ddb/mod.rs` |

`all-backends` enables all three.

---

## Failure cases

| Case | Behavior |
|---|---|
| Crash between `before_method` and `after_method` | Entry has no `MessageProcessed`: replayed on recovery, finishes live |
| Crash during a side effect | Step not journaled: runs again (at-least-once) |
| Handler error | Journaled as failed, skipped on replay |
| Corrupt or too-new checkpoint | Activation fails; the facet stays detached |
| Journal storage error while journaling | The message fails; nothing is reported as processed |
| Replay of a changed handler | `Diverged` error: do not rename or reorder `ctx.run` steps for actors with live journals |

---

## DurabilityConfig

Config is JSON passed to `DurabilityFacet::new(storage, config, priority)`; it is validated on attach. A negative or non-numeric value, an unknown compression, a compression whose feature is off, or `state_schema_version: 0` fails with `InvalidConfig` (no silent defaults). Parsing: `crates/journaling/src/durability_facet/config.rs`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `checkpoint_interval` | integer >= 0 | 100 | Checkpoint after this many entries (`0` disables) |
| `checkpoint_timeout_secs` | integer >= 0 | none | Also checkpoint after this many seconds |
| `replay_on_activation` | bool | true | Restore and replay on attach |
| `cache_side_effects` | bool | true | Journal and serve `ctx.run` steps |
| `compression` | enum value | 1 | `1` none, `2` zstd, `3` snappy |
| `state_schema_version` | integer >= 1 | 1 | Stamp on checkpoints |
| `checkpoint_retention_count` | integer >= 0 | 2 | Checkpoints to keep (`0` = all) |
| `auto_truncate` | bool | false | Delete entries covered by a checkpoint |
| `journal` | `"all"` or `"on_change"` | `"all"` | Journal every message, or only messages that changed something (see [Skipping unchanged messages](#skipping-unchanged-messages)) |
