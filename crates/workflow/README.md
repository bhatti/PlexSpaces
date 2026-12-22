# plexspaces-workflow

Durable workflow orchestration (Step Functions / Temporal style). Definitions, executions, step history and signals are stored in SQL or DynamoDB; any node can take over an execution whose owner died. Every call is scoped to the tenant and namespace of a `RequestContext`.

New to the terms? See [concepts](../../docs/concepts.md). Design background: [detailed design: workflows](../../docs/detailed-design.md#workflows) and [durability](../../docs/durability.md).

```mermaid
flowchart TD
    G[gRPC WorkflowService<br/>plexspaces-services] --> R[WorkflowRunner<br/>one per node]
    A[WorkflowControlActor<br/>JSON call messages] --> R
    R --> E[WorkflowExecutor]
    E --> D[StepDispatcher<br/>ActorStepDispatcher]
    E --> S[(WorkflowStorage)]
    R -->|stale scan, claim| S
    S --- SQL[SqlWorkflowStorage<br/>SQLite / PostgreSQL]
    S --- DDB[DynamoDBWorkflowStorage<br/>feature ddb-backend]
    D -->|call| ACT[target actor]
```

## Key types

| Type | Role |
|------|------|
| `WorkflowExecutor` | Runs the steps of a definition, records every attempt, retries with backoff, resumes interrupted executions. |
| `StepDispatcher` / `ActorStepDispatcher` | Runs one attempt of a task step by sending a `call` to the actor in the step config (`actor`, `method`, `timeout_ms`). |
| `WorkflowRunner` | Per node: starts executions owned and detached, heartbeats them, takes over stale ones (supervisor), cancels, releases ownership on shutdown. |
| `WorkflowControlActor` | Lets actors and WASM guests `start`/`query`/`cancel`/`signal`/`resume` by JSON `ask`, in their own tenant only (`spawn_workflow_control`). |
| `WorkflowStorage` | The one storage contract (`Arc<dyn WorkflowStorage>`); backends are `SqlWorkflowStorage` and `DynamoDBWorkflowStorage`. |
| `RunnerConfig` | Stale threshold (default 300 s), heartbeat interval, concurrency caps, resume attempts (default 5). |

Step types: task, parallel, map, choice, wait, signal. Compensation (`on_error`) is **not** implemented: a failed step fails the execution.

## Example

```rust
use plexspaces_workflow::*;
use plexspaces_actor::{RequestContext, RequestContextExt};

let storage: std::sync::Arc<dyn WorkflowStorage> =
    std::sync::Arc::new(SqlWorkflowStorage::new_in_memory().await?);
let ctx = RequestContext::new_without_auth("acme".into(), "lending".into());
let def = make_workflow_definition("credit-approval", "Credit Approval", "1.0", vec![]);
storage.save_definition(&ctx, &def).await?;
let executor = WorkflowExecutor::new(storage.clone(), dispatcher); // dispatcher: Arc<dyn StepDispatcher>
let id = executor.start_execution(&ctx, "credit-approval", "1.0", serde_json::json!({})).await?;
```

On a node, start through `WorkflowRunner::start` (or the control actor) instead, so the run is owned, heartbeated and recoverable.

## How recovery works

- **Storage is the record.** Status, output, each step attempt and each signal are written as the executor goes.
- **Resume replays.** A resumed execution walks the definition from step 0 and skips every step that has a COMPLETED row, feeding its recorded output forward. The step that was in flight runs again, so delivery is **at-least-once** and step side effects must be idempotent (task calls carry a stable `idempotency_key`).
- **Heartbeat and takeover.** The owner refreshes a heartbeat; `list_stale_executions` finds executions whose owner stopped, and `claim_stale_execution` takes one over atomically. A graceful stop calls `release_ownership` so peers take over at once.
- **Poison executions** are bounded: each claim bumps `resume_attempts` and backs the execution off; after `max_resume_attempts` it is failed with a reason.
- **Write fencing.** Final writes are compare-and-set on both backends, so a displaced node cannot overwrite the new owner (it gets `ConcurrentUpdate` and stops). Limits of the fence are in `src/heartbeat.rs`.

## Storage and tenancy

- Every method takes a `&RequestContext`; an empty tenant or namespace is `PermissionDenied`, and another tenant's execution is `NotFound`.
- `list_stale_executions` is the one cross-tenant scan. It needs a `RecoveryScope` proof built from the system-admin context and returns each execution with its own tenant context.
- Definitions are keyed by tenant, namespace, id and version.

## Database support

`runtime.workflow_provider` picks the backend (`create_workflow_storage_from_runtime`):

| Value | Result |
|-------|--------|
| unset, `sqlite`, `postgres` without its own block | the node's shared `runtime.db` |
| `sqlite` / `postgres` with a block | that database (migrations applied at open) |
| `dynamodb` | tables `{table_prefix}-definitions`, `-executions`, ...; needs the `ddb-backend` feature |
| `redis` | refused: no Redis backend |

SQL file and PostgreSQL databases use the unified migrations; in-memory SQLite builds an inline schema. DynamoDB tables have no migration. The key layout and indexes are in `src/storage/ddb.rs`; the SQL dialect handling (`?` to `$n`, epoch and lock fragments) is `dialect()` in `src/storage/sql.rs` and `src/storage/sql/queries.rs`. Verification status: the conformance suite has run on SQLite only; PostgreSQL and DynamoDB are unverified (`src/storage/workflow_storage.rs`). Pre-release, the schema is edited in place: after pulling a schema change, **recreate the database** (SQL) or **delete the definitions and executions tables** (DynamoDB). Startup names the index whose shape differs.

## Limits

Parallel and map steps run inside the run's own future. A step may have at most 1,000 branches or items (`InvalidDefinition` at save). A node's `RunnerConfig` sets the run-time caps: parallel branches default 256, map items 1,000, map concurrency 64 (a step asking for more fails). JSON integers beyond ±2^53 are rejected. A signal step without `timeout_ms` waits until the run is dropped. SQL step and signal timestamps have one-second resolution.

## Tests and features

`cargo test -p plexspaces-workflow` (unit tests in `src/`, integration suite in `tests/`). Feature `test-support` exposes `SimulatedStepDispatcher`; `ddb-backend` adds DynamoDB. Depends on `plexspaces-actor`, `-proto`, `-facet`, `-common` and `db`; used by `plexspaces-services`, `plexspaces-dashboard` and `plexspaces-node`. Worked example: `examples/rust/embedded/genomic_workflow_pipeline`.
