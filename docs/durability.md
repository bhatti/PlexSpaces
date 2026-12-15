# Durability and Journaling

**Status**: Production Ready  
**Last Updated**: 2026-10

## Overview

PlexSpaces provides **durable execution** for actors through journaling and deterministic replay, inspired by industry-leading systems like [Restate](https://www.restate.dev), Temporal, and AWS Step Functions. This enables actors to survive crashes and recover state automatically. Delivery is at-least-once for the message that was in flight at the crash and effectively-once for each completed `ctx.run` step (see [Delivery Semantics](#delivery-semantics)).

### Key Features

- **Journaling**: All actor operations (messages, side effects, state changes) are automatically journaled
- **Deterministic Replay**: Actor state is recovered through replay of journal entries
- **Checkpointing**: Periodic state snapshots for fast recovery (90%+ faster than full replay)
- **Durable Side Effects (`ctx.run`)**: External calls are journaled per step and returned from the journal during replay instead of running again
- **Failure Journaling**: A message whose handler failed is journaled as failed and is not re-run by recovery
- **Channel-Based Mailbox**: Durable channels (SQLite, PostgreSQL, Redis, SQS, Kafka) can serve as actor mailboxes with ACK/NACK
- **UDP Channels**: Best-effort multicast channels for low-latency cluster-wide messaging (no ACK/NACK)
- **Dead Letter Queue (DLQ)**: Automatic handling of poisonous messages that fail repeatedly
- **Message Recovery**: Unacked messages are automatically recovered on restart
- **Graceful Shutdown**: Channels stop accepting new messages but complete in-progress processing
- **Observability**: Comprehensive observability helpers for metrics and logging

### Design Principles

1. **Zero Overhead for Non-Durable Actors**: Durability is 100% optional via the facet pattern
2. **Deterministic Execution**: Replay produces identical results to original execution
3. **Reliability**: Handles all edge cases and failure scenarios
4. **Simple API**: Complexity is hidden - actors just work, durability is transparent
5. **Industry Best Practices**: Based on proven patterns from Restate, Temporal, and Orleans

---

## Architecture

### High-Level Architecture

```mermaid
graph TB
    subgraph Actor["Actor with DurabilityFacet"]
        AF["DurabilityFacet<br/>(Facet Pattern)"]
        AC["Actor Core<br/>(Business Logic)"]
        EC["ctx.run Recorder<br/>(Per-Step Journal)"]
    end
    
    subgraph Journaling["Journaling Layer"]
        JS["JournalStorage<br/>(SQLite/Postgres/Redis)"]
        CM["CheckpointManager<br/>(Periodic Snapshots)"]
        JE["Journal Entries<br/>(Append-Only Log)"]
    end
    
    subgraph Channel["Durable Channel (Mailbox)"]
        CH["Channel Backend<br/>(Kafka/Redis/SQLite)"]
        DLQ["Dead Letter Queue<br/>(Poisonous Messages)"]
    end
    
    AC -->|before_method| AF
    AF -->|Journal MessageReceived| JS
    AC -->|ctx.run steps| EC
    EC -->|Journal SideEffectExecuted| JS
    AF -->|after_method / on_error| JS
    JS -->|Periodic| CM
    CM -->|Save Checkpoint| JE
    
    AF -.->|Recovery| JS
    JS -->|Replay Entries| AF
    AF -->|Load Message Steps| EC
    
    CH -->|Messages| AC
    AC -->|ACK/NACK| CH
    CH -->|Failed Messages| DLQ
    
    style Actor fill:#3b82f6,stroke:#1e40af,stroke-width:3px,color:#fff
    style Journaling fill:#7c3aed,stroke:#5b21b6,stroke-width:3px,color:#fff
    style Channel fill:#10b981,stroke:#047857,stroke-width:3px,color:#000
    style AF fill:#6366f1,stroke:#4f46e5,stroke-width:2px,color:#fff
    style JS fill:#8b5cf6,stroke:#6d28d9,stroke-width:2px,color:#fff
    style CH fill:#14b8a6,stroke:#0d9488,stroke-width:2px,color:#000
```

### Component Interaction Flow

```mermaid
sequenceDiagram
    participant Client
    participant Actor
    participant DurabilityFacet
    participant Recorder as ctx.run Recorder
    participant JournalStorage
    participant CheckpointManager
    participant Channel

    Note over Client,Channel: Normal Execution Flow
    
    Client->>Channel: Send Message
    Channel->>Actor: Receive Message
    Actor->>DurabilityFacet: before_method()
    DurabilityFacet->>JournalStorage: Journal MessageReceived
    DurabilityFacet->>Recorder: Open message steps
    Actor->>Recorder: ctx.run("step", ..)
    Recorder->>JournalStorage: Journal SideEffectExecuted (as the step completes)
    alt Handler succeeded
        Actor->>DurabilityFacet: after_method()
        DurabilityFacet->>JournalStorage: Journal MessageProcessed (success)
    else Handler failed
        Actor->>DurabilityFacet: on_error()
        DurabilityFacet->>JournalStorage: Journal MessageProcessed (failure + error)
    end
    DurabilityFacet->>CheckpointManager: Check if checkpoint needed
    CheckpointManager->>JournalStorage: Save Checkpoint (if interval reached)
    Actor->>Channel: ACK Message
    
    Note over Client,Channel: Crash Recovery Flow
    
    Actor->>DurabilityFacet: on_attach() (after restart)
    DurabilityFacet->>JournalStorage: Load Latest Checkpoint
    JournalStorage-->>DurabilityFacet: Checkpoint (sequence N)
    DurabilityFacet->>JournalStorage: Replay from sequence N+1
    JournalStorage-->>DurabilityFacet: Journal Entries
    DurabilityFacet->>Recorder: Load the message's journaled steps
    DurabilityFacet->>Actor: Replay message (via ReplayHandler)
    Actor->>Recorder: ctx.run("step", ..)
    Recorder-->>Actor: Journaled result (no external call)
    DurabilityFacet->>Actor: Continue Normal Execution
```

---

## Reminders

Reminders are the durable counterpart of timers. `ReminderFacet` stores a `ReminderRegistration` in `JournalStorage` under the actor's tenant and namespace; every reminder is durable (there is no persistence flag), and detaching the facet or exiting the actor leaves it in place.

Delivery belongs to the node, not to the facet. One `ReminderService` per node (started last during service initialization, stopped by the node's shutdown sequence) polls `query_due_reminders` across all tenants every second and whenever a reminder is registered, and delivers `ReminderFired` to each owner under its own tenant and namespace, activating a deactivated virtual actor first. Because the source of truth is storage, a reminder fires after a crash, after deactivation and when the registering facet is long gone.

Several nodes can share one database. Before sending, a dispatcher takes a **lease** with `claim_due_reminder`: a compare-and-set that moves the reminder's fire time to `now + 30 s`, of which exactly one claimer wins (SQL `UPDATE ... WHERE next_fire = expected`, DynamoDB conditional `UpdateItem` of the `next_fire_ms` attribute). After a successful send it advances the reminder with a compare-and-set on the lease value (next fire `now + interval`, or delete when one-shot, at `max_occurrences`, or if the next time is not representable), so a node whose lease expired cannot overwrite the node that took over.

Delivery is **at least once**. A failed send leaves the lease in place, so the reminder is due again when it expires and is never lost; a handler that outlives the lease, or a crash between send and advance, can deliver twice, so handlers must be idempotent. Retry is bounded: the claim adds one to the reminder's stored `delivery_attempts` in the same atomic write (SQL `delivery_attempts = delivery_attempts + 1`, DynamoDB `ADD delivery_attempts :one`), a successful advance stores 0 (so the happy path has no extra write), and the lease of attempt `n` is `min(30 s * 2^n, 1 h)`, i.e. 30 s, 60 s, 120 s, ... A reminder that fails 10 consecutive attempts (failed or timed-out activation or send; a crash mid-attempt also counts) is deleted with a compare-and-set on its lease and counted as `retired`, with a warn log naming tenant, namespace, actor and reminder (never the payload). A failure that can never succeed retires the reminder at once: an actor id that is not canonical, or a send that answers `ActorSendError::NotFound` on three consecutive attempts (`GONE_RETIRE_AFTER_ATTEMPTS`, about 3.5 minutes of backoff; the retire is a compare-and-set on the held lease, so a re-registration is not lost). One answer is not proof: a registry reports an actor it does not hold in memory as not found, which also describes a virtual actor whose application is still being deployed after a restart. Any other send failure, including `Unavailable`, stays on the bounded retry, and a send to an actor on another node always counts as a plain failure (remote hops carry no error kind). Rejected: retiring on the first answer (a restart would delete live reminders) and retrying a gone actor for the whole backoff series (about 4 hours of claims and warnings per reminder). Concurrent claimers count one attempt because only the claim winner writes. `delivery_attempts` is runtime state in `ReminderState`, not part of the registration. The clock is read when a delivery starts, after it won one of the 64 concurrency permits, so queueing never shortens the lease it grants. Activation and the send are each cut off after 5 s and counted as `failed`, so a hung target cannot hold a permit or stall a pass; a tenant gets at most 64 deliveries per pass (the rest follow in an immediate next pass) so one tenant's backlog cannot monopolize the permits, and each pass starts at a random offset into the due batch so nodes polling one backlog do not all race for the same reminder. Registration rejects empty names, missing or zero intervals and intervals above the proto `Duration` maximum (315,576,000,000 s). Outcomes are counted in `plexspaces_journaling_reminders_total{tenant_id,namespace,outcome}` (`delivered`, `failed`, `claim_lost`, `retired`); see [Metrics](metrics.md).

**Clock requirement.** Fire times, leases and expiry are Unix milliseconds read from each node's own wall clock and compared across nodes through storage, so nodes must run NTP (or equivalent) with skew far below the 30 s lease (aim for under one second). A node whose clock runs ahead by `d` fires reminders up to `d` early and sees another node's lease expire `d` early, so a handler still running on the lease holder can be delivered a second time once `d` plus the handler time exceeds the lease; a node running behind only delays delivery.

**Fire-time validation.** Every producer validates fire times with `plexspaces_journaling::validate_fire_time(&Timestamp) -> JournalResult<u64>` (Unix epoch to 9999-12-31, `nanos` in range; returns milliseconds); storage backends reject out-of-range values with `JournalError::Configuration` instead of wrapping. SQL backends compare the stored `(next_fire_time_seconds, next_fire_time_nanos)` pair with a row comparison served by one partial index on those columns; DynamoDB keeps the fire time only in the `next_fire_ms` attribute (the stored message omits it), so a claim is a single conditional `UpdateItem`, and one due poll reads at most `limit` reminders and 8 MiB of items.

## How It Works

### Normal Execution

During normal execution, the `DurabilityFacet` intercepts all actor operations and journals them:

1. **Message Received**: `before_method()` journals a `MessageReceived` entry (payload and headers)
2. **Method Execution**: The handler runs; each `ctx.run(name, effect_type, op)` step is journaled as a `SideEffectExecuted` entry the moment it completes
3. **Message Processed**: `after_method()` journals `MessageProcessed` (success). If the handler failed, `on_error()` journals `MessageProcessed` with the failure and the error message instead. The actor loop closes the entry on the other exits too: when a later facet's `before_method` fails it runs the facets' error path, and when a facet short-circuits the message it runs the error path with a short-circuit reason, so a `MessageReceived` is never left open and recovery never replays a message the handler did not run (for example one a schema facet rejected). A facet that runs before durability and rejects or short-circuits the message means nothing was journaled, and nothing is closed

**Tenant scope.** The journal is partitioned by the tenant and namespace the actor was spawned under (the facet container injects them into the attach config). Two tenants may use the same actor id; neither sees the other's entries, checkpoints, events or reminders, and an actor attached without a tenant fails to activate.
4. **Checkpointing**: Once `checkpoint_interval` journal entries have been written since the last checkpoint, the actor's state is captured and saved

Handlers call `ctx.run` on the `ActorContext`:

```rust
use plexspaces_journaling::SideEffectType;

#[handler("charge")]
async fn charge(&mut self, ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
    // Journaled when it completes; returned from the journal if this message is replayed.
    let receipt = ctx
        .run("payment", SideEffectType::SideEffectTypeExternalCall, || async {
            payment_api.charge(payment_id, amount, idempotency_key).await // -> Result<Vec<u8>, E>
        })
        .await
        .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
    self.receipts.push(receipt);
    Ok(json!({ "ok": true }))
}
```

Without the durability facet `ctx.run` simply runs the operation, so the same handler works for durable and non-durable actors.

The facet is attached through the actor runtime (`attach_facet`), which installs the `ctx.run` recorder, the replay handler and the checkpoint adapter before the facet's `on_attach` replays the journal. Driving the facet by hand (tests) looks like:

```rust
let mut facet = DurabilityFacet::new(storage, config, 50);
facet.on_attach("actor-123", serde_json::json!({})).await?;

facet.before_method("process", &payload, &headers).await?;
let recorder = facet.side_effect_recorder(); // what the runtime installs on the ActorContext
let result = recorder
    .run("api_call", SideEffectType::SideEffectTypeExternalCall, Box::pin(async { Ok(vec![1]) }))
    .await?;
facet.after_method("process", &payload, &[], &headers).await?;
```

#### Step identity

A message's steps are identified by their position: the first `ctx.run` is step 0, the next is step 1. Names may therefore repeat. On replay the name must match the journaled step, otherwise the handler is not deterministic and replay fails with `SideEffectError::Diverged`; asking for a step that was never journaled in a message that completed fails with `NotJournaled`. A step whose operation failed is journaled with its error and fails the same way on replay. Step state is held only for the message being processed or replayed and is dropped when it ends.

### Recovery and Replay

When an actor restarts (after a crash), the `DurabilityFacet` recovers state in `on_attach`:

1. **Load Checkpoint**: Load the latest checkpoint (if any), check its schema version and decompress its state (zstd/snappy)
2. **Restore State**: Restore the actor from the checkpoint through the checkpoint adapter (or a `StateLoader`)
3. **Read the Delta**: Read only the journal entries after the checkpoint. The journal sequence continues from the last entry, or from the checkpoint's sequence if the journal was truncated, so sequence numbers are never reused
4. **Replay Messages**: Replay each journaled message through the actor's handler, in order. A message whose original run failed is skipped; the message that was in flight at the crash is replayed and finishes live
5. **Serve Steps from the Journal**: During replay each `ctx.run` step returns its journaled result without running; a step the in-flight message had not yet completed runs for the first time
6. **Rebuild Promises**: Durable promise state is rebuilt from the same delta
7. **Continue Execution**: The actor continues normal execution

If any step fails (incompatible checkpoint, a completed message that no longer replays, storage errors) activation fails and the facet stays detached.

```mermaid
graph LR
    subgraph Recovery["Recovery Process"]
        A["Actor Restarts"] --> B["Load Checkpoint<br/>(Sequence N)"]
        B --> C["Read Journal Delta<br/>(N+1 to Current)"]
        C --> D["Load Message Steps<br/>(ctx.run results)"]
        D --> E["Replay Messages<br/>(via ReplayHandler)"]
        E --> F["Steps Served from Journal<br/>(No External Calls)"]
        F --> G["State Restored<br/>(Continue Execution)"]
    end
    
    style A fill:#ef4444,stroke:#dc2626,stroke-width:2px,color:#fff
    style B fill:#f59e0b,stroke:#d97706,stroke-width:2px,color:#000
    style C fill:#3b82f6,stroke:#2563eb,stroke-width:2px,color:#fff
    style D fill:#8b5cf6,stroke:#7c3aed,stroke-width:2px,color:#fff
    style E fill:#10b981,stroke:#059669,stroke-width:2px,color:#000
    style F fill:#14b8a6,stroke:#0d9488,stroke-width:2px,color:#000
    style G fill:#22c55e,stroke:#16a34a,stroke-width:2px,color:#000
```

### Checkpointing Strategy

Checkpoints are periodic snapshots of actor state that dramatically speed up recovery:

- **Trigger**: A checkpoint is written after a message once at least `checkpoint_interval` journal entries (messages, steps, promises) have been written since the last checkpoint, or `checkpoint_timeout_secs` have passed. Messages with several `ctx.run` steps write more entries, so checkpoints are not at multiples of the interval. A restored checkpoint counts as the last checkpoint
- **Stop and EXIT**: A checkpoint is also written unconditionally on graceful stop and when a linked actor's EXIT signal is handled, unless one already exists at the current sequence
- **Content**: Serialized actor state (optionally zstd or snappy compressed) stamped with the `state_schema_version`; a checkpoint with a newer or missing schema version is rejected on load
- **Retention**: The newest `checkpoint_retention_count` checkpoints are kept (default 2, `0` keeps all). DynamoDB keeps one checkpoint per actor
- **Truncation**: With `auto_truncate`, journal entries up to and including the checkpoint's sequence are deleted. Pending durable promises are re-journaled after the checkpoint so they survive
- **Recovery**: Load checkpoint → Replay only entries after checkpoint (delta replay)
- **Performance**: Recovery cost is bounded by the interval rather than the actor's lifetime

```mermaid
graph TB
    subgraph Timeline["Journal Timeline"]
        J0["Entry 0<br/>(Initial State)"] --> J1["Entry 1-99<br/>(Messages)"]
        J1 --> CP1["Checkpoint 1<br/>(Sequence 100)"]
        CP1 --> J2["Entry 101-199<br/>(Messages)"]
        J2 --> CP2["Checkpoint 2<br/>(Sequence 200)"]
        CP2 --> J3["Entry 201+<br/>(Current)"]
    end
    
    subgraph Recovery["Recovery Options"]
        R1["Full Replay<br/>(0 to Current)<br/>Slow ⏱️"]
        R2["Delta Replay<br/>(200 to Current)<br/>Fast ⚡"]
    end
    
    CP2 -->|Load| R2
    J3 -->|Replay| R2
    
    style CP1 fill:#f59e0b,stroke:#d97706,stroke-width:3px,color:#000
    style CP2 fill:#f59e0b,stroke:#d97706,stroke-width:3px,color:#000
    style R1 fill:#ef4444,stroke:#dc2626,stroke-width:2px,color:#fff
    style R2 fill:#22c55e,stroke:#16a34a,stroke-width:2px,color:#000
```

---

## Delivery Semantics

| What | Guarantee |
|------|-----------|
| Message in flight at a crash | **At-least-once**: it is replayed through the handler on recovery and finishes live |
| `ctx.run` step completed before the crash | **Effectively-once**: the journaled result is returned, the operation is not run again |
| `ctx.run` step in flight at the crash | **At-least-once**: it may run again |
| Message whose handler failed | Journaled as failed and not re-run on recovery |
| Journal sequence | Never reused, including after truncation |

State rebuilt by replay equals the original state only for deterministic handlers (see Best Practices). A durable mailbox's own delivery guarantee is described next.

---

## Channel-Based Mailbox with Reliable Queuing

Durable channels (SQLite, PostgreSQL, Redis, SQS, Kafka) can serve as actor mailboxes, providing:

- **At-Least-Once Delivery**: Messages are persisted and redelivered if not ACKed
- **Message Acknowledgment**: The actor loop ACKs a message (`Mailbox::ack_message`) after the handler succeeded
- **Rollback on Error**: The actor loop NACKs a message (`Mailbox::nack_message`) after the handler failed; the channel requeues it, or dead-letters it once its retry policy is exhausted
- **Dead Letter Queue**: Poisonous messages (fail repeatedly) are sent to DLQ

### Channel queue contract

Every acknowledging channel provider implements the same SQS/RabbitMQ-style protocol (full
reference, per-provider table and capability matrix: [Channel README](../crates/channel/README.md#queue-contract)):

| Step | Effect |
|------|--------|
| `receive` / `try_receive` | **Claims** each message for the visibility timeout (`ChannelConfig.visibility_timeout`, default 30 s, 1 s to 12 h). Claimed messages are invisible to other consumers, so competing consumers share a channel. |
| `ack` | Deletes the message. |
| `nack(requeue = true)` | Visible again immediately (or after the backoff `delay`) with `delivery_count + 1`. |
| `nack(requeue = false)`, or retry budget spent | Dead-lettered when `dlq_enabled`, otherwise dropped (counted). |
| claim neither acked nor nacked | Visible again when the timeout expires, with `delivery_count + 1`. |
| `ack` / `nack` of an unknown, settled or expired claim | `MessageNotFound`. |

This is **at-least-once**: a consumer that crashes (or outlives the timeout) before `ack` sees the
message again, so handlers must be idempotent. Kafka is the exception on mechanism: one consumer per
topic, and unacked records are redelivered when the channel is reopened rather than after a timeout.

Provider notes: a SQL channel releases expired claims with a sweep that runs at most once per
interval (a tenth of the visibility timeout, 100 ms to 5 s) per handle, so redelivery can lag the
timeout by up to one interval, and claims never pick up a row whose expiry has not been swept (no
redelivery skips the `delivery_count + 1` or the retry-budget check). Dead letters of the SQL and
Redis providers are counted in `get_stats()` (`backend_stats["dead_lettered"]`) but not readable
through the Channel API (SQL keeps flagged rows in `channel_messages`; Redis keeps the latest 1000
in the channel's `dead` list). Kafka commits only the contiguous settled prefix of each partition,
so acking a later record never acknowledges an earlier unsettled one. Closing a channel wakes
blocked receivers, which drain and then fail with `ChannelClosed`. SQLite uses WAL with an
automatic checkpoint every 1000 pages, so the WAL stays bounded while the process runs.

### Delivery guarantee

A durable mailbox delivers **at least once**; an in-memory mailbox delivers at most once.

1. The mailbox persists the message, then **claims** it from the channel for a *visibility timeout*
   (`ChannelConfig.visibility_timeout`, default 30 s) and hands it to the actor. Claiming does not
   acknowledge.
2. The message is **acked (deleted) only after the actor finished processing it**, and **nacked**
   when processing failed (delivery count + 1, then requeue or dead-letter per retry policy).
3. If the process dies between hand-off and processing, nothing acks the message; its claim
   expires and the channel **redelivers** it (`delivery_count > 0`).
4. For an actor that opts in (`ActorConfig.mailbox.idempotency.enabled`; off by default, so an actor pays nothing for it), a redelivered message whose `idempotency_key` already completed is
   acked and skipped without running the handler (a read-only lookup, so a message that is
   delivered leaves no record behind). Keys are stored per mailbox: the same client key sent to two
   actors is two entries. Handlers must still be idempotent, because a crash can happen after the
   handler's side effects and before the ack.
5. Control messages (`__EXIT__`, `__DOWN__`, ...) never pass through the channel, so settling one
   does not touch it.

**Persist failures.** `enqueue` returns once the message is staged. The writer retries a failed
`Channel::send` 8 times with backoff; if it still fails the message is dropped with an error log and
`plexspaces_mailbox_persist_failed_total`. A closed channel can never succeed, so `enqueue` then
fails instead of accepting messages that cannot be saved.

**Idle cost.** An idle durable actor re-reads its channel only to find expired claims, on a jittered
timer that backs off to half the visibility timeout (15 s by default), about four reads a minute.

| Event | Result |
|-------|--------|
| handler returns Ok | ack: key completed, message deleted |
| handler returns Err | nack: requeued with `delivery_count + 1`, dead-lettered after `max_attempts` |
| crash / abort mid-handler | redelivered after the visibility timeout |
| crash after ack | not redelivered |
| crash after the key completed but before the ack | redelivered, then acked and skipped |

### Persistence rules

`ActorConfig.enable_persistence` makes the actor factory inject the node `ChannelRepository`
channel into the mailbox. The mailbox accepts it only if the backend is durable, acknowledges
messages and can redeliver; otherwise actor creation fails with a typed configuration error
(`MailboxError::PersistenceUnavailable`) rather than running with an in-memory mailbox. The full
provider x channel table is in the [channel README](../crates/channel/README.md#persistence-rules).

### Architecture

```mermaid
graph TB
    subgraph Producer["Producer"]
        P["Send Message"]
    end
    
    subgraph Channel["Durable Channel (Kafka/Redis/SQLite)"]
        Q["Message Queue<br/>(Persistent)"]
        DLQ["Dead Letter Queue<br/>(Poisonous Messages)"]
    end
    
    subgraph Actor["Actor with Durability"]
        MB["Mailbox<br/>(Channel Backend)"]
        AF["DurabilityFacet"]
        AC["Actor Core"]
    end
    
    P -->|Send| Q
    Q -->|Receive| MB
    MB -->|Process| AC
    AC -->|Success| MB
    MB -->|ACK| Q
    AC -->|Error| MB
    MB -->|NACK (requeue)| Q
    MB -->|NACK (retries exhausted)| DLQ
    
    style Producer fill:#3b82f6,stroke:#2563eb,stroke-width:2px,color:#fff
    style Channel fill:#10b981,stroke:#059669,stroke-width:3px,color:#000
    style Actor fill:#7c3aed,stroke:#5b21b6,stroke-width:3px,color:#fff
    style Q fill:#14b8a6,stroke:#0d9488,stroke-width:2px,color:#000
    style DLQ fill:#ef4444,stroke:#dc2626,stroke-width:2px,color:#fff
```

### Message Flow with ACK/NACK

```mermaid
sequenceDiagram
    participant Producer
    participant Channel
    participant Actor
    participant Journal
    participant DLQ

    Producer->>Channel: Send Message (Persisted)
    Channel->>Actor: Receive Message
    Actor->>Journal: Journal MessageReceived
    Actor->>Actor: Process Message
    
    alt Success
        Actor->>Journal: Journal MessageProcessed
        Actor->>Channel: ACK Message
        Channel->>Channel: Remove from Queue
    else Error (Retryable)
        Actor->>Channel: NACK (requeue=true)
        Channel->>Channel: Requeue Message
        Note over Channel: Message will be redelivered
    else Error (Poisonous, retries exhausted)
        Actor->>Channel: NACK (requeue=true)
        Channel->>DLQ: Send to Dead Letter Queue
        Note over DLQ: Message moved to DLQ<br/>for manual inspection
    end
```

### Shutdown and Restart Recovery

Durable channels support graceful shutdown and automatic message recovery:

**Graceful Shutdown** (for non-memory channels):
- **Stop Accepting New Messages**: When `graceful_shutdown()` is called, the mailbox stops accepting new messages via `enqueue()`
- **Complete In-Progress Messages**: The mailbox waits for all in-progress messages to complete (with configurable timeout)
- **Stop Receiving from Channel**: The mailbox stops its pump, so a successor mailbox on the same channel is not starved (up to 16 messages already claimed into the old lane are redelivered when their visibility timeout expires)
- **Close Channel**: Closed only if the mailbox created it. A channel lent to the mailbox (the node `ChannelRepository`'s cached per-actor channel, which the actor's next incarnation reuses) is left open
- **ACK/NACK In-Progress**: Messages that are currently being processed can still be ACKed/NACKed
- **In-Memory Channels**: Continue accepting messages during shutdown (no persistence needed)

**Actor Integration**:
- When `Actor::stop()` is called, it signals the actor's message loop to stop processing new messages
- For non-memory channels, `Actor::stop()` calls `mailbox.graceful_shutdown()` with a 30-second timeout
- The actor completes all in-progress message processing before terminating
- Replies are sent for completed messages before shutdown

**Restart Recovery**:
- Durable backends (Redis, SQLite, Kafka) automatically recover unacked messages
- On channel recreation, unacked messages are redelivered once their claim expired
- Processing continues from the next unacked message
- No message loss for durable backends (at-least-once; handlers must be idempotent)
- ACKed messages are not redelivered

**Example Flow**:
1. Channel receives messages 1-10
2. Processes messages 1-3 and ACKs them
3. Receives messages 4-5 but crashes before ACK
4. On restart, channel recovers messages 4-5
5. Processing continues with messages 4-5, then 6-10

**Implementation Details**:
- `Mailbox::graceful_shutdown(timeout)` orchestrates the shutdown sequence
- `shutdown_flag` prevents new message acceptance for non-memory channels
- `in_progress_count` tracks active message processing
- Channel `close()` stops accepting/receiving messages; the mailbox calls it only on a channel it owns
- Timeout ensures shutdown completes even if in-progress messages hang

See the restart and shutdown tests in `crates/channel/src/sql.rs` and [Shutdown Tests](../crates/channel/tests/suite/mailbox/shutdown.rs) for examples.

### Observability

Every backend reports through one `ChannelTelemetry` (`crates/channel/src/observability.rs`):

- **Metrics**: `plexspaces_channel_backend_operations_total{tenant_id, namespace, backend, operation, outcome}`
  with closed label sets (see [metrics](metrics.md#channel-operations)).
- **Structured logging**: channel name and message id appear as log fields only (trace/debug are
  level-gated; dead-lettering logs at warn).
- **Statistics**: `Channel::get_stats()` returns sent/received/pending/failed counts and the mean
  send latency of the channel instance.

### Example: Channel-Based Mailbox

```rust
use plexspaces_channel::*;
use plexspaces_journaling::*;

// Create durable channel (Kafka backend)
let channel_config = ChannelConfig {
    name: "actor-mailbox".to_string(),
    backend: ChannelBackend::ChannelBackendKafka as i32,
    delivery_guarantee: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
    dead_letter_queue: "actor-dlq".to_string(), // DLQ for poisonous messages
    ..Default::default()
};

let channel = KafkaChannel::new(channel_config).await?;

// Actor receives message from channel
let message = channel.receive().await?;

// Process message with durability
let mut facet = DurabilityFacet::new(storage, config, 50);
facet.on_attach("actor-123", serde_json::json!({})).await?;

match process_message(&message).await {
    Ok(_) => {
        // Success: Journal and ACK
        facet.after_method("process", &message.payload, &[], &headers).await?;
        channel.ack(&message.id).await?;
    }
    Err(e) => {
        // Error: Decide retry vs DLQ
        if is_retryable(&e) {
            // Retryable: NACK with requeue
            channel.nack(&message.id, true).await?;
        } else {
            // Poisonous: NACK without requeue → DLQ
            channel.nack(&message.id, false).await?;
        }
    }
}
```

### Dead Letter Queue (DLQ) Pattern

Poisonous messages (messages that fail repeatedly) are automatically sent to DLQ:

1. **Retry Logic**: Message fails → NACK with requeue → Redelivered
2. **Retry Limit**: After N retries, message is considered poisonous
3. **DLQ Routing**: NACK without requeue → Message sent to DLQ
4. **Manual Inspection**: DLQ messages can be inspected, fixed, and reprocessed

```mermaid
graph LR
    subgraph Processing["Message Processing"]
        M["Message"] --> P["Process"]
        P -->|Success| ACK["ACK"]
        P -->|Error| RETRY{"Retry<br/>Count < N?"}
        RETRY -->|Yes| REQUEUE["NACK<br/>(requeue=true)"]
        RETRY -->|No| DLQ["NACK<br/>(requeue=false)"]
        REQUEUE -->|Redeliver| M
    end
    
    DLQ --> DLQ_CHANNEL["Dead Letter Queue<br/>(Manual Inspection)"]
    
    style M fill:#3b82f6,stroke:#2563eb,stroke-width:2px,color:#fff
    style ACK fill:#22c55e,stroke:#16a34a,stroke-width:2px,color:#000
    style REQUEUE fill:#f59e0b,stroke:#d97706,stroke-width:2px,color:#000
    style DLQ fill:#ef4444,stroke:#dc2626,stroke-width:2px,color:#fff
    style DLQ_CHANNEL fill:#991b1b,stroke:#7f1d1d,stroke-width:2px,color:#fff
```

---

## Edge Cases and Failure Scenarios

### 1. Crash During Message Processing

**Scenario**: Actor crashes after `before_method()` but before `after_method()`

**Recovery**:
- Journal has `MessageReceived` entry but no `MessageProcessed` entry
- On replay, the message is replayed through `ReplayHandler` (**at-least-once** delivery of the in-flight message) and finishes live; recovery then journals its `MessageProcessed` entry
- `ctx.run` steps that completed before the crash return their journaled results (not re-executed); steps after them run for the first time
- State is restored to the pre-crash point plus the completed message

```mermaid
graph TB
    subgraph Normal["Normal Execution"]
        A1["before_method()"] --> A2["Journal MessageReceived"]
        A2 --> A3["Process Message"]
        A3 --> A4["after_method()"]
        A4 --> A5["Journal MessageProcessed"]
    end
    
    subgraph Crash["Crash Scenario"]
        B1["before_method()"] --> B2["Journal MessageReceived"]
        B2 --> B3["Process Message"]
        B3 --> CRASH["💥 CRASH"]
    end
    
    subgraph Recovery["Recovery"]
        R1["Load Checkpoint"] --> R2["Replay Journal"]
        R2 --> R3["Replay MessageReceived<br/>(Message not processed)"]
        R3 --> R4["Replay Message<br/>(via ReplayHandler)"]
        R4 --> R5["State Restored"]
    end
    
    CRASH --> R1
    
    style CRASH fill:#ef4444,stroke:#dc2626,stroke-width:3px,color:#fff
    style R1 fill:#f59e0b,stroke:#d97706,stroke-width:2px,color:#000
    style R5 fill:#22c55e,stroke:#16a34a,stroke-width:2px,color:#000
```

### 2. Crash During Side Effect Execution

**Scenario**: Actor crashes while a `ctx.run` step is executing an external call

**Recovery**:
- A step is journaled as soon as its operation returns. If the crash happened after that, replay returns the journaled result and the call is not repeated (**effectively-once**)
- If the crash happened before the result was journaled, the call may or may not have reached the other system, and the step runs again on recovery (**at-least-once** for that one step)

**Best Practice**: Make operations idempotent or pass an idempotency key, because the one step in flight at a crash can run twice

```rust
let receipt = ctx
    .run(
        "payment", // names may repeat; steps are identified by their order in the message
        SideEffectType::SideEffectTypeExternalCall,
        || async { payment_api.charge(payment_id, amount, idempotency_key).await },
    )
    .await?;
```

### 2b. Handler Failure

**Scenario**: A handler returns an error

**Behavior**: The actor loop calls the facets' error path; `DurabilityFacet` journals `MessageProcessed` with a failure result and the error message. Recovery does not re-run that message, so a message that always fails cannot block activation. Handlers should not leave partial state behind when they fail, because the failed message is skipped rather than replayed. Errors raised by facets after the handler ran (for example a failing journal write) cannot change the handler's outcome but are logged and counted in `plexspaces_actor_after_method_errors_total{tenant_id, namespace, phase}`.

### 3. Checkpoint Corruption

**Scenario**: The latest checkpoint is corrupt, undecompressable, or written by a newer state schema

**Behavior**:
- Activation fails with an error naming the cause; the actor is not started with partial state
- A missing checkpoint is not an error: recovery replays the journal from the start

**Mitigation**:
- The newest `checkpoint_retention_count` checkpoints are kept (default 2), so an operator can restore an older one
- Raise `state_schema_version` when the state format changes; checkpoints from older versions still load

### 4. Journal Storage Failure

**Scenario**: Journal storage (SQLite/Postgres) becomes unavailable

**Recovery**:
- Actor cannot journal new operations
- Pending operations may be lost
- System should alert and retry with exponential backoff

**Mitigation**:
- Use replicated journal storage (Postgres with replication)
- Implement journal storage health checks
- Queue operations if journal is temporarily unavailable

### 5. Replay Handler Not Set

**Scenario**: Actor restarts but `ReplayHandler` is not configured

**Recovery**:
- Checkpoint state is restored, but journaled messages after it are not replayed (a warning is logged)
- Actor state may be inconsistent

**Mitigation**:
- Always set `ReplayHandler` for durable actors
- Validate configuration on actor creation
- Log warnings if replay handler is missing

### 6. Message Ordering Issues

**Scenario**: Messages arrive out of order during replay

**Recovery**:
- Journal entries are replayed in sequence order (by sequence number)
- Message ordering is preserved during replay
- State is deterministic

**Guarantee**: Journal entries are always replayed in sequence order, regardless of original arrival order

### 7. Concurrent Replay

**Scenario**: Multiple actors try to replay the same journal simultaneously

**Recovery**:
- Journal storage provides isolation (SQLite/Postgres transactions)
- Only one actor can replay at a time (per actor_id)
- Concurrent replay attempts are serialized

**Implementation**: Journal storage uses actor_id as partition key, ensuring isolation

---

## Configuration

### DurabilityConfig

The facet takes its configuration as JSON (`DurabilityFacet::new(storage, config, priority)`); the values are parsed into the proto `DurabilityConfig` and validated when the facet attaches. A negative or non-numeric value, an unknown compression type, a compression whose Cargo feature is off, or `state_schema_version: 0` fails `on_attach` with `InvalidConfig` instead of falling back to a default.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `checkpoint_interval` | integer >= 0 | `100` | Checkpoint after this many journal entries since the last checkpoint (`0` disables the entry trigger) |
| `checkpoint_timeout_secs` | integer >= 0 | none | Also checkpoint when this many seconds have passed since the last checkpoint |
| `replay_on_activation` | bool | `true` | Restore the checkpoint and replay the journal delta on attach |
| `cache_side_effects` | bool | `true` | Journal `ctx.run` steps and serve them on replay. When `false`, `ctx.run` runs its operation every time and journals nothing |
| `compression` | `CompressionType` value | `1` (none) | Checkpoint compression: `1` none, `2` zstd (`compression-zstd` feature), `3` snappy (`compression-snappy` feature) |
| `state_schema_version` | integer >= 1 | `1` | Version stamped on checkpoints; a checkpoint with a higher version is rejected |
| `checkpoint_retention_count` | integer >= 0 | `2` | Newest checkpoints to keep (`0` keeps all) |
| `auto_truncate` | bool | `false` | Delete journal entries covered by a new checkpoint |

```rust
let config = serde_json::json!({
    "checkpoint_interval": 100,
    "checkpoint_timeout_secs": 3600,
    "replay_on_activation": true,
    "cache_side_effects": true,
    "compression": 2,
    "state_schema_version": 1,
    "checkpoint_retention_count": 3,
    "auto_truncate": true,
});
let facet = DurabilityFacet::new(storage, config, 50);
```

### Durable promises

`create_promise` / `resolve_promise` journal their entry and update state under one lock, so concurrent creators of an id cannot both succeed and a promise resolves once (`JournalError::Conflict` otherwise). Recovery rebuilds promise state from the journal after the latest checkpoint; each checkpoint re-journals the pending promises first so they survive truncation. Resolved promises are kept in a bounded map (the most recent 1024), at most 10,000 promises may be pending, and `get_promise_result` returns `None` for a pending or evicted promise.

---

## Performance Characteristics

### Journaling Overhead

- **Latency**: < 1ms per journal entry (SQLite, local disk)
- **Throughput**: 10K-50K entries/second (SQLite)
- **Storage**: ~100-500 bytes per journal entry (compressed)

### Checkpointing Performance

- **Checkpoint Creation**: 10-50ms (depends on state size)
- **Checkpoint Load**: 5-20ms (depends on state size)
- **Recovery Speedup**: 90%+ faster with checkpoints vs. full replay

### Replay Performance

- **Full Replay**: O(N) where N = number of journal entries
- **Delta Replay**: O(M) where M = entries after checkpoint (typically 10-100x faster)
- **Side Effect Caching**: Zero external calls during replay (instant)

---

## Best Practices

### 1. Make Side Effects Idempotent

A completed `ctx.run` step is never repeated, but the one step in flight at a crash can run twice. Use idempotency keys:

```rust
// Good: idempotent with a key, so a repeat after a crash is harmless
ctx.run("payment", SideEffectType::SideEffectTypeExternalCall, || async {
    payment_api.charge(payment_id, amount, idempotency_key).await
}).await?;

// Bad: no idempotency key, may charge twice if the crash lands between charge and journal
ctx.run("payment", SideEffectType::SideEffectTypeExternalCall, || async {
    payment_api.charge(amount).await
}).await?;
```

Keep handlers deterministic apart from `ctx.run` steps: read the clock, random numbers and other nondeterministic inputs inside a step.

### 2. Use Appropriate Checkpoint Intervals

Balance recovery speed vs. storage:

- **High-frequency checkpoints** (every 10-50 entries): Fast recovery, more storage
- **Low-frequency checkpoints** (every 1000+ entries): Slower recovery, less storage
- **Recommended**: 100-500 entries for most use cases

### 3. Monitor Journal Growth

- **Truncate old entries** after checkpointing (if not needed for audit)
- **Archive old journals** to cold storage
- **Set retention policies** based on compliance requirements

### 4. Use Channel-Based Mailbox for Critical Workloads

For production systems requiring message durability:

- Use **PostgreSQL**, **Redis** or **Kafka** as mailbox backend
- Configure **DLQ** for poisonous messages
- Set appropriate **retry limits** before DLQ routing

### 5. Test Recovery Scenarios

Always test:

- Actor crash during message processing
- Actor crash during side effect execution
- Journal storage failure
- Checkpoint corruption
- Concurrent replay

---

## WASM Actor Durability

WASM actors use the same **DurabilityFacet** lifecycle as native actors. The difference is the
state adapter underneath the facet:

- **Rust/native behaviors** can recover through checkpoint restore plus deterministic replay
- **WASM behaviors** expose state through the WIT `get-state()` / `set-state()` surface
- **DurabilityFacet** stays the single dynamic capability that decides whether durability is active

That keeps one durability model across native Rust, Rust WASM, Python, TypeScript, and Go: if the
`durability` facet is attached, the actor runtime automatically restores state on activation and
checkpoints state on graceful stop.

### WASM State Adapter

WASM behaviors provide state snapshots via the WIT interface:

```wit
interface actor {
    // ... other functions ...
    get-state: func() -> string;
    set-state: func(state-json: string) -> string;
}
```

**How it works:**

1. **Actor manages state**: The WASM actor maintains its own state internally
2. **DurabilityFacet requests a snapshot**: The actor runtime asks the behavior for checkpoint state
3. **State is persisted**: The facet stores the snapshot in checkpoint storage
4. **On restart, the facet restores state**: The runtime passes checkpoint bytes back through `set-state()`

### Architecture

```mermaid
sequenceDiagram
    participant Framework
    participant WASM Actor
    participant Checkpoint Storage

    Note over Framework,Checkpoint Storage: Normal Operation
    Framework->>WASM Actor: handle() messages
    WASM Actor->>WASM Actor: Update internal state
    Framework->>WASM Actor: get-state()
    WASM Actor-->>Framework: protobuf state bytes
    Framework->>Checkpoint Storage: Store checkpoint

    Note over Framework,Checkpoint Storage: Restart Recovery
    Framework->>Checkpoint Storage: Load latest checkpoint
    Checkpoint Storage-->>Framework: protobuf state bytes
    Framework->>WASM Actor: set-state(state_bytes)
    WASM Actor->>WASM Actor: Restore internal state
    Note over WASM Actor: ✅ State Recovered
```

### Comparison: Native vs WASM State Adapters

| Aspect | Native Actors | WASM Actors |
|--------|------------------------------|--------------------------|
| **Durability switch** | `DurabilityFacet` | `DurabilityFacet` |
| **State capture** | Behavior/runtime adapter | `get-state()` |
| **State restore** | Behavior/runtime adapter + replay | `set-state()` |
| **Checkpoint storage** | Shared journal/checkpoint storage | Shared journal/checkpoint storage |
| **Virtual actor reactivation** | Durable = restore checkpoint, non-durable = init-config | Durable = restore checkpoint, non-durable = init-config |

### Guest event log and side effects (`host-durability`)

A guest of the `actor-world` WIT can also write its own event log and memoize side effects through the `host-durability` interface (`wit/plexspaces-actor/host-durability.wit`; host: `crates/wasm-runtime/src/guest_journal.rs`). The event log exists only when the application declared the `durability` facet; otherwise its calls fail with `not-configured` (the side-effect calls then simply let the effect run, see below).

| Call | Meaning |
|------|---------|
| `journal-append(event-type, data)` / `journal-append-batch(events)` | Append to this actor's event log; returns the (last) sequence. A batch holds at most 100 events, an event at most 256 KiB (below the DynamoDB item limit, so every backend accepts it), an event type at most 256 bytes |
| `journal-read(from-sequence, limit)` | Events with sequence >= `from-sequence`, at most 100 (a full page is at most 25 MiB), as an encoded `JournalReadResponse` (`next_sequence` is 0 on the last page) |
| `journal-last-sequence()` | Newest sequence, 0 for an empty log |
| `journal-compact(through-sequence)` | Deletes events through the sequence; the newest event always stays, so a sequence is never assigned twice |
| `is-replaying()` | True while the actor re-runs its journal after a crash, and while its instance is re-created after a message (the guest `init` that runs then must not journal: appends are suppressed) |
| `side-effect-lookup(name)` / `side-effect-record(name, outcome)` / `side-effect-record-failure(name, message)` | Two-phase memoization, see below |

**Decisions.**

- **A guest sees only its own actor's log**, scoped by the deploy-time tenant and the application namespace (the deployed-code request context), never by anything the guest names. The log is the `actor_events` table; it never writes the facet's `journal_entries` or checkpoints, so a guest cannot corrupt recovery. Rejected: porting the native-world `DurabilityImpl` (its replay flag has no writer, its `checkpoint` stores empty state and would shadow the facet's real checkpoint, its `compact` trims the wrong log, and it swallows errors into 0) and a guest `checkpoint` call (the facet owns checkpoints).
- **Appends are suppressed while replaying**: `journal-append*` returns the last sequence without writing, so re-running a handler never duplicates events. Rejected: letting the guest check `is-replaying` itself before every append (a forgotten check corrupts the log).
- **Storage is the node's journal storage** (the same backend as the facet and alarms), not a per-application SQLite file; the backend therefore follows the node's configuration (SQLite or PostgreSQL, selected by `runtime.db`).
- **Side effects are two-phase** because a guest cannot hand the host a closure: `side-effect-lookup(name)` returns the journaled result when replaying (or fails with `side-effect-failed: <message>` when the journaled attempt failed) and `none` when the guest must run the effect and then record it. Steps are identified by their order within the message, exactly like the native `ctx.run`; a replay that asks for a different effect than the journal holds fails with `side-effect-diverged`. A lookup while the previous effect is unrecorded, a record without a lookup and a record under another name are `invalid-argument`. Without a durable recorder (no facet, or caching disabled) lookup returns `none` and record is a no-op, so the same guest code runs unchanged. Rejected: a single `side-effect(name, payload)` call (the host cannot know whether the payload is a fresh result or a replay).
- **`init()` runs outside the message's side-effect scope.** The instance is re-created between a message's start and its handler and `init()` re-runs then; the host parks the open message's effect state for that call (`GuestJournal::suspend_message`), so an effect in `init()` runs unjournaled and cannot claim a step that belongs to the message, and the message resumes exactly as it was. Rejected: forbidding durable effects in `init()` (restricts guests that set up state there).
- **Errors are fixed texts with a stable prefix** (`not-configured`, `invalid-argument`, `limit-exceeded`, `conflict`, `storage`, `side-effect-failed`, `side-effect-diverged`); storage detail goes to the host log, never to the guest.

**Growth.** An actor's log holds at most 10,000 events (`MAX_LOG_EVENTS`); an append past it fails with `limit-exceeded` until the guest compacts. The log lives in the node's shared journal database, so an unbounded one would let one guest fill it; compaction stays the guest's decision because only the guest knows which events it has folded into its state. The cap is soft: the check is two reads before the append and not atomic with it, so the log can overshoot by the batches in flight (one, for an actor handling one message at a time). Worst case per actor is the event cap times the 256 KiB event limit. Rejected: a per-message append budget only (it bounds a message, not the log) and storage-level quotas alone (a hostile tenant could still exhaust the database).

**Delivery.** A message that was in flight at a crash is delivered again (at least once); each effect recorded before the crash is returned from the journal and not run again (effectively once).

### Durability Facet Parameter (Polyglot SDKs)

Polyglot WASM actors declare durability through the same facet model as native actors:

| Layer | Role |
|-------|------|
| **SDK code** | `facets=["durability"]` / `@actor(...durability...)` / builder registration |
| **Runtime** | `DurabilityFacet` attaches a framework-owned state adapter |
| **WASM behavior** | Exposes `get-state()` / `set-state()` for checkpoint bytes |
| **Configuration** | Facet config controls checkpoint/replay behavior |

**How to enable WASM durability:**

1. Attach the `durability` facet in SDK code or app config
2. Provide `get-state()` / `set-state()` in the WASM actor
3. Configure checkpoint behavior through facet config when needed

When durability is enabled, the framework uses the same checkpoint storage and the same actor
lifecycle semantics across all languages. See [Bank Account example](../examples/python/apps/bank_account/README.md) and [SDK Guide](sdk.md#facets).

### Implementation in Python WASM

```python
from generated.bank_account_pb2 import AccountState, DepositRequest, DepositResponse

class BankAccount:
    def __init__(self):
        self.state = AccountState()
    
    def get_state(self) -> bytes:
        """Called by framework to get state for checkpointing."""
        return self.state.SerializeToString()
    
    def set_state(self, state_bytes: bytes) -> None:
        """Called by framework to restore state on restart."""
        self.state.ParseFromString(state_bytes)
    
    def handle(self, from_actor: str, msg_type: str, payload: bytes) -> bytes:
        """Process banking operations."""
        request = DepositRequest()
        request.ParseFromString(payload)
        
        if msg_type == "deposit":
            self.state.balance += request.amount
            return DepositResponse(balance=self.state.balance).SerializeToString()
        # ... other operations
```

### Metrics

WASM state persistence operations are fully instrumented:

| Metric | Description |
|--------|-------------|
| `plexspaces_wasm_get_state_total` | Total get-state() calls |
| `plexspaces_wasm_get_state_success_total` | Successful get-state() calls |
| `plexspaces_wasm_get_state_errors_total` | Failed get-state() calls |
| `plexspaces_wasm_get_state_duration_seconds` | Duration of get-state() calls |
| `plexspaces_wasm_set_state_total` | Total set-state() calls |
| `plexspaces_wasm_set_state_success_total` | Successful state restorations |
| `plexspaces_wasm_set_state_errors_total` | Failed set-state() calls |
| `plexspaces_wasm_set_state_duration_seconds` | Duration of set-state() calls |
| `plexspaces_wasm_state_size_bytes` | Size of state returned |

### WASM Durability Examples

See [`examples/python/apps/bank_account`](../examples/python/apps/bank_account/) for a complete example demonstrating:

- State management with `get-state()`/`set-state()`
- Transaction tracking
- Balance operations (deposit, withdraw)
- Test scripts for durability verification

### Best Practices for WASM Durability

1. **Keep state serializable**: Use JSON-compatible data structures
2. **Keep state small**: Checkpoint performance depends on state size
3. **Handle partial state**: `set-state()` should handle missing fields gracefully
4. **Idempotent operations**: Design message handlers to be idempotent when possible
5. **Log state transitions**: Add logging to track state changes for debugging

---

## Examples

See the following examples for complete working demonstrations:

- **Rust SDK**: [`examples/rust/embedded/bank_account/`](../examples/rust/embedded/bank_account/) - Durable bank account with journaling using SDK annotations (`#[gen_server_actor(facets = ["durability"])]`, `spawn_with_storage()`)
- **Python WASM**: [`examples/python/apps/bank_account/`](../examples/python/apps/bank_account/) - Durable bank account using Python SDK (`@actor(facets=["durability"])`, `state()`)
- **TypeScript WASM**: [`examples/typescript/apps/bank_account/`](../examples/typescript/apps/bank_account/) - Durable bank account using TypeScript SDK (WIT types auto-generated, iterative serializer)
---

## References

- [Restate: Durable Execution](https://www.restate.dev/what-is-durable-execution/)
- [Temporal: Workflow Execution](https://docs.temporal.io/workflows)
- [AWS Step Functions: State Machines](https://docs.aws.amazon.com/step-functions/)
- [Event Sourcing Pattern](https://martinfowler.com/eaaDev/EventSourcing.html)

---

## Related Documentation

- [Architecture Overview](architecture.md) - High-level system architecture
- [Concepts](concepts.md) - Core concepts and abstractions
- [Detailed Design](detailed-design.md) - Implementation details
- [Examples](../examples/README.md) - Code examples and tutorials
