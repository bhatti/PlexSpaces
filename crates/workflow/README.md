# PlexSpaces Workflow Orchestration

## Overview

The `plexspaces-workflow` crate provides durable workflow orchestration with Temporal/Step Functions-like patterns. The executor records every status change, step attempt and signal in the workflow storage as it runs, so an execution can be queried and taken over by another node. A `WorkflowControlActor` lets actors and WASM guests start, query, cancel, signal and resume executions of their own tenant by JSON messages (see [Workflow control actor](#workflow-control-actor)).

**Recovery resumes the workflow**: the executor replays the walk from the first step and skips
every step whose COMPLETED row is in the step history (its recorded output feeds the next
step). The step that was in flight at the crash runs again as the next attempt, so delivery is
at-least-once and its side effects must be idempotent. See
[Resuming an interrupted execution](#resuming-an-interrupted-execution).

A task step calls an actor: its config names the `actor` (canonical id) and the `method`, and
the reply is the step output (see [Task steps](#task-steps)). Compensation (`on_error`) is not
implemented.

### Task steps

`WorkflowExecutor::new(storage, dispatcher)` takes an `Arc<dyn StepDispatcher>` that runs one
attempt of a task step. The node uses `ActorStepDispatcher`, built over its `ActorService`:

- Config: `{"actor": "<canonical actor id>", "method": "<handler>", "timeout_ms": 30000}`
  (`timeout_ms` is optional, 0 or absent means 30000). A missing, empty or mistyped `actor`
  or `method` is `InvalidStep`.
- The call: a `call` message with the JSON payload
  `{"action": <method>, "input": <step input>, "idempotency_key": "<execution id>:<step id>"}`,
  sent in the tenant and namespace of the execution. The key is the same for every attempt, so a
  handler can drop a redelivery.
- The reply: its JSON payload is the step output. A GenServer `error_reply` is `StepFailed`
  with the actor's error text; a reply that is not JSON is `StepFailed`.
- Failure classes: `TargetUnavailable` (not found, unavailable, timeout) and `StepFailed` are
  retried per the step's `RetryPolicy`; `InvalidStep` is never retried (one attempt recorded).
  A failed local ask is classified by its gRPC status code; an error that arrives as plain
  text (a remote hop) is `StepFailed`.

Tests use `simulated::SimulatedStepDispatcher` (feature `test-support`), which runs the `action`
steps (`fail`, `flaky`, `generate`, `transform`, `multiply`).

## Module map

- `executor.rs` holds the lifecycle (start, resume, the step loop); `executor/` has one file per
  step kind (`steps`, `parallel_map`, `choice`, `wait_signal`, `task`) and the tests.
- `storage/sql.rs` holds the pool, dialect and connection code; `storage/sql/` has `rows` (row
  and token decoding), `storage_impl` (the `WorkflowStorage` trait), `queries` (dialect SQL and
  multi-statement operations) and the tests.
- `storage/ddb.rs` (feature `ddb-backend`) holds the table layout documentation and the struct;
  `storage/ddb/` has `support` (keys, index specs, query builders), `schema`, `items`, `writes`,
  `recovery`, `storage_impl` and the tests. Each file is a topic block of one type's methods, so
  a file's private helpers are `pub(super)` to its siblings only.

## Features

- **Durable Workflow Execution**: Definitions, executions, step history and signals are persisted in storage; `WorkflowExecutor::execute_from_state` resumes an execution: completed steps are skipped, the rest run
- **Storage**: SQL database or DynamoDB for workflow definitions, executions, step history and signals
- **Multi-Database Support**: SQLite (testing/embedded), PostgreSQL (production) and DynamoDB (`ddb-backend` feature)
- **Optimistic Locking**: Version-based concurrency control for safe concurrent updates
- **Health Monitoring**: Heartbeat tracking for node health and stale workflow detection
- **Auto-Recovery**: Atomic takeover of workflows whose owner stopped heartbeating
- **Node Ownership**: Workflow ownership tracking for multi-node deployments
- **Tenant Isolation**: Every storage call is scoped to the tenant and namespace of a `RequestContext`

## The storage contract

`WorkflowStorage` (`src/storage/workflow_storage.rs`) is the single storage contract. The
executor, `WorkflowControlActor`, the gRPC `WorkflowService`, the dashboard and crash recovery hold an
`Arc<dyn WorkflowStorage>` and never name a backend; the executor takes `&Arc<dyn
WorkflowStorage>` because it clones the storage into the tasks of parallel and map steps.

```rust
use plexspaces_workflow::*;
use std::sync::Arc;

let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
```

- 21 required methods are the primitives a backend implements atomically (definitions,
  `create_execution_with_node`, `update_execution_status_with_version`,
  `update_execution_output_with_version`, `complete_execution`, `update_heartbeat`,
  `release_ownership`,
  `create_step_execution_with_attempt`, signals, `list_executions_by_status`,
  `list_stale_executions`, `claim_stale_execution`, ...).
- 4 convenience wrappers (`create_execution`, `update_execution_status`,
  `update_execution_output`, `create_step_execution`) are provided once on the trait on top of
  the required methods, so they cannot differ between backends.
- `release_ownership(ctx, node_id)` is for a graceful shutdown: the RUNNING executions of the
  caller's scope owned by `node_id` lose their owner and their heartbeat is reset to the epoch,
  so they count as stale at once and another node can claim them without waiting for the
  heartbeat threshold. It returns how many were released and is called once per tenant scope.
- Backends: `SqlWorkflowStorage` (SQLite/PostgreSQL) and `DynamoDBWorkflowStorage`
  (`ddb-backend`). A node's backend is chosen by configuration through
  `create_workflow_storage_from_runtime(&RuntimeConfig)` (see
  [Choosing the backend](#choosing-the-backend)).
- `WorkflowStorage` is an `async_trait`. A storage call is a database or network round trip, so
  the boxed future and the vtable call are negligible next to it.
- The backend-neutral helpers `make_workflow_definition`, `make_step`, `step_type`,
  `step_config_value` and `step_next` live in `storage::definition_codec` (re-exported at the
  crate root).

## Choosing the backend

`create_workflow_storage_from_runtime(&runtime)` (module `storage::factory`) turns a node's
`RuntimeConfig` into an `Arc<dyn WorkflowStorage>`:

| `runtime.workflow_provider` | Result |
|-----------------------------|--------|
| unset | the shared `runtime.db` (SQLite or PostgreSQL, by its connection string) |
| `sqlite` / `postgres` with its own block | that database; the unified migrations are applied to it at open (the shared `db` is migrated by the node) |
| `sqlite` / `postgres` with no block of its own | the shared `runtime.db` |
| `dynamodb` | DynamoDB tables `{table_prefix}-definitions`, `-executions`, ...; needs a build with the `ddb-backend` feature (`plexspaces-services/ddb-backend`, forwarded by `plexspaces-node/ddb-backend` and the root package), otherwise a configuration error |
| `redis` | refused with a configuration error: there is no Redis workflow backend |

```yaml
runtime:
  db:
    connection_string: sqlite:///var/lib/plexspaces/plexspaces.db
  workflow_provider:            # optional; omit to use the shared db above
    provider_type: dynamodb
    dynamodb:
      region: us-east-1
      table_prefix: plexspaces-workflow
```

Errors are `WorkflowError::Storage("Workflow storage configuration: ...")`. Each storage opens its
own connection pool on the configured database (as the key-value and lock stores do); the pool is
not shared across crates. `resolve_backend` makes the choice without opening anything, which is
how the resolution is unit-tested.

## One contract, two backends

Both backends do the same thing, and the shared conformance suite
(`tests/suite/storage_scenarios.rs`, run by `sqlite_conformance_tests.rs` always and by
`ddb_conformance_tests.rs` against DynamoDB Local) checks it:

- **Scope and keys**: an empty tenant or namespace, or one containing `#`, is `PermissionDenied`
  from every method; a definition id or version that is empty, contains `#`, contains a byte
  below `#` (0x23: control characters, space, `!`, `"`; the constant `MIN_DEFINITION_BYTE`) or is
  longer than 255 bytes is `InvalidDefinition` from every method that takes one, and from a page
  token whose id or version field is such a value (`delete_definition` may leave the version
  empty: every version). The rule makes the DynamoDB key order equal to the SQL byte order by
  construction. One helper (`storage::require_scope` / `require_definition_part`) decides
  both, so a name accepted by one backend is accepted by the other.
- **Deleting a referenced definition** is `InvalidDefinition` naming the id and version, nothing
  deleted, also for "every version". SQL checks first and maps a foreign-key violation (an
  execution created in between) to the same error.
- **Labels** given at creation are stored and returned by `get_execution`, the status listing and
  the stale scan. They are passed through the executor
  (`WorkflowExecutor::start_execution_with_labels`) and the gRPC `StartExecution`.
- **Ordering**, IDENTICAL on both backends and proven by the same conformance scenarios:
  executions by (created_at, execution id) in ONE merged order across the statuses (also with a
  node or definition filter), step history by step execution id (a ULID), definitions by (id,
  version) in byte order, versions in byte order, stale executions longest silent first then
  tenant, namespace and execution id. Ids that take part in an ordering come from a
  per-instance monotonic ULID generator, so rows created in the same second come back in creation
  order; ids from different processes are ordered by time only. Because step history is in id
  order, a reader must not take "the last row of a step" for the latest attempt: the resume log
  picks the reusable row by the HIGHEST ATTEMPT NUMBER. The definition order has no exception
  (see "Scope and keys": ids cannot hold a byte below `#`). One known exception on DynamoDB
  remains: a tenant or namespace with a character below `#` can order the stale scan differently
  (the table key `{tenant}#{namespace}#{id}` compares bytewise, the SQL order compares the
  tenant, then the namespace), and equal heartbeats inside one shard come back in DynamoDB's own
  order (unproven).
- **Paging**: the five lists (`list_definition_versions`, `list_definitions`,
  `get_step_execution_history`, `list_executions_by_status`, `list_stale_executions`) take a
  `CursorPageRequest { limit, after }` and return a `Page { items, next }`; there is no unbounded
  read. `limit` is 1 to 1000: the storage REJECTS 0 and anything above with `InvalidDefinition`
  (the services clamp what a client sends with `CursorPageRequest::from_client`). `next` is `None`
  only when no further row exists; **a short page is not the end** (DynamoDB filters after it
  reads), so follow `next`. A token names the tenant and namespace it was issued for and a token
  of another scope, or a malformed one, or one whose key parts do not fit the query, is
  `InvalidDefinition` ("invalid page token: ..."); a token is bound to its SCOPE only, not to its
  list, and is validated per query. Keyset: a page starts strictly after the last key read. What
  holds exactly: **a row is never returned twice by one sweep when its sort key is immutable**
  (creation time and id, definition id and version, step id) and a row inserted after the cursor
  is seen. The stale scan is the exception: its key is the heartbeat, so a heartbeat between two
  pages can move a row (it is seen again later or missed by that sweep; the runner restarts every
  scan), and a stale page can hold fewer than `limit` items while `next` is present. The
  definition id is a filter ARGUMENT of `list_executions_by_status`, applied in the query, so
  pages are full except the last. A tenant, namespace, definition id or version longer than 255
  bytes is refused (`MAX_KEY_FIELD_LEN`) so a token for any stored key fits the bound. Labels
  are read for the page only. The step history stays
  all or nothing per page; `ResumeLog::load` reads it 500 rows at a time, fails the resume with a
  `Storage` error naming the execution past 100,000 rows, and keeps no partial log when a page
  fails.

```rust
let mut request = CursorPageRequest::first(200);
loop {
    let page = storage
        .list_executions_by_status(&ctx, vec![ExecutionStatus::ExecutionStatusRunning], None, None, request)
        .await?;
    for execution in &page.items { /* ... */ }
    match CursorPageRequest::following(200, page.next) {
        Some(next) => request = next,
        None => break,
    }
}
```
- **`list_definitions` prefix** is a literal, case-sensitive prefix of the name (`%`, `_` and `\`
  are ordinary characters; SQL compares with `substr(...) = ...`, never `LIKE`).
- **`list_stale_executions`** returns only PENDING and RUNNING executions (the scan is for
  recovery; any other status is final and is never stale), each once however often a status is
  listed. A heartbeat-less execution is as stale as its last update says; DynamoDB's recovery
  index is keyed by the heartbeat, so only its claim path (not its scan) can see such an item
  (every item this storage writes has a heartbeat from creation).
- **`list_executions_by_status`** lists a status given twice once; the node filter reads the
  owner's items from DynamoDB's `node_index` instead of every execution of the statuses, and
  (step 8a-4, identical on both backends) lists only the executions the node currently owns in a
  NON-FINAL status: DynamoDB removes `node_owner` in the same conditional write that makes an
  execution final, SQL adds `status NOT IN (final)` to the node filter. A node id is at most
  1536 bytes (`MAX_NODE_ID_LEN`, the GSI key limit is 2048 bytes) on both. On
  DynamoDB each status (or the node) is one query sorted by the immutable `created_key`, and
  the queries are merged into the (creation time, id) order SQL gets from `ORDER BY`; the token
  is one position `[tenant, namespace, creation time, id]` on both backends.
- **Not yet unified**: step execution ids (plain ULID on SQL, `{execution_id}:{ulid}` on
  DynamoDB, whose key schema derives the item from the id); consumers treat them as opaque.

## Database Support

The two implementations of `WorkflowStorage` are `SqlWorkflowStorage` (SQLite and PostgreSQL) and `DynamoDBWorkflowStorage` (behind the `ddb-backend` feature; both follow the same contract, see below).

### SQLite

**Use Cases:**
- Testing and development
- Embedded deployments
- Single-node setups

**Connection:**
```rust
use plexspaces_workflow::*;

// In-memory (for testing)
let storage = SqlWorkflowStorage::new_in_memory().await?;

// File-based
let storage = SqlWorkflowStorage::new_sqlite("sqlite://workflow.db").await?;
```

### PostgreSQL

**Use Cases:**
- Production multi-node deployments
- High-availability setups
- Distributed workflow execution

**Connection:**
```rust
use plexspaces_workflow::*;

// From connection string
let storage = SqlWorkflowStorage::new_postgres(
    "postgresql://user:password@localhost/workflow_db"
).await?;
```

## Database-Specific SQL

The storage layer writes most statements once and rewrites the placeholders per backend; the
remaining differences are:

- **Parameter Placeholders**: `?` for SQLite, `$1, $2, ...` for PostgreSQL
- **Staleness**: the last sign of life is the heartbeat, or without one the last update. SQLite
  columns hold either epoch integers (column defaults) or `CURRENT_TIMESTAMP` text, so the
  predicate converts each by its stored type to epoch seconds (`strftime('%s', ...)`);
  PostgreSQL uses `EXTRACT(EPOCH FROM ...)`
- **Ordering of rows stored in the same second**: signals are consumed in arrival order (SQLite
  breaks the one-second ties by insertion order, `rowid`; PostgreSQL by the monotonic ULID
  `signal_id`); step history is ordered by (`started_at`, `step_execution_id`) and executions by
  (`created_at`, `execution_id`), the ids being monotonic ULIDs of the storage instance
- **Signal consumption**: one `DELETE ... RETURNING` picks and removes the signal (PostgreSQL adds
  `FOR UPDATE SKIP LOCKED`), so concurrent consumers receive distinct signals. Signal rows have
  no tenant column, so the statement itself requires the execution to belong to the caller's
  tenant and namespace
- **Single-row reads** use `fetch_optional`: no row is `NotFound`, a database error is a
  `Storage` error, so a failing query is never reported as a missing row

### DynamoDB

`DynamoDBWorkflowStorage` (feature `ddb-backend`) creates its four tables
(`{prefix}-definitions`, `-executions`, `-step-executions`, `-signals`) on first use and follows
the same contract as the SQL backend. An existing table is left alone but must have the
indexes below, with the expected keys and projection; otherwise startup fails naming the index
(a table that is still being created is waited for). Items are keyed
`{tenant}#{namespace}#{id}`; a definition is partition `{tenant}#{namespace}#{id}` with sort key
`DEF#{version}`, so all versions of a definition share one partition and a definition id or
version containing `#` (or an empty one; an empty version is accepted by `delete_definition`
only, meaning every version) is refused with `InvalidDefinition`, as an empty id or version is on
SQL. Step execution
ids are `{execution_id}:{ulid}`, so `get_step_execution` and `complete_step_execution` address the
item by key (no scan, no extra index), and signal sort keys are
`SIGNAL#{escaped name}#{received_at}#{signal_id}` (`%` and `#` in the name are escaped), so
signals received in the same second are all kept and one name never matches another's keys.

Global secondary indexes:

| Table | Index | Partition / sort key | Used by |
|-------|-------|----------------------|---------|
| definitions | `scope_index` | `tenant_namespace` / `definition_order` = `{id}#{version}` (all attributes) | `list_definitions` (paged by a range condition on the sort key) |
| executions | `status_index` | `status_scope` = `{tenant}#{namespace}#{STATUS}` / `created_key` = `{created_at, 20 digits}#{execution id}` (all attributes) | `list_executions_by_status` |
| executions | `node_index` | `node_owner` = `{tenant}#{namespace}#{node}` / `created_key` (all attributes; sparse: in-flight executions only) | node filter, `release_ownership` |
| executions | `recovery_index` | `recovery_shard` / `last_heartbeat` (keys and `not_before`) | `list_stale_executions` (cross-tenant) |
| executions | `definition_index` | `definition_ref` / `pk` (keys only) | `delete_definition` (is a version referenced?) |

**Tables created by an earlier build must be recreated** (pre-release; no migration): the
status and node indexes are keyed (the sort key of both is the immutable
`created_key`; `status_created` and `node_heartbeat` are gone because a heartbeat rewrote
`node_heartbeat` and a sweep over it could loop) and `scope_index` is sorted by `definition_order`.
At startup the storage checks every index and fails naming the one that differs. The SQL
keyset indexes were added to the creating schema files in place (see
`db/migrations/{sqlite,postgres}`), so an existing SQL database must be recreated too (step
8a-4 added `(tenant_id, namespace, created_at, execution_id)` for the default listing of every
status, again in place; DynamoDB tables whose `node_index` holds finished executions of an
earlier build keep them until recreated).

**Known limits of the DynamoDB backend (never run against DynamoDB Local):**
- *Hot GSI partitions.* Every execution of a scope in one status shares ONE `status_index`
  partition (`{tenant}#{namespace}#{STATUS}`), and every status write moves an item between two
  such partitions; a very busy scope concentrates its writes there (the base table and the
  sharded recovery index do not have this limit). The node index partition holds one node's
  in-flight work.
- *Projection ALL.* `scope_index`, `status_index` and `node_index` project every attribute, so
  each write to an indexed item, a heartbeat included (no index KEY changes, but every
  projected attribute is copied), is also applied to those indexes: storage and write cost grow
  with the item size
  (input, output and labels included; 400 KB item limit).
- *Consistent-index assumption of the suite.* The `#[ignore]` DynamoDB conformance suite
  assumes the GSIs are read-your-writes (DynamoDB Local updates them synchronously); on real
  AWS the same scenarios would be flaky because an index is eventually consistent.

GSIs are eventually consistent (DynamoDB Local updates them synchronously), so no
read-your-write path uses one. Every read of a base-table key or partition
(`get_definition`, `get_execution`, `get_step_execution`, the step history, the versions of a
definition, the signal queue, the candidates of a stale scan) is a strongly consistent read, and
`delete_definition` without a version and `list_definition_versions` query the definition's own
partition, so they see a definition saved a moment ago. Only `list_definitions` goes through
`scope_index` and may miss a definition saved a moment ago. `claim_stale_execution` is a
conditional write on the base table that checks status and staleness itself, and `check_signal`
deletes with `attribute_exists`. Every execution carries a `last_heartbeat` from creation.

`recovery_index` is **sparse and sharded**: the attribute `recovery_shard`
(`{status}#{0..8}`, the shard the FNV-1a `plexspaces_common::stable_bucket` of the execution id;
changing that function re-shards stored data) exists only while an execution
is PENDING or RUNNING and is removed by every transition to another status (completed, failed,
cancelled, timed out), so the index holds the in-flight executions only and a status spreads over
eight partitions instead of one hot one. The stale scan queries the eight shards of each wanted
status (four queries at a time), then reads each candidate from the table with a strongly
consistent read and keeps it only if it is still in flight and stale. The query filters out a
backed-off execution (`not_before` in the future) before the read; the index projects
`not_before` for that. A backed-off item stays in the head of the index inside its window and
can make a page short (the cursor is still returned).

`create_execution` checks in the same transaction that the definition exists in the caller's
scope (`NotFound` otherwise, like the SQL foreign key) and stores the labels as a map attribute,
which `get_execution` returns. `delete_definition` with an empty version deletes every version,
as on SQL.

`delete_definition` refuses a definition that executions still reference, like the SQL foreign
key: `InvalidDefinition` naming the id and version ("is still referenced by executions"). An
empty version refuses if **any** version is referenced and then deletes nothing. The lookup is
`definition_index`, partitioned by `definition_ref` =
`{tenant}#{namespace}#{definition_id}#{definition_version}`, so only the caller's own scope is
consulted and other tenants' executions neither block nor appear in the message. The index is
keys only and **not sparse**: `definition_ref` is written when the execution is created and never
changed, so every execution, in any status, is indexed for as long as its item exists (the SQL
foreign key also holds for finished executions).

This is a check followed by a delete, **not an atomic operation**, and the index is eventually
consistent. An execution created between the check and the delete, or not yet visible in the
index, can end up referencing a deleted definition; it keeps its stored state and a later
`execute_from_state` of it fails with `NotFound` for the definition. Closing the window would need
a reference marker on every definition item, updated by each create; that was rejected. Creation
itself has no such window: it checks the definition in the same transaction as the write.

### Recreating existing databases

Pre-release, the storage layout is edited in place and carries no compatibility with earlier
builds:

- The SQLite/PostgreSQL migrations `010`/`011` and the `:memory:` schema changed (definitions are
  keyed by tenant, namespace, id and version; the redundant tenant index on definitions is gone),
  so **existing databases must be recreated**. On a database that already applied the old
  migrations sqlx rejects the edited files by checksum.
- The proto fields `Step.config`, `WorkflowExecution.input/output`, `StepExecution.input/output`
  and `StartExecutionRequest.input` changed from `Struct` to `Value`; data written before is not
  readable.
- DynamoDB tables written by earlier versions use other key layouts (definitions are keyed
  `{tenant}#{namespace}#{id}` / `DEF#{version}`), lack the indexes above, or have the old
  `recovery_index` (partition `status`, all attributes, no sparse shard attribute, or keys only
  without `not_before`), or lack the `definition_index` and the `definition_ref` attribute of
  existing executions; they must be deleted and recreated. Startup fails naming the index when
  its shape differs.
- The execution row gained `resume_attempts` (`INTEGER NOT NULL DEFAULT 0`) and `not_before`
  in migration `011` and the `:memory:` schema (a number attribute on DynamoDB): existing
  databases and tables must be recreated.

## Steps and JSON Values

`make_step(id, name, step_type, config, next, on_error, retry)` returns `Result<Step, WorkflowError>`.
A step `config`, an execution `input`/`output`, a step execution `input`/`output` and a signal
payload are any JSON value. They are `google.protobuf.Value` fields in the proto and plain JSON
text in the database; `plexspaces_proto::json_value` is the one converter (see the
[proto crate README](../proto/README.md)).

A protobuf number is a 64-bit float, so **JSON integers beyond +/-2^53 are rejected**. Every
storage write of a JSON value (create execution, update output, create/complete step execution,
send signal) and `make_step` fail with `WorkflowError::Serialization` instead of storing a value
that would later fail to read. Whole numbers read back as integers (`3.0` becomes `3`), and
NaN/infinity read as `null`. A field that was never set reads as `None` (`input_value()` returns
`Option<serde_json::Value>`); an explicit JSON `null` is `Some(Value::Null)`.

A listing (`list_executions_by_status`, `list_stale_executions`, `list_definitions`) on either
backend skips a stored row that cannot be read - JSON text that does not parse, an unknown
status, a number the protobuf type cannot hold, an undecodable definition, a missing tenant on a
stale-scan item - and logs a warning with the row kind, its id and the error code (never the
payload); one unreadable row does not fail the list. The one exception is
`get_step_execution_history`, which is all or nothing: a step row that cannot be read fails the
read with a `Storage` error naming the step execution id (never the payload), on SQL and
DynamoDB, because a resume replays this history and a skipped COMPLETED row would make it run
that step again. Each
backend parses a row in one place (`parse_execution_row` and `parse_step_row` on SQL,
`item_to_execution` and `item_to_step_execution` on DynamoDB), and a column or attribute
that is present but of the wrong type or unparsable is an error, never silently `None` or a
default. Reading that row directly returns the error.

`check_signal` consumes the oldest signal of a name atomically. A stored payload that is not
valid JSON is consumed too and skipped with the same warning, on both backends, so it cannot
block the signals behind it. A delete that fails never returns the payload.

## Write fencing (compare-and-set)

Both backends fence the final writes, with no extra trait method:

- `complete_step_execution` applies only while the step is still RUNNING. A step closed
  meanwhile (a resume closed a crashed attempt as CANCELLED, another writer completed it) is
  `ConcurrentUpdate`; a missing or foreign step stays `NotFound`. SQL: `AND status = 'RUNNING'`;
  DynamoDB: a condition on the status next to `attribute_exists`. This also makes moot the
  difference in how a close treats the output column (SQL clears it, DynamoDB keeps the old
  value): a RUNNING row has no output to clear and a closed row is never rewritten.
- The status and output writes of an execution apply only while it is not final (COMPLETED,
  FAILED, CANCELLED, TIMED_OUT), with or without an expected version; otherwise
  `ConcurrentUpdate`. A resume cannot turn CANCELLED into COMPLETED. Consequence: a finished
  execution cannot be cancelled (the gRPC `CancelExecution` answers `FAILED_PRECONDITION`, the
  actor's `Cancel` returns `ConcurrentUpdate`) and an output cannot be added after completion.
- The loser stops cleanly: the executor returns `WorkflowError::ConcurrentUpdate` (naming the
  execution for `start_execution_with_heartbeat`), drops the branches of a parallel or map step
  and does not mark the execution FAILED. `supersede_interrupted` treats a refused close as
  "completed meanwhile": it leaves the row alone and runs the step as the next attempt.
- A lost claim is expected in a multi-node deployment and is not a failure.

`execute_from_state` is single-caller and claim-only: it refuses an execution that is already
final (`WorkflowError::Execution`), and it is NOT safe next to another resume of the same
execution (both read the same history; only the final writes are fenced, not the duplicate rows
or the side effects). `execute_from_state_with_heartbeat` is the multi-node-safe resume: it beats
once before it reads the history (the ownership proof) and then every interval.

Limits of the fence: the zombie window (a displaced node learns at its next beat, so it can run
for up to one interval plus a database call; its late step and status writes are refused but its
side effects are not), the heartbeat interval must be well below the stale threshold (a third
is the rule of the example, which checks it), SQLite stamps heartbeats with whole-second
`CURRENT_TIMESTAMP` and `claim_stale_execution` compares with a strict `>`, and the heartbeat
shares the walk's task, so a step that blocks the thread also stops the beats (a node-level
runner is being designed separately). `release_ownership` must only be called after the owner's
runs have stopped or been awaited, and it releases RUNNING rows only (PENDING rows wait out the
stale threshold). The conformance suite has run on SQLite only; the DynamoDB and PostgreSQL
parity claims are unverified until the `#[ignore]` DynamoDB suite and a PostgreSQL run exist.

## Definition validation

Step ids, parallel branch ids and map item ids (`{step}-item-{i}`) share one namespace (the step
history is keyed by step id). `save_definition` on both backends, `start_execution` and
`execute_from_state` refuse a definition in which two of them are equal - duplicate step ids,
duplicate branch ids, a branch named like a step, a step or branch named like an item of a map
step - with `InvalidDefinition` naming the id (`storage::definition_codec::validate_definition`).

## Optimistic Locking

All update operations support version-based optimistic locking to prevent race conditions:

```rust
// Update with version check
storage.update_execution_status_with_version(
    &ctx,
    &execution_id,
    ExecutionStatus::ExecutionStatusRunning,
    Some(expected_version)
).await?;

// If version mismatch, returns WorkflowError::ConcurrentUpdate
```

## Tenant Isolation

Every storage method takes a `&RequestContext` and is scoped to its tenant and namespace.

- **Fail closed**: a context with an empty tenant or an empty namespace is refused with
  `WorkflowError::PermissionDenied` by every method (the error carries no detail). It is never
  read as "any tenant" or "any namespace". `PermissionDenied` maps to gRPC `PERMISSION_DENIED`.
  On DynamoDB a `#` in the tenant or namespace is refused too, because `#` separates the parts
  of every key (`{tenant}#{namespace}#...`).
- Every execution, step and signal method returns `WorkflowError::NotFound` for an execution
  owned by another tenant or namespace, the same as for a missing one, and leaves the data
  unchanged. The SQL backend checks ownership in the write itself (tenant and namespace in the
  `UPDATE` predicate; for the step and signal tables, which have no tenant column, a join or
  subquery on the owning execution row, or `INSERT ... SELECT` from it); `check_signal` resolves
  the scoped execution first. DynamoDB keys embed tenant and namespace, and writes add
  `attribute_exists(pk)` conditions or a transaction guarded by a `ConditionCheck` on the
  execution item.
- **Definitions** are keyed by `(tenant_id, namespace, id, version)`: two tenants can hold the
  same definition id and version, and saving one never touches the other. An execution refers to
  its definition by the same four columns. (Databases created before this key must be recreated;
  the migrations were edited in place.)

`list_stale_executions` is the one cross-tenant scan: after a node dies, recovery must find the
executions of every tenant it owned. It takes a `&RecoveryScope`, a proof built with
`RecoveryScope::from_system_context(&RequestContext::system_admin())`, which fails with
`PermissionDenied` for any tenant context. It returns each execution paired with a
`RequestContext` for that execution's own tenant and namespace; the follow-up calls
(`claim_stale_execution`, `update_heartbeat`, `update_execution_output`, ...) must use that
context, so every takeover stays inside its own tenant. A recovery service that serves one
tenant passes `Some((tenant_id, namespace))` as the second argument, so the rows of other
tenants are never loaded (on DynamoDB their items are never read; an empty tenant or namespace
in the filter is `PermissionDenied`). DynamoDB reads the cross-tenant, sharded `recovery_index`,
so the scan touches only the in-flight executions whose heartbeat is old, not the whole table.

`RecoveryScope` has no public constructor besides `from_system_context`. It is a documented
call-site proof derived from `RequestContext::system_admin()`, not positive proof inserted by
the authentication layer. Rust cannot restrict who may call `RequestContext::system_admin()`
inside one workspace, so the type makes the privilege explicit at the call site; it does not
stop hostile in-process code. The dashboard's scope helper can build a system context
(unauthenticated node, request without a tenant); it is used only for the dashboard's reads,
which storage refuses without a tenant, and must never be turned into a `RecoveryScope`.
A stronger design would require an `AuthenticatedNodeCall` of kind `NodeCallKind::Internal` as
the proof (see `PROJECT_TRACKER.md`).

## Health Monitoring

Workflows track heartbeats for health monitoring:

```rust
// Update heartbeat (ctx is the execution's tenant/namespace)
storage.update_heartbeat(&ctx, &execution_id, "node-1").await?;
```

`update_heartbeat` is NotFound for a missing or foreign execution, and `ConcurrentUpdate` if
the execution is owned by a different node (or by none), on every backend. A node that has lost
an execution to another node finds out on its next heartbeat and must stop working on it.

## Workflow Recovery

### Node Crash Recovery

```rust
let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin())?;

// Find stale workflows (oldest silence first), each with its own context. `None` scans
// every tenant; `Some((tenant_id, namespace))` only that scope. One page per call: a scan
// that wants more follows `page.next`; a runner takes `min(free capacity, 1000)` and keeps
// no cursor between scans (an executed claim leaves the stale set).
let stale = storage.list_stale_executions(
    &recovery,
    None,
    300, // threshold in seconds
    vec![ExecutionStatus::ExecutionStatusRunning],
    CursorPageRequest::first(100),
).await?;

for (execution_ctx, execution) in stale.items {
    // One conditional write checks that the execution is still RUNNING/PENDING, still stale, not
    // backed off and still at the attempt count that was read, changes the owner, counts the
    // takeover and backs the execution off for 300 s. Of several recovering nodes exactly one
    // wins; the others get ConcurrentUpdate. A live owner is never displaced. NotFound for a
    // foreign context. (`ClaimDecision::Exhausted { .. }` fails the execution instead.)
    let decision = ClaimDecision::Resume {
        expected_attempts: execution.resume_attempts,
        retry_delay_secs: 300,
    };
    match storage
        .claim_stale_execution(&execution_ctx, &execution.execution_id, "node-2", 300, decision)
        .await
    {
        Ok(_attempts) => {
            // this node owns it now: resume it (completed steps are skipped) while the
            // executor keeps the heartbeat fresh
            let heartbeat = ExecutionHeartbeat::new("node-2", Arc::new(SystemClock));
            let executor = WorkflowExecutor::new(storage.clone(), dispatcher.clone());
            executor.execute_from_state_with_heartbeat(
                &execution_ctx, &execution.execution_id, &heartbeat,
            ).await?;
        }
        Err(WorkflowError::ConcurrentUpdate(_)) => { /* lost the race, or the owner is back */ }
        Err(e) => return Err(e),
    }
}
```

The proto `WorkflowExecution` carries no version, so recovery uses `claim_stale_execution`, which
checks staleness itself, rather than a version-checked transfer. Callers that read a version
guard their own writes with `update_execution_status_with_version` and
`update_execution_output_with_version`.

### The node-level `WorkflowRunner`

A node does not call the loop above itself: it holds one `WorkflowRunner`
(`src/runner.rs`), which owns the executions the node runs. It is node-agnostic: storage
(`Arc<dyn WorkflowStorage>`), the `Arc<dyn StepDispatcher>` that runs task steps, node id,
`Arc<dyn Clock>` and a `RunnerConfig`.

```rust
let runner = WorkflowRunner::new(storage, dispatcher, "node-1", Arc::new(SystemClock), RunnerConfig::default())?;
runner.spawn_supervisor();                       // the stale scan, every scan_interval
let id = runner.start(&ctx, "wf", "1.0", input, labels).await?;   // owned by this node, detached
let status = runner.status(&ctx, &id).await?;    // execution + whether this node runs it
runner.cancel(&ctx, &id).await?;                 // abort + wait for the task to end, THEN write CANCELLED
runner.resume(&ctx, &id).await?;                 // claim a stale execution, resume it detached (WorkflowControlActor `resume`)
runner.scan_once(&proof).await?;                 // one stale scan; needs the cross-tenant RecoveryScope proof
runner.close().await;                            // refuse starts, stop the supervisor
let report = runner.stop_and_release(deadline).await; // abort, JOIN, then release per scope
```

- `start` returns the execution id at once with the execution RUNNING. After `close()` it is
  `RunnerError::ShuttingDown`, at `max_concurrent_runs` `RunnerError::AtCapacity` (nothing is
  written). The executor's `create_new` + `run_new` are the one start path.
- The supervisor claims at most as many stale executions as it has free resume capacity, resumes
  them with the heartbeat, and backs off exponentially after a storage error.
- **Poison executions.** Every claim increments `resume_attempts` in the execution row and sets
  `not_before` (`resume_backoff_initial * 2^attempts`, capped at `resume_backoff_max`, jittered
  down by up to 20 %); the stale scan does not list a backed-off execution and a claim of one is
  refused. An execution already taken over `max_resume_attempts` times (default 5) is failed
  with `error` = `exceeded N resume attempts: ...` and counted in
  `workflow_executions_exhausted_total`; it is final and never recovered again, and it loses its
  owner, so the node that last ran it fails its next heartbeat with `ConcurrentUpdate`. A
  heartbeat after the backoff, or a graceful `release_ownership`, resets the count. The count is
  in the row, so a restarted node and every other node see it. A manual `resume` of an
  execution this node already owns makes no claim and is not counted (a known limit); the
  unattended path, the stale scan, is bounded. See
  [Detailed design](../../docs/detailed-design.md#workflow-storage-tenancy-and-recovery).
- `stop_and_release`: abort the live runs, JOIN every task, only then `release_ownership` once per
  scope of the runs that were live; a deadline that passes mid-release leaves the remaining
  scopes owned (`RunnerStopReport::unreleased_scopes`) and peers take them after the stale threshold.
- `RunnerMetrics` is the sink for `runs_active`, `runs_total{outcome}`, `recovery_scans_total`
  and `claims_total` (labels already bounded); the crate has no metrics dependency, the node
  implements it. `RunnerConfig::from_proto` fills defaults and validates (a heartbeat interval at
  or above the stale threshold is refused).
- `cancel` keeps the run in the live map until its task has really ended (so `wait_until_idle`,
  the drain and a concurrent stop see it); a caller that drops the `cancel` future after the abort
  leaves the execution RUNNING and the supervisor may resume it. A run that panics is `failed`
  (its claim was counted, so a panicking resume is bounded like any poison execution). There is
  no per-tenant quota:
  `max_concurrent_runs` is node-wide, which is a hard prerequisite to fix before `WorkflowService`
  is mounted on the public API.
- `WorkflowControlActor` and the gRPC `WorkflowServiceImpl` start and cancel through the runner
  (the actor's `resume` too: `resumed` means the resume started). See
  [Detailed design](../../docs/detailed-design.md#the-node-level-workflow-runner),
  [Installation](../../docs/installation.md#workflow-runner) and
  [Metrics](../../docs/metrics.md#workflow-runner).

### Auto-Recovery on Startup

The `WorkflowRecoveryService` in `examples/rust/embedded/genomic_workflow_pipeline` is a thin
wrapper around a `WorkflowRunner` for a command line tool:

```rust
let recovery_service = WorkflowRecoveryService::new(storage, ctx, node_id)?;
let report = recovery_service.recover_on_startup().await?;   // scan_once + wait, repeated until a scan claims nothing
// report.recovered / claimed (takeovers of stale executions), report.failed, report.total
```

`WorkflowRecoveryService::with_stale_threshold(storage, ctx, node_id, threshold)` changes the
default threshold (5 minutes). `release_on_shutdown()` is the runner's `stop_and_release`, so that
the node's executions are claimed by another node at once.

### Resuming an interrupted execution

`WorkflowExecutor::execute_from_state` (and the actor's `Resume` message) resume; they do not
start over:

- **Replay and skip.** The step history is read ONCE, with the execution's own
  `RequestContext`. The walk starts at step 0; a step with a COMPLETED row is skipped and its
  recorded output is the next step's input. Choice paths are re-derived from the recorded
  `choice_taken`. One rule in the task runner covers top-level tasks, parallel branches and map
  items (`{step}-item-{i}`): a COMPLETED parent skips all its branches or items, an unfinished
  parent reuses the COMPLETED ones and runs the rest.
- **Replay guard.** A recorded step is reused only if its recorded input equals the recomputed
  input; otherwise the step runs again and a warning is logged. A definition changed under the
  same version is caught only by this guard. Step, branch and item ids must be unique
  (refused at save and at start, see Definition validation).
- **In-flight steps.** A row a crashed attempt left RUNNING is closed as CANCELLED with the
  error "interrupted; superseded by attempt N"; the step runs as attempt N (highest recorded
  attempt + 1). The crash counts against `max_attempts`, but the resumed step always gets at
  least that one attempt. Delivery is at-least-once: make side effects idempotent.
- **Unreadable history.** The resume fails with a `Storage` error naming the execution (and the
  unreadable row); it never starts over from step 0. A foreign tenant's execution is `NotFound`.
- **Final executions.** An execution that is already COMPLETED, FAILED, CANCELLED or TIMED_OUT is
  refused (`WorkflowError::Execution`) and left untouched.
- **Heartbeat.** `execute_from_state_with_heartbeat` / `start_execution_with_heartbeat` take an
  `ExecutionHeartbeat { node_id, interval (default 30 s, clamped to 100 ms..1 h), Clock }`. The
  heartbeat runs on a task of its own, owned by the run (aborted and awaited when the run ends,
  aborted when it is dropped), so a branch that blocks cannot starve it.
  The first beat comes before the history is read (ownership proof), so a node that does not
  own the execution writes nothing. A failed beat is logged at warn (tenant, namespace,
  execution, node, time since the last good beat) and retried at the next tick;
  `ConcurrentUpdate` (another node owns the execution) stops the steps and returns
  `WorkflowError::ConcurrentUpdate`. Keep the interval well below the stale threshold.
- **Known limits.** A signal consumed by a step that was RUNNING at the crash is lost (the
  storage keeps no consumed signals); a RUNNING wait restarts its full duration; a graceful
  shutdown that aborts executions leaves RUNNING rows, the same state as a crash.

## Workflow control actor

`WorkflowControlActor` is the control plane for actors and WASM guests: ask it to start, query,
cancel, signal or resume an execution, without gRPC. Use cases: an actor orchestrates a pipeline
by starting and awaiting executions; a Go, Python or TypeScript guest drives workflows with
`ask`; a supervisor restarts the control actor like any actor (the executions it started belong
to the node's runner, so none is lost).

```rust,ignore
let runner = node.workflow_runner().expect("the node is started");
let control = spawn_workflow_control(&ctx, node.service_locator(), "workflow-control", runner)
    .await?;
let reply = control.ask(&ctx, call_message(json!({"query": {"executionId": id}})), timeout).await?;
```

**JSON contract.** The `call` payload is the proto3 JSON of `WorkflowControlRequest` and the
reply payload (`message_type` `call`) the proto3 JSON of `WorkflowControlReply`:

```text
{"start": {"definitionId": "order", "definitionVersion": "1.0", "input": {"n": 7}}}
  -> {"started": {"executionId": "01J..."}}
{"query": {"executionId": "01J..."}}
  -> {"status": {"status": "EXECUTION_STATUS_COMPLETED", "output": {"ok": true}}}
{"cancel": {"executionId": "01J..."}}   -> {"cancelled": {}}
{"signal": {"executionId": "01J...", "signalName": "approval", "payload": {"approved": true}}}
  -> {"signalSent": {}}
{"resume": {"executionId": "01J..."}}   -> {"resumed": {}}
{"query": {"executionId": "missing"}}
  -> {"failure": {"code": "WORKFLOW_ERROR_NOT_FOUND", "message": "Not found: ..."}}
```

- `start` and `resume` return while the run proceeds (PENDING or RUNNING): query for the result.
- Every error is a `failure` with the typed `WorkflowError` code; malformed JSON, an unknown
  field or a missing id is `WORKFLOW_ERROR_SERIALIZATION`. A bad request never crashes the actor.
  The codes: `WORKFLOW_ERROR_STORAGE`, `_SERIALIZATION`, `_NOT_FOUND`, `_INVALID_DEFINITION`,
  `_EXECUTION`, `_CONCURRENT_UPDATE`, `_PERMISSION_DENIED`, `_SHUTTING_DOWN` (the node stops; gRPC
  `UNAVAILABLE`) and `_AT_CAPACITY` (a concurrency limit is reached; gRPC `RESOURCE_EXHAUSTED`) and
  `_STORAGE_UNAVAILABLE` (a transient storage condition; gRPC `UNAVAILABLE`, see below).
- **Tenant scoping.** The actor works in the tenant and namespace of the `RequestContext` it was
  spawned with; a request has no scope field (an unknown field is refused), so it cannot name
  another tenant. The control actor of another tenant answers NOT_FOUND for this tenant's
  executions.
- The codec is `control_json` (`request_from_json`, `request_to_json`, `reply_to_json`,
  `reply_from_json`). Rejected: a controller the node spawns per tenant (needs a system-scope
  behavior registry and a new `ServiceLocator` accessor), Rust-only serde enums, serde derives
  or `pbjson` for the proto messages (not proto3 JSON / new build pipeline). See
  [Detailed design](../../docs/detailed-design.md#workflow-control-actor).

## Step Execution

- **Wait**: `duration_ms`, `duration_secs` (fractions allowed) or `until` (RFC 3339; a past
  timestamp waits zero). A negative, non-numeric, NaN or unrepresentable duration, or an
  unparsable timestamp, fails the step (`InvalidDefinition`) with the reason recorded on the
  step; it never panics.
- **Signal**: polls `check_signal` with `plexspaces_common::compute_backoff` (10 ms, doubling,
  capped at 1 s, or 30 s when the storage rings a bell for each stored signal, which also
  wakes the wait at once; up to 50% jitter so waiting executions do not poll in lockstep), and never
  sleeps past the optional `timeout_ms` deadline; the signal is checked once more at the
  deadline. Without `timeout_ms` the step waits until the execution future is dropped. A
  missing `signal_name`, an invalid `timeout_ms` or a storage error while waiting fails the
  step; the step is never left `RUNNING`. A signal sent with a JSON `null` payload ends the wait
  and leaves the step's data unchanged; an object payload is merged over the input.
- **Task retries**: wait the step's `RetryPolicy` backoff between attempts, computed by
  `plexspaces_common::compute_backoff` (`jitter_ratio` 0 gives the exact schedule). Only
  `max_attempts` and the delays of the policy are used; `retryable_errors` and a workflow-level
  default retry are not applied yet.
- **Choice**: a malformed choice fails the step the same way.
- **Config numbers** (`duration_ms`, `timeout_ms`, `delay_ms`, `max_concurrency`, `fail_count`,
  `factor`) must be non-negative whole numbers; anything else is `InvalidDefinition`, never
  silently converted to `0`.
- **Parallel and map** steps run their branches and items INSIDE the future that executes the
  workflow (a `FuturesUnordered`, which polls only the branches that were woken; a map in batches
  of `max_concurrency`), not as spawned tasks: dropping or aborting that future drops every branch
  at once, so no branch can write step records afterwards and joining the run's task proves it.
  The branches share the run's task (CPU-bound steps of one run do not use several threads), a
  branch that blocks stalls the whole run, and a branch that panics panics the run (the runner
  reports it `failed`; a resume recovers it).
- **The heartbeat runs on a task of its own**, owned by the run: a branch that blocks inside one
  poll cannot stop the beats and get a live run claimed by a peer. The run aborts and awaits the
  task when it ends; the runner keeps a run in its live map until the heartbeat task has ended,
  so a stop joins it too. A claim the heartbeat finds lost stops the run with `ConcurrentUpdate`.
- **Step width limits.** A parallel step may have at most `MAX_STEP_WIDTH` (1,000) branches and a
  map step at most 1,000 items: a definition above the limit is `InvalidDefinition` when it is
  saved and when an execution starts or resumes (SQL and DynamoDB alike). A map without
  `max_concurrency` runs `DEFAULT_MAP_CONCURRENCY` (64) items at once, not all of them; an
  explicit `max_concurrency` is honoured up to the width.

## Testing

Tests are in `src/` (unit) and `tests/integration_tests.rs` (suites under `tests/suite/`):

```bash
cargo test -p plexspaces-workflow --lib
cargo test -p plexspaces-workflow --test integration_tests

# DynamoDB tests need DynamoDB Local and are #[ignore]d without it; see
# ../../docker-compose.aws-local.README.md (DYNAMODB_ENDPOINT_URL)
cargo test -p plexspaces-workflow --features ddb-backend --test integration_tests -- --ignored
```

No test waits for the clock. Waits and timeouts run on a paused clock through
`plexspaces_test_utils::wait::run_in_virtual_time`, which moves the clock by 1 ms per poll
instead of letting tokio advance it whenever the runtime is idle (a SQLite query in flight counts
as idle and a plain `tokio::time::pause` would then fire the pool's 30 second acquire timeout
early). Tests that wait for a state use `wait_until`, and cancellation is checked by counting the
runtime's live tasks.

### Test Coverage

The tests cover:
- Basic CRUD operations (create, read, update)
- Optimistic locking and concurrent update detection
- Atomic stale takeover (two claimants on separate connections: exactly one wins), a live
  owner is never displaced, the stale predicate on integer and text timestamps
- Health monitoring (heartbeat updates, ownership conflicts)
- Stale workflow detection (heartbeats are backdated in the database, never waited for)
- Signal handling (send, check, consume, arrival order, distinct signals for concurrent
  consumers, unparsable payloads)
- Step execution lifecycle, parallel/map/choice/wait/signal steps, cancellation
- Tenant and namespace isolation, fail-closed scopes on every method, cross-tenant definition
  coexistence
- JSON value limits on every write and unreadable rows in listings
- Error cases (not found, version mismatch)

## Migration Files

Database migrations are in `db/migrations/{sqlite,postgres}/`:

- `010_workflow_definitions.up.sql`: Workflow definition storage, keyed by tenant, namespace, id, version
- `011_workflow_executions.up.sql`: Execution metadata with version and heartbeat
- `012_workflow_execution_labels.up.sql`: Label storage for executions
- `013_step_executions.up.sql`: Step execution history
- `014_signals.up.sql`: Signal storage for workflow communication

Migrations are applied by the unified `plexspaces-db` migration run when the node starts.
They are edited in place rather than extended, so a database created by an earlier version
must be recreated.

## API Reference

See the [API documentation](https://docs.rs/plexspaces-workflow) for detailed API reference.

## References

- [PlexSpaces Architecture](../../docs/architecture.md) - System design overview
- [Detailed Design - Workflows](../../docs/detailed-design.md#workflows) - Comprehensive workflow documentation
- [Use Cases](../../docs/use-cases.md) - Real-world workflow applications
- [Getting Started Guide](../../docs/getting-started.md) - Quick start with workflows
- Implementation: `crates/workflow/src/`
- Tests: `crates/workflow/tests/`
- Proto definitions: `proto/plexspaces/v1/workflow/workflow.proto`

## Examples

See `examples/rust/embedded/genomic_workflow_pipeline` and `examples/rust/embedded/order_processing` for complete examples of workflow orchestration with recovery.
