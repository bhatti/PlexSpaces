# plexspaces-journaling

Durable execution for actors: a write-ahead **journal**, **checkpoints**, and **replay** so an actor rebuilds its state after a crash. It also holds the facets built on those: durability, timers, reminders, virtual actors, schema validation and execution traces. All are optional per actor; an actor without `DurabilityFacet` pays no journaling cost.

Full guide: [Durability](../../docs/durability.md). Terms: [Concepts](../../docs/concepts.md).

## How it works

```mermaid
sequenceDiagram
    participant A as Actor
    participant F as DurabilityFacet
    participant J as JournalStorage
    Note over A,J: normal message
    F->>J: MessageReceived
    A->>J: SideEffectExecuted (one per ctx.run step)
    F->>J: MessageProcessed (success or failure)
    F->>J: checkpoint when the interval is reached
    Note over A,J: after a crash (on_attach)
    J-->>F: latest checkpoint
    F->>A: restore state
    J-->>F: journal entries after the checkpoint
    F->>A: replay messages (ctx.run steps return journaled results)
```

- Completed `ctx.run` steps are effectively-once. The message and step in flight at a crash are at-least-once.
- Messages whose original run failed are skipped on replay.
- Sequences continue from the last journal entry (or the checkpoint if the journal was truncated) and are never reused.

## Storage

`JournalStorage` is assembled from five traits (`JournalEntryStore`, `CheckpointStore`, `ScopedPurge`, `EventStore`, `ReminderStore`) defined in `plexspaces-service-traits`. A backend implements the five and gets `JournalStorage` for free.

| Backend | Feature | Notes |
|---------|---------|-------|
| `SqliteJournalStorage` | `sqlite-backend` (default) | `":memory:"` for tests; applies its own migrations |
| `PostgresJournalStorage` | `postgres-backend` | expects migrations applied (the node does it, or `plexspaces_db::run_migrations`) |
| `DynamoDBJournalStorage` | `ddb-backend` | creates its four tables on first use; items max 400 KB, batches max 100 rows |

`create_journal_storage_from_shared_db` picks SQLite or PostgreSQL from the node's shared DB config. Other features: `compression-zstd`, `compression-snappy`, `all-backends`, `full`.

- **Sequences**: `sequence == 0` means "assign the next one"; two nodes appending for one actor get distinct numbers. A duplicate explicit sequence is `JournalError::SequenceConflict`, and batches are all-or-none.
- **Tenant isolation**: every data method takes `&RequestContext` first. Tenant and namespace scope all data, an empty tenant is rejected, and `purge_actor` / `purge_namespace` match scope by equality.
- **One scope-less call**: `query_due_reminders(before, limit)` is the node-wide scan used by the single reminder dispatcher.
- **DynamoDB**: keys are length-prefixed `tenant/namespace/actor` so they cannot collide. `get_stats(ctx, None)` is unsupported there.

## Using it

```rust,ignore
use plexspaces_journaling::*;

let storage = SqliteJournalStorage::new("/var/lib/plexspaces/journal.db").await?;
let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
let entries = storage.replay_from(&ctx, "actor-123", 0).await?;
```

Attach with `DurabilityFacet::new(storage, config_json, priority)`; the runtime installs `side_effect_recorder()` on the actor's context first so handlers can call `ctx.run`. Config keys (`checkpoint_interval`, `checkpoint_retention_count`, `auto_truncate`, `compression`, `state_schema_version`, ...) are validated on attach: see [DurabilityConfig](../../docs/durability.md#durabilityconfig).

## Facets

Every factory takes an optional integer `priority`. The node registers them by `type` name; `app-config.toml` builds them from those names.

| Facet (`type`) | Default priority | What it does |
|----------------|------------------|--------------|
| `DurabilityFacet` (`durability`) | 90 | Journal, checkpoint, replay (above). Code in `src/durability_facet/`. |
| `TimerFacet` (`timer`) | 50 | Transient timers delivered as `TimerFired`; cancelled on detach and EXIT. |
| `ReminderFacet` (`reminder`) | 50 | Registers durable reminders in `JournalStorage`; see below. |
| `VirtualActorFacet` (`virtual_actor`) | 100 | Activation state on the monotonic clock; `idle_timeout`, `activation_strategy`. |
| `SchemaValidationFacet` (`schema_validation`) | 95 | JSON Schema draft-7 check of handler input; `strict` rejects with `INVALID_ARGUMENT`. |
| `ExecutionTraceFacet` (`execution_trace`) | 85 | One `TraceStep` per call, exported on termination (`KvTraceExporter` keeps 7 days). |

## Reminders

`ReminderService` is owned by the node. It polls `query_due_reminders` every second (and when a reminder is registered) and delivers `ReminderFired` under the reminder's own tenant, activating a deactivated virtual actor first.

- Delivery is at-least-once with an exclusive lease: `claim_due_reminder` is a compare-and-set that exactly one dispatcher wins, so handlers must be idempotent.
- A failed send is retried when the lease expires (`min(30 s * 2^n, 1 h)`). After 10 failed attempts the reminder is deleted.
- Nodes sharing a database need clocks far closer together than the lease (run NTP).

## Metrics

Names start `plexspaces_journaling_`: `entries_appended_total`, `append_duration_seconds`, `replays_total`, `checkpoints_created_total`, `checkpoint_errors_total`, `reminders_total{outcome}`, and the DynamoDB `storage_duration_seconds`. See [Metrics](../../docs/metrics.md).

## Testing

```bash
cargo test -p plexspaces-journaling --lib
cargo test -p plexspaces-journaling --test integration_tests   # SQLite, hermetic
```

Postgres and DynamoDB contract tests are `#[ignore]`d and need a live service (`TEST_POSTGRES_URL`, DynamoDB Local); see `tests/suite/storage_contract.rs`.

## See also

[Architecture](../../docs/architecture.md), [Detailed design](../../docs/detailed-design.md), [Testing](../../docs/testing.md), proto `proto/plexspaces/v1/journaling/journaling.proto`. Inspiration: [Restate](https://restate.dev/).
