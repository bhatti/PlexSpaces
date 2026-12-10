// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! # PlexSpaces Workflow Orchestration
//!
//! ## Purpose
//! Provides simple, durable workflow orchestration with Temporal/Step Functions-like patterns.
//! Definitions, executions, step history and signals are persisted in SQL (SQLite/PostgreSQL)
//! or DynamoDB storage, every call scoped to the tenant and namespace of a `RequestContext`.
//!
//! ## Architecture Context
//! This crate implements workflow orchestration as part of PlexSpaces core capabilities:
//! - **Storage is the record of an execution**: the status, output, every step attempt and
//!   every signal are written as the executor goes, so an execution can be queried and taken
//!   over by another node after its owner stops heartbeating. A taken-over execution is
//!   RESUMED: the walk is replayed from the first step and every step the history records as
//!   COMPLETED is skipped, so only unfinished steps run. The step that was in flight runs again
//!   (at-least-once), so its side effects must be idempotent
//! - **The node-level runner**: [`WorkflowRunner`] owns the executions one node runs: it starts
//!   them owned and detached, takes over the stale ones of dead nodes (supervisor), cancels, and
//!   on shutdown aborts and joins its runs before it releases the node's ownership
//! - **The control actor**: [`WorkflowControlActor`] is the control plane for actors and WASM
//!   guests: it starts, queries, cancels, signals and resumes executions of ITS OWN tenant and
//!   namespace on request (start, cancel and resume go through the runner), see
//!   "Workflow control actor" below
//! - **Step Functions Patterns**: Map/reduce, parallel execution, conditional logic, retries
//!   (compensation with `on_error` handlers is not implemented)
//!
//! ### Component Diagram
//! ```text
//! ┌─────────────────────────────────────────────────────────┐
//! │                  Workflow System                        │
//! ├─────────────────────────────────────────────────────────┤
//! │                                                         │
//! │  ┌──────────────────┐        ┌──────────────────┐      │
//! │  │ gRPC Service     │───────►│ WorkflowExecutor │      │
//! │  │ (plexspaces-     │        │ / ControlActor   │      │
//! │  │  services)       │        └────────┬─────────┘      │
//! │  └──────────────────┘                 │                 │
//! │                                       ▼                 │
//! │                          ┌────────────────────────┐    │
//! │                          │ dyn WorkflowStorage    │    │
//! │                          │ - definitions          │    │
//! │                          │ - executions           │    │
//! │                          │ - step history         │    │
//! │                          │ - signals              │    │
//! │                          └───────────┬────────────┘    │
//! │                        ┌─────────────┴────────────┐    │
//! │                        ▼                          ▼    │
//! │              SqlWorkflowStorage     DynamoDBWorkflowStorage │
//! │              (SQLite/PostgreSQL)    (feature ddb-backend)   │
//! └─────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Key Components
//! - [`WorkflowExecutor`]: runs the steps of a definition and records their history
//! - [`StepDispatcher`]: runs one attempt of a task step; [`ActorStepDispatcher`] sends a `call`
//!   to the actor named in the step's [`TaskStepConfig`] (`actor`, `method`, `timeout_ms`) in the
//!   execution's tenant and namespace. `simulated::SimulatedStepDispatcher` (feature
//!   `test-support`) runs `action` steps for tests
//! - [`WorkflowControlActor`]: actor that controls executions by JSON `call` messages;
//!   [`control_json`] is the proto3 JSON codec of its request and reply
//! - [`WorkflowStorage`]: the single storage contract; consumers hold an
//!   `Arc<dyn WorkflowStorage>`
//! - [`storage`]: its two implementations, SQL (SQLite/PostgreSQL) and DynamoDB
//!   (`ddb-backend`), plus the backend-neutral definition helpers. Which backend a node uses
//!   is chosen by configuration (`create_workflow_storage_from_runtime`, module
//!   `storage::factory`); SQL is the only backend configuration selects today
//!
//! The gRPC `WorkflowService` is in `plexspaces-services` (`workflow_service`); it extracts the
//! caller's tenant and namespace and calls this crate with that `RequestContext`.
//!
//! ## Dependencies
//! This crate depends on:
//! - [`plexspaces_actor`]: Actor system, `RequestContext` and the typed workflow reference
//! - `plexspaces_facet`: facets a spawned workflow actor can be given
//! - `plexspaces_db`: SQLite/PostgreSQL connection pools
//! - `plexspaces_common`: the retry backoff (`compute_backoff`) shared by all crates
//! - [`plexspaces_proto`]: Proto definitions (workflow.proto)
//!
//! ## Examples
//!
//! ### Define Workflow in TOML
//! ```toml
//! [workflow]
//! id = "credit-approval"
//! name = "Credit Approval"
//! version = "1.0"
//! default_timeout = "1h"
//!
//! [[step]]
//! id = "check-credit"
//! type = "task"
//! actor = "CreditCheckWorker"
//! method = "check"
//! retry.max_attempts = 3
//! ```
//!
//! ### Start Workflow Execution
//! Every storage call is scoped to the tenant and namespace of a `RequestContext`; an empty
//! tenant or namespace is refused with `WorkflowError::PermissionDenied`.
//! ```no_run
//! use plexspaces_actor::{RequestContext, RequestContextExt};
//! use plexspaces_workflow::*;
//! use serde_json::json;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let storage: std::sync::Arc<dyn WorkflowStorage> =
//!     std::sync::Arc::new(SqlWorkflowStorage::new_in_memory().await?);
//! let ctx = RequestContext::new_without_auth("acme".to_string(), "lending".to_string());
//!
//! let definition =
//!     make_workflow_definition("credit-approval", "Credit Approval", "1.0", vec![]);
//! storage.save_definition(&ctx, &definition).await?;
//!
//! // The dispatcher runs task steps; `ActorStepDispatcher` calls an actor, see `dispatch`.
//! # let actor_service: std::sync::Arc<dyn plexspaces_actor::ActorService> = unimplemented!();
//! let dispatcher = std::sync::Arc::new(ActorStepDispatcher::new(actor_service));
//! let executor = WorkflowExecutor::new(storage.clone(), dispatcher);
//! let execution_id = executor
//!     .start_execution(
//!         &ctx,
//!         "credit-approval",
//!         "1.0",
//!         json!({"applicant_id": "APP-123", "loan_amount": 50000}),
//!     )
//!     .await?;
//!
//! let execution = storage.get_execution(&ctx, &execution_id).await?;
//! println!("Status: {:?}", execution.execution_status());
//! # Ok(())
//! # }
//! ```
//!
//! ## Design Principles
//!
//! ### Proto-First
//! All workflow data models and service contracts defined in `workflow.proto`:
//! - WorkflowDefinition: Versioned workflow template
//! - WorkflowExecution: Running instance metadata
//! - Step types: Task, Parallel, Map, Choice, Wait, Signal
//! - RetryPolicy: Exponential backoff retry policy (canonical, from common.proto)
//!
//! ### Storage
//! - Workflow definitions (versioned templates, keyed by tenant, namespace, id and version)
//! - Workflow executions (status, owner node, heartbeat, input, output, version for
//!   optimistic updates)
//! - Step executions (one record per attempt, the history for debugging and for choosing the
//!   successor of a choice step)
//! - Signals (consumed once, oldest first)
//! - Execution labels: both stores keep the labels given at creation and return them with the
//!   execution
//!
//! Execution never relies on state held only in memory: `WorkflowExecutor::execute_from_state`
//! RESUMES an execution. It reads the step history once, replays the walk from the first step
//! with the input the storage holds and skips every step that already has a COMPLETED row
//! (feeding its recorded output to the next step), so only the unfinished steps run. A row a
//! crashed attempt left RUNNING is closed as CANCELLED ("interrupted; superseded by attempt
//! N") and the step runs again as attempt N, which counts against its `max_attempts`.
//! Delivery is at-least-once for the step that was in flight, so its side effects must be
//! idempotent. See `docs/detailed-design.md` ("Workflow Storage, Tenancy and Recovery").
//!
//! ### Write fencing (who may finish what)
//! The storage fences the final writes with compare-and-set, on both backends: a step
//! execution is completed only while it is still RUNNING, and an execution's status and
//! output are written only while it is not final (COMPLETED, FAILED, CANCELLED, TIMED_OUT);
//! otherwise the write is refused with `WorkflowError::ConcurrentUpdate`. A run that is
//! refused (or whose heartbeat finds another owner) stops cleanly, drops its parallel/map
//! branches and returns `ConcurrentUpdate` (a lost race, not a workflow failure).
//! `execute_from_state` is single-caller and claim-only (it refuses a final execution and is
//! not safe next to another resume of the same execution); `execute_from_state_with_heartbeat`
//! beats once before the first step to prove ownership and is the multi-node-safe variant.
//! The limits (the zombie window of one interval plus a database call, the interval being well
//! below the stale threshold, unfenced side effects) are in [`heartbeat`].
//! A definition in which two steps would share an id (steps, branches and map items share one
//! namespace) is refused when it is saved and when an execution starts.
//!
//! ### Simplicity
//! The executor is a library over the storage - no separate workflow engine process:
//! - Reuses the actor infrastructure: the control plane is an ordinary actor
//! - Recovery is a storage operation: `list_stale_executions` nominates executions whose owner
//!   stopped heartbeating and `claim_stale_execution` takes one over atomically; a node that
//!   shuts down gracefully calls `release_ownership` so that its executions count as stale at
//!   once instead of after the heartbeat threshold
//! - Poison executions (a resume that never succeeds) are bounded by a counter stored with the
//!   execution: each claim increments it and backs the execution off, a heartbeat after the
//!   backoff or a graceful release resets it, and an execution claimed `max_resume_attempts`
//!   times is failed with a reason (see [`ClaimDecision`] and the runner configuration)
//!
//! ## Features
//!
//! ### Step Types
//! - **Task**: Execute actor method
//! - **Parallel**: Execute steps concurrently
//! - **Map**: Parallel iteration over collection (map/reduce)
//! - **Choice**: Conditional branching
//! - **Wait**: Delay execution
//! - **Signal**: Wait for external event (human-in-the-loop)
//!
//! ### Retry Policy
//! - Exponential backoff with configurable rate and jitter (`plexspaces_common::compute_backoff`)
//! - Per-step retry config
//!
//! ### Compensation (Saga Pattern)
//! Not implemented: a step stores an `on_error` field, but no compensation step runs when a
//! step fails; the execution is marked failed.
//!
//! ### Workflow control actor
//! Use cases: an actor orchestrates a pipeline by starting and awaiting executions; a WASM
//! guest (Go, Python, TypeScript) drives workflows with `ask`, without gRPC; a supervisor
//! restarts the control actor like any actor, and the executions it started live in the node's
//! runner, so a restart loses none of them.
//!
//! The actor works in the tenant and namespace it was spawned in
//! ([`spawn_workflow_control`] takes the `RequestContext` and the node's runner); a request has
//! no scope field and one that names a scope is refused, so a caller can never reach another
//! tenant. Send a `call` whose JSON payload is the proto3 JSON of `WorkflowControlRequest`;
//! the reply is a `call` message with the proto3 JSON of `WorkflowControlReply`. Any failure,
//! a malformed payload included, is a `failure` reply with the typed `WorkflowError` code
//! (`WORKFLOW_ERROR_STORAGE`, `_SERIALIZATION`, `_NOT_FOUND`, `_INVALID_DEFINITION`,
//! `_EXECUTION`, `_CONCURRENT_UPDATE`, `_PERMISSION_DENIED`, `_SHUTTING_DOWN`, `_AT_CAPACITY`,
//! `_STORAGE_UNAVAILABLE`).
//! ```text
//! request: {"start": {"definitionId": "order", "definitionVersion": "1.0", "input": {"n": 7}}}
//! reply:   {"started": {"executionId": "01JXYZ..."}}
//! request: {"query": {"executionId": "01JXYZ..."}}
//! reply:   {"status": {"status": "EXECUTION_STATUS_COMPLETED", "output": {"ok": true}}}
//! request: {"query": {"executionId": "unknown"}}
//! reply:   {"failure": {"code": "WORKFLOW_ERROR_NOT_FOUND", "message": "Not found: ..."}}
//! ```
//! The other operations are `cancel`, `resume` (`{"executionId": ...}`) and `signal`
//! (`{"executionId", "signalName", "payload"}`); they reply `{"cancelled": {}}`,
//! `{"resumed": {}}` and `{"signalSent": {}}`. `start` and `resume` return while the execution
//! runs: query it for the result.
//!
//! ### Signals and Queries
//! - Send signals to running workflows (external events)
//! - Query workflow state without side effects
//! - Supports human-in-the-loop workflows
//!
//! ## Testing
//! ```bash
//! # Run tests
//! cargo test -p plexspaces-workflow
//!
//! # Check coverage
//! cargo tarpaulin -p plexspaces-workflow
//! ```
//!
//! ## Known Limitations
//! - A task step calls one actor method with the step input and uses the reply as its output;
//!   the handler must drop a redelivery that carries the same `idempotency_key` (delivery is
//!   at-least-once)
//! - A signal step without `timeout_ms` waits until the execution future is dropped
//! - A parallel step starts all its branches at once and a map step `max_concurrency` items
//!   (default [`DEFAULT_MAP_CONCURRENCY`]); a step may have at most [`MAX_STEP_WIDTH`] branches
//!   or items (`InvalidDefinition` at save and at start). The branches run inside the run's own
//!   future: dropping the execution future drops the ones still running, and a branch that
//!   blocks or panics affects the whole run (its heartbeat runs on a task of its own)
//! - JSON integers beyond +/-2^53 in inputs, outputs, signals and step configs are rejected
//!   with `WorkflowError::Serialization` (a protobuf number is a 64-bit float)
//! - Step and signal timestamps of the SQL stores have one-second resolution

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod control_json;
pub mod dispatch;
pub mod executor;
pub mod heartbeat;
mod resume;
pub mod runner;
#[cfg(any(test, feature = "test-support"))]
pub mod simulated;
pub mod storage;
pub mod workflow_ref;

#[cfg(feature = "ddb-backend")]
pub use storage::ddb::DynamoDBWorkflowStorage;
pub mod types;
pub mod workflow_actor;

// Re-exports for convenience
pub use dispatch::{
    ActorStepDispatcher, StepCall, StepDispatchError, StepDispatcher, TaskStepConfig,
    TaskStepConfigExt,
};
pub use executor::{FanOutLimits, WorkflowExecutor};
pub use heartbeat::{
    ExecutionHeartbeat, DEFAULT_HEARTBEAT_INTERVAL, MAX_HEARTBEAT_INTERVAL, MIN_HEARTBEAT_INTERVAL,
};
// The clock an `ExecutionHeartbeat` takes, so callers need no dependency of their own on it
pub use plexspaces_common::{Clock, ManualClock, SystemClock};
// The page every storage list returns, so callers need no dependency of their own on it
pub use plexspaces_common::paging::Page;
pub use runner::{
    ClaimResult, RunOutcome, RunnerConfig, RunnerError, RunnerHealth, RunnerMetrics, RunnerStatus,
    ScanResult, ScanSummary, RunnerStopReport, WorkflowRunner,
};
pub use storage::definition_codec::{
    make_step, make_workflow_definition, step_config_value, step_next, step_type,
    DEFAULT_MAP_CONCURRENCY, MAX_STEP_WIDTH,
};
pub use storage::factory::{
    create_workflow_storage_from_runtime, open_backend, resolve_backend, WorkflowBackend,
};
pub use storage::{ClaimDecision, CursorPageRequest, RecoveryScope, SqlWorkflowStorage, WorkflowStorage};
pub use types::{
    ExecutionStatus, ExecutionStatusExt, RetryPolicy, Step, StepExecution, StepExecutionExt,
    StepStatus, StepStatusExt, StepType, WorkflowDefinition, WorkflowError, WorkflowErrorProto,
    WorkflowExecution, WorkflowExecutionExt, WorkflowExecutionOutputExt,
};
pub use workflow_actor::WorkflowControlActor;

// Re-export WorkflowRef from actor crate (canonical location for all typed refs)
pub use plexspaces_actor::{
    WorkflowRef, WorkflowRefError, DEFAULT_OPERATION_TIMEOUT, DEFAULT_RUN_TIMEOUT,
};

// Keep spawn_workflow here as it has workflow-specific logic
pub use workflow_ref::{spawn_workflow, spawn_workflow_control};
