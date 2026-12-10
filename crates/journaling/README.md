# plexspaces-journaling

**Purpose**: Durable execution and event sourcing for PlexSpaces actors: a write-ahead journal, checkpoints, deterministic replay, and the optional facets built on them (durability, timers, reminders, virtual actors, schema validation, execution traces).

It is optional per actor: actors without a `DurabilityFacet` pay no journaling cost.

## Architecture

```text
Actor ── DurabilityFacet / ReminderFacet / TimerFacet ...
                 │
                 v
        JournalStorage trait  (plexspaces-service-traits)
          ├─ SqliteJournalStorage     feature sqlite-backend (default), ":memory:" for tests
          ├─ PostgresJournalStorage   feature postgres-backend
          └─ DynamoDBJournalStorage   feature ddb-backend
```

`JournalStorage` is the combination of five focused traits, `JournalEntryStore`, `CheckpointStore`, `ScopedPurge`, `EventStore` and `ReminderStore`; a backend implements the five and gets `JournalStorage` automatically. Code that needs one part depends on that trait alone, and a caller on a concrete storage type imports the trait whose methods it calls. Together they cover four kinds of data: journal entries (append, batch, replay, truncate), checkpoints (save, latest, prune), actor events (append, replay, paging, history) and reminders. `create_journal_storage_from_shared_db` builds SQLite or PostgreSQL storage from the node's shared database config (an empty or unsupported connection string is an error, and `pool_size` sizes the PostgreSQL pool).

### Storage layout (`src/storage/`)

| Path | Role |
|------|------|
| `mod.rs` | trait re-export, `create_journal_storage_from_shared_db` |
| `support.rs` | backend-agnostic helpers: page windows, history/stats assembly, timestamp conversion |
| `sql/` | `sqlite.rs`, `postgres.rs`, shared `support.rs` (append retry, reminder columns, stats query) |
| `ddb/` | `tables`, `items`, `append`, `entries`, `checkpoints`, `events`, `reminders`, `stats`, `purge`, `metrics` |

Schemas: the unified migrations in `db/migrations` own the SQL tables (journal tables are migrations 004 to 006). `SqliteJournalStorage::new` opens the database through `plexspaces_db` (production PRAGMAs, single connection, `wal_autocheckpoint=1000`) and applies the SQLite migrations itself, so it works on an empty file. `PostgresJournalStorage::new(url, max_connections)` expects the PostgreSQL migrations to be applied (the node does it, or call `plexspaces_db::run_migrations`); `0` selects the default of 10 connections. DynamoDB creates `{prefix}-entries`, `-checkpoints`, `-events` and `-reminders` on first use.

### Sequences and append semantics

- `sequence == 0` means "assign the next one"; the append returns it and replay reports it. SQL computes `MAX(sequence) + 1` inside the insert and retries a lost race on the unique index; DynamoDB reads the last sort key and writes conditionally. Two nodes appending to one actor get distinct sequences.
- Appends never overwrite: a duplicate explicit sequence (or id) is `JournalError::SequenceConflict`. Batches are all-or-none.
- The latest checkpoint is the one with the highest sequence; saving an older one never shadows it. `flush()` checkpoints the SQLite WAL and reports failures.
- `get_stats(ctx, None)` lists at most the 1000 busiest actors of the context's scope in `entries_by_actor`.

### Tenant isolation

Every `JournalStorage` data method takes `ctx: &RequestContext` first; its tenant and namespace scope all journal data. Two tenants (or two namespaces of one tenant) using the same actor id never see each other's entries, checkpoints, events, reminders or statistics, an empty tenant is rejected with `JournalError::Configuration`, and `purge_actor(ctx, id)` / `purge_namespace(ctx)` delete exactly that scope by equality (namespace `b` never matches `a::b`, `_`, `%` or `B`). SQL tables carry `tenant_id` and `namespace` as the leading columns of every key and index. The one scope-less call is `query_due_reminders(before, limit)`, the node-wide scan of the single reminder dispatcher; each returned `ReminderRegistration` carries its `tenant_id` and `namespace` (filled by `ReminderFacet` from its attach scope) so the dispatcher acts under the reminder's own scope. Reminder fire times have millisecond resolution; `claim_due_reminder`, `update_reminder_if_matches` and `unregister_reminder_if_matches` are compare-and-set operations on the stored fire time and are what let several dispatchers share one database. `DurabilityFacet`, `CheckpointManager::new(storage, ctx, actor_id, ..)` and the WASM journal host functions use the actor's tenant and namespace.

### DynamoDB specifics

- **Keys**: `pk` = `{tenant byte length}.{tenant}/{namespace byte length}.{namespace}/{actor id}` (length-prefixed, so injective for any characters); every item also stores `tenant_id`, `namespace` and `scope_shard`; `sk` = `ENTRY#{sequence:020}`, `EVENT#{sequence:020}`, `CHECKPOINT` or `REMINDER#{name}`. Zero-padded sequences make replay, truncation and paging key-range queries; reads are strongly consistent.
- **Item limit**: DynamoDB items are at most 400 KB. A larger entry, event, checkpoint or reminder is rejected with `JournalError::Unsupported` naming the limit; use SQLite or PostgreSQL for such state.
- **Batches**: one `TransactWriteItems` call, so at most 100 rows (more is `JournalError::Unsupported`).
- **Checkpoints**: one row per actor, replaced only when the new sequence is not lower; `prune_checkpoints` is a no-op.
- **Reminders**: fire times are stored in milliseconds. the fire time lives only in the `next_fire_ms` attribute (the stored `reminder_data` omits it), so `claim_due_reminder` is one conditional `UpdateItem` (`attribute_exists(due_bucket) AND next_fire_ms = :expected`) that sets `next_fire_ms` and adds 1 to the separate `delivery_attempts` attribute (the stored `reminder_data` omits it too); `update_reminder_if_matches` and `unregister_reminder_if_matches` use the same condition. The due-time index is sparse (only active, scheduled reminders carry `due_bucket`) and sharded into eight buckets by actor id, so index writes do not hit one partition; `query_due_reminders(before, limit)` reads the buckets in rounds of `ceil(limit / 8)` items, up to `limit` reminders and 8 MiB of items per call, and merges.
- **Namespace purge**: every table has a keys-only GSI `scope_index` on `scope_shard` (`{scope}#{0..8}`, shard = stable hash of the actor id), so `purge_namespace` queries eight index shards per table instead of scanning; cost is proportional to the rows removed. GSI reads are eventually consistent (purge after the namespace's actors stopped writing) and the index adds one keys-only index write per row write.
- **Unsupported**: scope-wide statistics (`get_stats(ctx, None)` returns `JournalError::Unsupported`). Paging is offset-based: a page walks the skipped keys (keys only, no payloads) before reading its rows.
- Every undecodable row is an error; none is skipped.

## Features

| Feature | Effect |
|---------|--------|
| `sqlite-backend` (default) | SQLite storage |
| `postgres-backend` | PostgreSQL storage |
| `ddb-backend` | DynamoDB storage (AWS SDK) |
| `all-backends` | all of the above |
| `compression-zstd`, `compression-snappy` | checkpoint compression codecs (`all-compression` enables both) |
| `full` | `all-backends` + `all-compression` |

## Usage

```rust,ignore
use plexspaces_journaling::*;

let storage = SqliteJournalStorage::new(":memory:").await?;      // tests
let storage = SqliteJournalStorage::new("/var/lib/plexspaces/journal.db").await?;
let storage = PostgresJournalStorage::new("postgresql://localhost/plexspaces", 10).await?;
let storage = DynamoDBJournalStorage::new("us-east-1".into(), "plexspaces-journal".into(), None).await?;

let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
let entries = storage.replay_from(&ctx, "actor-123", 0).await?;
```

Attach durability with `DurabilityFacet::new(storage, config_json, priority)`; see `src/durability_facet/` and the integration tests for complete flows.

## Durability

`DurabilityFacet` journals every message an actor handles and rebuilds the actor after a crash. Full reference: [Durability](../../docs/durability.md).

| Concern | Behaviour |
|---------|-----------|
| Per message | `MessageReceived` before the handler, `SideEffectExecuted` per `ctx.run` step as it completes, then `MessageProcessed` (success) or, when the handler failed, `MessageProcessed` with the failure and error text |
| Recovery (`on_attach`) | latest checkpoint (schema checked, decompressed) restored through the checkpoint adapter or `StateLoader`, then the journal after it replayed through the `ReplayHandler`. Failed messages are skipped; the message in flight at the crash is replayed and finishes live |
| Sequences | continue from the last journal entry, or from the checkpoint when the journal was truncated; never reused |
| Checkpoint triggers | at least `checkpoint_interval` entries (or `checkpoint_timeout_secs`) since the last checkpoint, on graceful stop and on EXIT; a restored checkpoint counts as the last one |
| Retention and truncation | newest `checkpoint_retention_count` checkpoints kept (`CheckpointStore::prune_checkpoints`); `auto_truncate` deletes entries up to the checkpoint |
| Schema versions | checkpoints carry `state_schema_version`; a missing (0) or newer version fails activation, older ones load |
| Compression | `compression` 2 (zstd) or 3 (snappy), decompressed on load by the stored type |
| Durable promises | create/resolve are atomic with their journal write; recovery reads only the entries after the checkpoint, and pending promises are re-journaled at each checkpoint; resolved promises are bounded to the latest 1024 |
| Config | JSON keys validated on attach (negatives and unknown compression are errors); see [Durability](../../docs/durability.md#durabilityconfig) |

### `ctx.run` side effects

The runtime installs `DurabilityFacet::side_effect_recorder()` on the actor's `ActorContext` before the facet attaches, so handlers call `ctx.run(name, SideEffectType, || async { .. })`. Each step is journaled when it completes (with its real `SideEffectType` and name) and returned from the journal, without running, when the message is replayed. Steps are identified by their order within the message, so names can repeat; a handler that asks for a different step than was journaled fails replay (`SideEffectError::Diverged`). Only the current message's steps are held in memory. Completed steps are effectively-once; the message and step in flight at a crash are at-least-once. The recorder is the crate-internal `ExecutionContextImpl`, which also owns the journal sequence; it implements the two steps `claim` and `record` of `SideEffectRecorder` (`run` is built on them), and `record` fails with `SideEffectError::StaleStep` when its token was claimed in another message.

Metrics (labels `tenant_id`, `namespace` plus a closed enum): `plexspaces_journaling_entries_appended_total`, `plexspaces_journaling_append_duration_seconds{phase}`, `plexspaces_journaling_replays_total{outcome}`, `plexspaces_journaling_replay_duration_seconds`, `plexspaces_journaling_checkpoints_created_total{trigger}`, `plexspaces_journaling_checkpoint_errors_total{trigger}`, `plexspaces_journaling_checkpoint_duration_seconds{trigger}`. The actor loop counts facet errors raised after a handler in `plexspaces_actor_after_method_errors_total{phase}`.

## Facets

All facets read their settings from the facet config JSON. Every factory accepts an optional `priority` (an integer within `i32` range; anything else is a configuration error). The node registers the factories under the names below, and facets declared in `app-config.toml` are built from them. `DurabilityFacet` is described in [Durability](../../docs/durability.md) and lives in `src/durability_facet/`.

| Facet (`type`) | Constructor | Behaviour and config keys |
|----------------|-------------|---------------------------|
| `TimerFacet` (`timer`) | `TimerFacet::new(config, priority, actor_service)` | Transient timers delivered as `TimerFired` through the `ActorService`. `register_once(name, delay)` fires once after `delay` and then removes itself; `register_periodic(name, interval)` first fires after one `interval`; `register_timer` takes a full `TimerRegistration`. Cancelled on detach and EXIT. Default priority 50. |
| `VirtualActorFacet` (`virtual_actor`) | `VirtualActorFacet::new(config, priority)` returns `Result` | Tracks Orleans-style activation state on the monotonic clock. Keys: `idle_timeout` (`"500ms"`, `"30s"`, `"5m"`, `"1h"`; invalid values fail), `activation_strategy` (`lazy`, `eager`, `prewarm`). Default priority 100. |
| `SchemaValidationFacet` (`schema_validation`) | `SchemaValidationFacet::new(config, priority)` returns `Result` | Validates handler input against JSON Schema draft-7. Keys: `validation_mode` (`strict` default, `warn`, `permissive`; unknown values fail), `method_schemas` (method name to schema, inline object or JSON string, compiled at creation). Strict mode rejects with `InterceptResult::Reject(INVALID_ARGUMENT)` (message: method and violation text), so an ask gets an `error_reply` with code `invalid_argument` and a cast is counted in `plexspaces_actor_messages_rejected_total{facet="schema_validation"}`. Default priority 95. |
| `ExecutionTraceFacet` (`execution_trace`) | `ExecutionTraceFacet::with_exporter(config, priority, exporter)`; `ExecutionTraceFacetFactory::new(kv_store)` | Records one `TraceStep` per call (at most 16 `x-trace-*` entries, first by sorted key; the label, each key and each value are cut to 256 bytes on a char boundary, fixed) and exports the trace on termination (both are the proto messages `plexspaces_proto::v1::{TraceStep, ExecutionTrace}`; `step_duration_ms`, `trace_duration_ms`, `success_count` and `error_count` are free functions of this crate). Keys: `include_payloads` (default `false`), `max_payload_bytes` (4096), `max_steps` (1000), `max_retained_traces` (10), `metadata` (string map added to each trace). Default priority 85. |
| `ReminderFacet` (`reminder`) | `ReminderFacet::new(storage, config, priority, wake)`; built by `ReminderFacetFactory::new(storage, wake)` with the same `Arc<Notify>` the node passes to `ReminderService::start` | Thin front end: `register_reminder`, `unregister_reminder`, `list_reminders` against `JournalStorage` in the actor's tenant and namespace. A registration may only name the attached actor and scope (empty fields are filled, a different one is rejected); `interval` is required, > 0 and at most 315,576,000,000 s. Registration wakes the dispatcher. Detach and EXIT leave reminders in place. Default priority 50. See [Reminders](#reminders). |

`KvTraceExporter` stores each trace at `trace:{id}` with a 7 day TTL and keeps the newest 1000 ids per actor in `trace_index:{actor_id}`, updated with compare-and-swap. There is no event-sourcing or memoization facet: the actor runtime gives `after_method` interceptors no reply payload, so such a facet could not capture results. Event sourcing would need an explicit emit-event API (future work).

## Reminders

Reminders are owned by the node. `ReminderService::start(storage, actor_service, state_checker, actor_factory, wake)` (started last by the services crate's `service_initialization`, stopped by the node's shutdown sequence) polls `query_due_reminders` every second and whenever `ReminderFacet` registers a reminder (`wake` is a `tokio::sync::Notify`), and delivers `ReminderFired` under each reminder's own tenant and namespace, activating a deactivated virtual actor first. Deliveries of a pass run concurrently (at most 64; one tenant gets at most 64 per pass) and a panic in one is contained; activation and the send are each cut off after 5 s. All reminders are durable; there is no persistence flag.

Delivery is at least once and exclusive per lease. A dispatcher first calls `claim_due_reminder(ctx, actor, name, expected_ms, now + 30 s)`, which exactly one of any number of concurrent claimers (on any node sharing the database) wins; it then sends, then advances with `update_reminder_if_matches` (next fire `now + interval`, `checked_add`) or retires with `unregister_reminder_if_matches` (one-shot, `max_occurrences` reached, or no representable next time), both compare-and-set on the lease value. A failed send keeps the lease and is retried when it expires; a handler outliving the lease can see a duplicate, so handlers must be idempotent. Retry is bounded: a won `claim_due_reminder` also increments the stored `delivery_attempts` atomically, a successful advance resets it to 0, the lease of attempt `n` is `min(30 s * 2^n, 1 h)`, and after 10 consecutive failed attempts the reminder is deleted (`retired`). A reminder whose actor id is not canonical can never be delivered and is deleted at once (`retired`). Nodes must keep clock skew far below the lease (run NTP); see [Durability](../../docs/durability.md#reminders). Fire times are validated with `validate_fire_time` (epoch to year 9999, returns milliseconds), which the facet and every storage backend use.

Metric: `plexspaces_journaling_reminders_total{tenant_id,namespace,outcome}` with `outcome` one of `delivered`, `failed`, `claim_lost`, `retired` (see [Metrics](../../docs/metrics.md)). Design and semantics: [Durability](../../docs/durability.md#reminders), [Detailed design](../../docs/detailed-design.md).

## Metrics

The DynamoDB backend records `plexspaces_journaling_storage_duration_seconds{backend,operation,outcome}` with `operation` in `append|replay|checkpoint` and `outcome` in `success|error`. The storage trait carries no tenant context, so there are no tenant labels. Facet-level metrics are described in [Metrics](../../docs/metrics.md).

## Testing

```bash
cargo test -p plexspaces-journaling --lib
cargo test -p plexspaces-journaling --test integration_tests     # SQLite, hermetic

# External services: tests are #[ignore]d and need a live service.
docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=plexspaces_test postgres:16
# the Postgres contract test applies db/migrations/postgres itself
TEST_POSTGRES_URL=postgresql://postgres:postgres@localhost/plexspaces_test \
  cargo test -p plexspaces-journaling --features postgres-backend --test integration_tests -- --ignored

docker run -d --rm -p 8000:8000 amazon/dynamodb-local
cargo test -p plexspaces-journaling --features ddb-backend --test integration_tests -- --ignored
```

Test layout: `tests/integration_tests.rs` includes `tests/suite/*`; `storage_contract.rs` runs one backend-independent contract against SQLite, PostgreSQL and DynamoDB.

## References

- [Architecture](../../docs/architecture.md)
- [Detailed Design: Journaling](../../docs/detailed-design.md#journaling)
- [Getting Started](../../docs/getting-started.md)
- [Metrics](../../docs/metrics.md)
- Proto: `proto/plexspaces/v1/journaling/journaling.proto`
- Inspiration: [Restate](https://restate.dev/)
