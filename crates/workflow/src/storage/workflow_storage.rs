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

//! The workflow storage contract
//!
//! ## Purpose
//! [`WorkflowStorage`] is the single contract between the workflow engine (the executor, the
//! workflow actor, the gRPC and dashboard services, crash recovery) and the place workflow
//! definitions, executions, step history and signals are kept. Consumers hold an
//! `Arc<dyn WorkflowStorage>` and never name a backend.
//!
//! ## Architecture Context
//! - [`SqlWorkflowStorage`](super::sql::SqlWorkflowStorage) (SQLite or PostgreSQL) and
//!   `DynamoDBWorkflowStorage` (feature `ddb-backend`) implement it.
//! - Which backend a node uses is chosen by configuration:
//!   [`create_workflow_storage_from_runtime`](super::factory::create_workflow_storage_from_runtime)
//!   reads `RuntimeConfig.workflow_provider` (or the shared `db`).
//! - Both backends behave alike on everything the methods below promise, including the errors
//!   (scope, definition keys, referenced definitions), listing order, labels and the stale scan;
//!   the shared conformance suite in `tests/suite/storage_scenarios.rs` checks it.
//!   **Verification status:** the suite has run on SQLite only. The DynamoDB suite
//!   (`ddb_conformance_tests.rs`) is `#[ignore]` (it needs DynamoDB Local) and the PostgreSQL
//!   statements are the SQLite ones with a dialect switch, never run against PostgreSQL here:
//!   every parity claim for those two backends is unverified until their suites have been run.
//!
//! ## Design decisions
//! - **One trait, required methods are the primitives.** The 20 required methods are the
//!   operations a backend must implement atomically (an optimistic version check, a conditional
//!   insert, a takeover). The four convenience wrappers (`create_execution`,
//!   `update_execution_status`, `update_execution_output`, `create_step_execution`) are provided
//!   once here on top of them, so they cannot drift between backends.
//! - **`async_trait` and dynamic dispatch.** A storage call costs a database or network round
//!   trip (microseconds to milliseconds); the boxed future and the vtable call of
//!   `async_trait` are nanoseconds on top of that. Dynamic dispatch buys one executor, one
//!   actor and one service for every backend without generics spreading through the crate.
//!   `Arc<dyn WorkflowStorage>` is cloned (one atomic increment) where the executor hands the
//!   storage to spawned tasks.
//! - **Tenant isolation is part of the contract.** Every method but the recovery scan takes a
//!   [`RequestContext`] and must refuse an incomplete scope with `PermissionDenied` and report
//!   an entity of another scope as `NotFound`. The one cross-tenant read,
//!   [`list_stale_executions`](WorkflowStorage::list_stale_executions), requires the
//!   [`RecoveryScope`] proof.
//! - **Every list is a keyset page.** `list_definition_versions`, `list_definitions`,
//!   `get_step_execution_history`, `list_executions_by_status` and `list_stale_executions` take
//!   a [`CursorPageRequest`] and return a [`Page`]; an unbounded read is a defect. The contract, the same for all five and both backends:
//!   - *Limit.* `limit` is `1..=MAX_PAGE_SIZE` (1000). The storage REJECTS 0 and anything above
//!     with `InvalidDefinition`; it does not clamp. The services clamp what a client sends
//!     (`clamp_page_size`) before they call.
//!   - *Order.* Each list has a total order (stated on the method) and a page starts strictly
//!     after the key its token names, so rows inserted or changed between two pages never
//!     cause a repeat or a gap among the rows that did not change.
//!   - *The end.* `Page::next` is `None` only when no further row exists at the moment of the
//!     read. A page shorter than `limit` does NOT mean the end, because a backend may filter
//!     after it reads (DynamoDB filters and eventual consistency can drop rows from a page that
//!     has more behind it); a caller follows `next` until it is `None`. A page of exactly
//!     `limit` rows at the end of the data has no `next` (the storage reads one row more to
//!     know).
//!   - *Tokens.* A token is an opaque string. It names the tenant and namespace it was issued
//!     for, and a token of another tenant or namespace is rejected with `InvalidDefinition`
//!     ("invalid page token: belongs to another tenant" / "... namespace"), as is a malformed,
//!     too long or unknown-version token, or a token whose key parts do not fit the query
//!     (a DynamoDB key part that does not belong to the queried status, node or shard). Tokens
//!     are unsigned position markers: a forged token of the caller's own scope only moves the
//!     sweep, because every query is filtered by the caller's tenant and namespace
//!     (docs/security.md, "Page tokens"). A token is bound to its SCOPE only, not to the list
//!     that issued it: it is validated per query (shape, scope, key parts), and one from
//!     another list of the same scope either fails validation or moves the sweep.
//!   - *Key size.* A tenant, namespace, definition id or definition version longer than
//!     [`MAX_KEY_FIELD_LEN`](plexspaces_common::paging::MAX_KEY_FIELD_LEN) bytes is refused on every call
//!     that takes it (`PermissionDenied` for tenant and namespace, `InvalidDefinition` for the
//!     others), so that every key fits the token bound. Execution and step ids are generated
//!     by the storage (26-character ULIDs plus the execution id) and need no length check.
//!   - *Id character set.* A definition id or version contains no
//!     byte below `#` (0x23: control characters, space, `!`, `"`), no `#`, and is not empty
//!     (`MIN_DEFINITION_BYTE` in `storage/mod.rs`), on every call that takes one (save, get,
//!     list versions, delete, create execution, the definition filter of an execution listing)
//!     and in the id and version fields of every page token: `InvalidDefinition`, or the
//!     malformed-token error for a token. With that rule the DynamoDB sort key
//!     `{id}#{version}` orders like the SQL `(id, version)`, so there is NO backend-dependent
//!     definition order. A control character in ANY token field (tenant and namespace
//!     included) is a malformed token, before a backend sees it. One order difference stays on
//!     DynamoDB, and only for the stale scan: the table key `{tenant}#{namespace}#{id}`
//!     compares bytewise, the SQL order compares tenant, then namespace, then id, so a tenant
//!     or namespace holding a character below `#` (a tenant or namespace may; only `#` and the
//!     empty value are refused) can order differently.
//!   - *Node ids.* A node id longer than `MAX_NODE_ID_LEN` (1536 bytes, so the DynamoDB node
//!     index key stays within 2048 bytes) is refused with `InvalidDefinition` at create, claim,
//!     release and as a listing filter, on every backend.
//!   - *Stability.* A row is never returned twice by one sweep when its sort key is immutable
//!     (creation time and id, definition id and version, step id); the stale scan is the
//!     exception (see its documentation). A row inserted between pages that sorts before the
//!     cursor is not seen; one that sorts after it is.
//!   - *Reads are strict where they were strict.* The all-or-nothing rule of the step history
//!     (below) applies to every page: a page with an unreadable row fails. Lists that skipped
//!     an unreadable row with a warning still skip it, and the skipped row still advances the
//!     cursor.
//!   - *Labels* are attached to the page only.

use async_trait::async_trait;
use plexspaces_common::paging::Page;
use serde_json::Value;
use std::collections::HashMap;

use super::paging::CursorPageRequest;
use super::RecoveryScope;
use crate::types::{
    ExecutionStatus, StepExecution, StepStatus, WorkflowDefinition, WorkflowError,
    WorkflowExecution,
};
use plexspaces_actor::RequestContext;

/// What a claim of a stale execution does; the second step of
/// [`WorkflowStorage::claim_stale_execution`]. The caller decides (it owns the retry policy: the
/// storage stays deterministic, and SQL has no portable power function), the storage applies
/// the decision atomically and only if the stored attempt count is still the one the caller saw.
///
/// # Examples
/// ```
/// use plexspaces_workflow::ClaimDecision;
///
/// let resume = ClaimDecision::Resume { expected_attempts: 0, retry_delay_secs: 300 };
/// let give_up = ClaimDecision::Exhausted { expected_attempts: 5, reason: "exceeded 5 resume attempts" };
/// assert_ne!(resume, give_up);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimDecision<'a> {
    /// Take the execution over and resume it.
    Resume {
        /// The `resume_attempts` the caller read; the claim is lost if the stored count differs.
        expected_attempts: u32,
        /// Seconds the execution may not be claimed again, from now: `1..=MAX_RETRY_DELAY_SECS`
        /// (31,536,000, one year). At least one whole second: the claim sets `not_before` to
        /// the whole second of now plus the delay, so with a delay of one second or more the
        /// first heartbeat of the new run (in the same second as the claim) can never count as
        /// outliving the backoff.
        retry_delay_secs: u64,
    },
    /// Fail the execution: it has been taken over too often.
    Exhausted {
        /// The `resume_attempts` the caller read; the write is lost if the stored count differs.
        expected_attempts: u32,
        /// Stored as the execution's `error`; at most `MAX_FAILURE_REASON_LEN` (2,048) bytes,
        /// without a NUL byte (PostgreSQL cannot store one).
        reason: &'a str,
    },
}

/// Storage for workflow definitions, executions, step history and signals.
///
/// See the [module documentation](self) for the design. All methods are scoped to the tenant and
/// namespace of the [`RequestContext`] they receive, except
/// [`list_stale_executions`](Self::list_stale_executions).
///
/// # Examples
/// ```
/// use std::sync::Arc;
/// use plexspaces_workflow::{SqlWorkflowStorage, WorkflowStorage};
///
/// # async fn demo() -> Result<(), plexspaces_workflow::WorkflowError> {
/// let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
/// # let _ = storage;
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait WorkflowStorage: Send + Sync {
    /// Saves a definition, replacing the one with the same id and version in the caller's
    /// scope.
    ///
    /// # Errors
    /// `PermissionDenied` for an incomplete scope; `InvalidDefinition` for an id or version the
    /// backend cannot address, or for a definition in which two steps would be recorded under
    /// one id (duplicate step ids, duplicate branch ids, a step or branch named like an item
    /// of a map step: see [`validate_definition`](super::definition_codec::validate_definition));
    /// `Storage` or `Serialization` otherwise.
    async fn save_definition(
        &self,
        ctx: &RequestContext,
        def: &WorkflowDefinition,
    ) -> Result<(), WorkflowError>;

    /// The definition `id` at `version` in the caller's scope.
    ///
    /// # Errors
    /// `NotFound` if there is none.
    async fn get_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<WorkflowDefinition, WorkflowError>;

    /// One page of the versions of definition `id` in the caller's scope, ordered by version in
    /// byte order (not semantic-version order: the caller that wants the highest version pages
    /// through all of them); an empty page if there is no such definition. Reads the versions
    /// only, so resolving "the latest version" does not decode every definition. Paging
    /// contract: see the [module documentation](self).
    async fn list_definition_versions(
        &self,
        ctx: &RequestContext,
        id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<String>, WorkflowError>;

    /// One page of the definitions of the caller's scope, optionally only those whose name
    /// starts with `name_prefix`, ordered by id, then version, in byte order. The prefix is
    /// literal and case-sensitive (`%` and `_` are ordinary characters). A definition that
    /// cannot be decoded is skipped with a warning. Paging contract: see the
    /// [module documentation](self). The prefix filter runs inside the query, so a page is as
    /// full as the data allows on SQL; on DynamoDB it is a filter on the page read from the
    /// index, which is repeated until `limit` definitions matched or the scope ended, so a
    /// short page is never returned just because the filter removed rows, except when the
    /// per-call read cap is hit (the page is then short but carries a cursor).
    async fn list_definitions(
        &self,
        ctx: &RequestContext,
        name_prefix: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowDefinition>, WorkflowError>;

    /// Deletes version `version` of definition `id`; an empty `version` deletes every version.
    ///
    /// # Errors
    /// `InvalidDefinition` if `id` (or a non-empty `version`) is unusable, or if executions
    /// still reference the definition (any status): the message names the id and the referenced
    /// version and nothing is deleted, also when every version was asked for.
    async fn delete_definition(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<(), WorkflowError>;

    /// Creates a PENDING execution of a definition of the caller's scope, owned by `node_id`
    /// if given, and returns its id (a ULID). The heartbeat starts at creation.
    ///
    /// # Errors
    /// `NotFound` if the definition does not exist in the caller's scope; `Serialization` for
    /// an input a protobuf number cannot hold exactly.
    async fn create_execution_with_node(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
        node_id: Option<&str>,
    ) -> Result<String, WorkflowError>;

    /// The execution `execution_id` of the caller's scope.
    ///
    /// # Errors
    /// `NotFound` if it is missing or belongs to another tenant or namespace.
    async fn get_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<WorkflowExecution, WorkflowError>;

    /// Moves an execution to `status` and sets the timestamps the status implies (the
    /// heartbeat and start time for RUNNING, the completion time for a final status). With
    /// `expected_version` the write applies only if the stored version matches
    /// (optimistic locking); every successful write increments the version.
    ///
    /// A final execution (COMPLETED, FAILED, CANCELLED, TIMED_OUT) is never written again:
    /// the write is a compare-and-set on the status, so a resume or a zombie executor cannot
    /// turn a CANCELLED execution into COMPLETED.
    ///
    /// # Errors
    /// `NotFound` for a missing or foreign execution; `ConcurrentUpdate` if
    /// `expected_version` does not match or the execution is already final.
    async fn update_execution_status_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: ExecutionStatus,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError>;

    /// Records the output of an execution, with the same version check, the same refusal of a
    /// final execution and the same errors as
    /// [`update_execution_status_with_version`](Self::update_execution_status_with_version).
    async fn update_execution_output_with_version(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
        expected_version: Option<u64>,
    ) -> Result<(), WorkflowError>;

    /// Records `output` and moves the execution to COMPLETED in ONE write (one statement on SQL,
    /// one conditional `UpdateItem` on DynamoDB), so a crash cannot leave an output without its
    /// status. Same refusal of a final execution (a zombie finishing late) and same errors as
    /// [`update_execution_status_with_version`](Self::update_execution_status_with_version).
    /// Rejected: the two writes `update_execution_output` + `update_execution_status` (a crash
    /// between them leaves a RUNNING execution that already has its output).
    async fn complete_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError>;

    /// Refreshes the heartbeat of an execution owned by `node_id`. A heartbeat that arrives after
    /// the execution's `not_before` (the run outlived the backoff a claim set) resets its
    /// `resume_attempts` to 0 and clears `not_before`: a run that lives past its backoff is not
    /// poison. On SQL that is one statement; on DynamoDB the heartbeat is a second conditional
    /// write after the refresh (one extra write per beat while a count is set). Decision: the
    /// reset is made by the heartbeat, which is the proof of life, not by the runner (one more
    /// storage call and a window in which a crash would count a healthy run).
    ///
    /// # Errors
    /// `NotFound` for a missing or foreign execution; `ConcurrentUpdate` if the execution is
    /// owned by a different node (or by none; an exhausted execution has no owner any more),
    /// so a node that lost an execution to another node, or whose execution was failed as
    /// exhausted, finds out on its next heartbeat.
    async fn update_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        node_id: &str,
    ) -> Result<(), WorkflowError>;

    /// Releases the executions `node_id` owns in the caller's scope, for a graceful shutdown,
    /// and returns how many were released.
    ///
    /// Every execution of the caller's tenant and namespace that is RUNNING and owned by
    /// `node_id` loses its owner and its heartbeat is reset to the epoch, so it counts as stale
    /// for any threshold at once: the next [`list_stale_executions`](Self::list_stale_executions)
    /// scan nominates it and another node can take it over with
    /// [`claim_stale_execution`](Self::claim_stale_execution) immediately, instead of waiting
    /// for the heartbeat threshold to pass. Its `resume_attempts` is reset to 0 and its
    /// `not_before` cleared in the same write: a graceful stop is never a failure of the
    /// execution, and the next claimer must not wait out a backoff the departing node earned.
    /// The version is incremented, so a status write the
    /// departing node still has in flight with an `expected_version` fails with
    /// `ConcurrentUpdate`, and the node's own later heartbeats fail the same way (it no longer
    /// owns the execution). Executions in any other status, owned by another node, or in
    /// another scope are untouched. Calling it again releases nothing and returns 0.
    ///
    /// Only RUNNING executions are released: a PENDING execution the node owns keeps its owner
    /// and waits out the stale threshold like after a crash. Call it only AFTER the node's runs
    /// have stopped or been awaited: a run that is still executing a released execution is
    /// told by its next heartbeat (`ConcurrentUpdate`) but can write one more step first (the
    /// zombie window, see [`ExecutionHeartbeat`](crate::ExecutionHeartbeat)).
    ///
    /// The scope is the caller's: a node that served several tenants calls it once per scope.
    /// A backend whose owner lookup is an eventually consistent index (DynamoDB) may miss an
    /// execution written moments ago; such an execution is recovered by the normal stale scan
    /// once its heartbeat is old enough.
    async fn release_ownership(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, WorkflowError>;

    /// Creates a RUNNING step execution of `execution_id` for attempt number `attempt` and
    /// returns its id.
    ///
    /// # Errors
    /// `NotFound` if the execution is missing or belongs to another scope.
    async fn create_step_execution_with_attempt(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        input: Value,
        attempt: u32,
    ) -> Result<String, WorkflowError>;

    /// The step execution `step_exec_id`.
    ///
    /// # Errors
    /// `NotFound` if it is missing or its execution belongs to another scope.
    async fn get_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
    ) -> Result<StepExecution, WorkflowError>;

    /// Completes a step execution with `status` and the optional `output` and `error`.
    ///
    /// A compare-and-set: the write applies only while the step is
    /// still RUNNING. A step that was closed meanwhile (a resume closed a crashed attempt as
    /// CANCELLED, or another writer completed it) is not written again, so a zombie executor
    /// that finishes late cannot overwrite the CANCELLED row or the attempt that superseded it.
    /// Because a closed row is never rewritten, the difference between the backends in how a
    /// close treats the output column (SQL clears it when no output is given, DynamoDB keeps
    /// the old value) cannot be observed: a RUNNING row has no output to clear.
    ///
    /// # Errors
    /// `NotFound` if it is missing or its execution belongs to another scope;
    /// `ConcurrentUpdate` if the step is no longer RUNNING (expected, not a failure: the
    /// caller lost a race and must stop).
    async fn complete_step_execution(
        &self,
        ctx: &RequestContext,
        step_exec_id: &str,
        status: StepStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<(), WorkflowError>;

    /// One page of the step executions of `execution_id`, ordered by step execution id
    /// (`{execution id}:{ULID}`, byte order), IDENTICAL on both backends. The ULIDs of one storage instance
    /// increase with creation, so for steps written by one instance this is creation order. For
    /// steps written by several instances (a takeover by another node) the order follows the
    /// clocks of those nodes, so a caller must not infer the latest attempt from the position of
    /// a row: it uses the attempt number (the resume log does).
    ///
    /// Zombie-writer caveat: a writer that lost its execution (the zombie window described on
    /// [`release_ownership`](Self::release_ownership)) can still create one more step row; its
    /// id carries ITS clock, so the row can sort before rows the new owner has written. The
    /// attempt number, assigned by the executor, is the reliable order.
    /// A caller that needs the whole history (a resume) pages through it (the resume log does,
    /// with a hard cap on the rows).
    ///
    /// All or nothing (an unreadable row is not skipped with a warning): this history is what
    /// a resume replays, and a skipped COMPLETED row would make the resume run that step again
    /// and repeat its side effects. A row that cannot be read fails the whole read; with
    /// paging, the page that holds it fails, so a caller that reads every page and keeps
    /// nothing after a failure (the resume log does) sees the same all-or-nothing result.
    ///
    /// # Errors
    /// `NotFound` if the execution is missing or belongs to another scope; `Storage` naming
    /// the step execution id (never its payload) of a row that cannot be read. Paging contract:
    /// see the [module documentation](self).
    async fn get_step_execution_history(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        page: CursorPageRequest,
    ) -> Result<Page<StepExecution>, WorkflowError>;

    /// Stores a signal for an execution.
    ///
    /// # Errors
    /// `NotFound` if the execution is missing or belongs to another scope.
    async fn send_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        payload: Value,
    ) -> Result<(), WorkflowError>;

    /// A bell rung (`notify_waiters`) by every `send_signal` this instance stores, so a step
    /// waiting for a signal re-checks at once instead of at its next poll. `None` (the default)
    /// for a storage that cannot ring one: the waiter then polls at the short cap. A signal
    /// stored through ANOTHER instance (another node) does not ring this one; the slow poll
    /// still finds it.
    fn signal_bell(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        None
    }

    /// Consumes the oldest signal named `signal_name` of an execution, if there is one. Of
    /// several concurrent consumers exactly one receives a given signal.
    ///
    /// # Errors
    /// `NotFound` if the execution is missing or belongs to another scope.
    async fn check_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
    ) -> Result<Option<Value>, WorkflowError>;

    /// One page of the executions of the caller's scope in any of `statuses`, optionally only
    /// those owned by `node_id` and optionally only those of definition `definition_id` (any
    /// version). An empty `statuses` yields an empty page.
    ///
    /// Node filter (IDENTICAL on both backends): with
    /// `node_id` the page holds only the executions the node CURRENTLY OWNS in a NON-FINAL
    /// status. An execution that reached a final status is not listed for its node any more
    /// (the DynamoDB node index drops it in the same conditional write as the status change, so
    /// `release_ownership` and this listing never read the node's whole history; SQL adds the
    /// same predicate). The execution is still listed without a node filter, and still reports
    /// its `node_id`. A node-filtered listing of final statuses is therefore empty.
    ///
    /// Order, IDENTICAL on both backends and with or without a status list, node or definition
    /// filter: by (creation time, execution id) in byte order, ONE merged order across the
    /// statuses (the conformance scenarios prove it on every backend). Executions that share a second are told apart by their id, which increases
    /// within one storage instance. The creation time never changes, so a row is never returned
    /// twice by one sweep, and a status change between two pages moves the row between the
    /// statuses of the filter but not in the order. A status listed twice counts once.
    ///
    /// The filters run inside the query (SQL `WHERE`; DynamoDB: key condition, or a filter
    /// repeated until the page is full), so every page but the last is full and a `next` token
    /// never accompanies an empty page that a filter caused. A DynamoDB page can still be short
    /// only if a read hit the per-call cap on items examined (see the DynamoDB module
    /// documentation); then `next` is present, as the paging contract says.
    ///
    /// Time. SQL stores the creation time with one-second resolution on SQLite and with the
    /// microsecond transaction start time on PostgreSQL (`now()` is the start of the
    /// transaction, so a long transaction that creates an execution stamps it with the time the
    /// transaction began, which can sort it before executions committed meanwhile; the order
    /// is still total and stable, which is what a keyset needs).
    ///
    /// Labels are attached to the page only. An execution row that cannot be read is skipped
    /// with a warning. Paging contract: see the [module documentation](self).
    async fn list_executions_by_status(
        &self,
        ctx: &RequestContext,
        statuses: Vec<ExecutionStatus>,
        node_id: Option<&str>,
        definition_id: Option<&str>,
        page: CursorPageRequest,
    ) -> Result<Page<WorkflowExecution>, WorkflowError>;

    /// One page of the stale PENDING/RUNNING executions, longest silent first: those of every
    /// tenant, or of the `(tenant_id, namespace)` scope in `only_scope`. An execution is stale
    /// when its last heartbeat (or, without one, its last update) is older than
    /// `stale_threshold_seconds`; other statuses are never stale and are ignored.
    ///
    /// Recovery after a node dies must find the executions of every tenant it owned, so this is
    /// the one scan that is not tenant-scoped: it requires the [`RecoveryScope`] proof. Each
    /// execution is returned with a context for its own tenant and namespace, which the
    /// follow-up calls (`claim_stale_execution`, ...) must use.
    ///
    /// A BACKED-OFF execution (`not_before` set and not yet reached, by the storage's clock, the
    /// same clock as the staleness test) is not returned: the filter runs in the query, so a
    /// pile of poison executions does not take page space from healthy ones. The signature has
    /// no clock argument on purpose (a caller's clock would disagree with the one the claim
    /// uses). `not_before` is only a filter, never part of the sort key or the token, so paging
    /// is unchanged: a row that becomes backed off between two pages is simply not returned by
    /// the second.
    ///
    /// Order: (last seen in whole seconds, tenant, namespace, execution id), where last seen is
    /// the heartbeat or, without one, the last update. SQL sorts by exactly that. DynamoDB
    /// merges the entries of the 8 recovery shards of each status by the same four values (the
    /// shard query yields (heartbeat, table key `{tenant}#{namespace}#{execution id}`)). The
    /// merge re-orders equal heartbeats ACROSS shards by the decoded fields; INSIDE one shard
    /// entries with equal heartbeats come back in DynamoDB's own order for equal index keys
    /// (the order of their table keys is expected but unproven), and the table key compares
    /// bytewise while the SQL order compares tenant, namespace and id in turn, so a tenant or
    /// namespace with a character below `#` can order equal heartbeats differently than SQL.
    /// The rows of a page are returned in the merged order even if the confirming read of a row
    /// finds a newer heartbeat (still stale).
    ///
    /// Tokens. SQL: the position of the last row. DynamoDB: one `LastEvaluatedKey` per shard
    /// query, i.e. keys DynamoDB itself returned. Rejected: a single
    /// merged position, which would depend on a seek to a non-existent key and on the order of
    /// index entries with equal keys. A token of a cross-tenant scan names the tenant
    /// and namespace of the last row; a scan limited by `only_scope` rejects a token of another
    /// scope.
    ///
    /// Caveats, accepted for the claim loop (the runner restarts every scan): a heartbeat or a
    /// claim between two pages changes a row's last-seen value, so the row can move (it can be
    /// seen again later in the sweep, or missed by it; it is not stale any more after a
    /// heartbeat, and a claimed row is not returned) — the stale order is the one order that is
    /// not over an immutable key. A DynamoDB page may hold fewer than `limit` items while
    /// `next` is present (the confirmation read drops candidates that are no longer stale, and
    /// a shard read stops at the per-call cap). Paging contract: see the
    /// [module documentation](self).
    async fn list_stale_executions(
        &self,
        scope: &RecoveryScope,
        only_scope: Option<(&str, &str)>,
        stale_threshold_seconds: u64,
        statuses: Vec<ExecutionStatus>,
        page: CursorPageRequest,
    ) -> Result<Page<(RequestContext, WorkflowExecution)>, WorkflowError>;

    /// Atomically takes over an execution whose owner stopped heartbeating, or fails it as
    /// exhausted (see [`ClaimDecision`]), and returns the number of takeovers counted on the
    /// execution afterwards.
    ///
    /// The write applies only while ALL of these hold, in one conditional write, so of several
    /// recovering nodes exactly one wins and a live owner is never displaced: the execution is
    /// RUNNING or PENDING; its last heartbeat (or last update) is older than
    /// `stale_threshold_seconds`; it is not backed off (`not_before` unset or reached, by the
    /// storage's clock, the same clock as the staleness); its stored `resume_attempts` equals
    /// the decision's `expected_attempts` (a caller that read an old count loses).
    ///
    /// *Resume.* The takeover sets the owner to `new_node_id`, refreshes the heartbeat,
    /// increments `resume_attempts` and sets `not_before` to now plus `retry_delay_secs`.
    /// The claimer counts, so a crash, a panic, an error return or a kill of the resuming node
    /// all count alike. A heartbeat that arrives after `not_before` (the run outlived its
    /// backoff) resets the count, and so does `release_ownership`. Decision: a stored counter
    /// incremented by the claim, not a per-process map (lost on restart, not shared between
    /// nodes) and not a counter without an owner (cannot tell a late heartbeat from a lost
    /// one).
    ///
    /// *Exhausted.* The execution becomes FAILED with `error` = `reason`, its completion time
    /// set and its version incremented; it is final from then on and is never listed nor
    /// claimed again. Exactly one node wins this write too. The write also CLEARS the owner
    /// (`node_id` NULL on SQL, attribute removed on DynamoDB), so the node that last ran the
    /// execution fails its next heartbeat with `ConcurrentUpdate` and stops; the failure
    /// reason already says why. Decision: clear the owner, because a final execution with an
    /// owner is still heartbeatable by a zombie. Rejected: keep the owner as "who ran it" (the
    /// heartbeat condition would still match and keep a failed run alive).
    ///
    /// `ctx` is the scope [`list_stale_executions`](Self::list_stale_executions) returned for
    /// the execution.
    ///
    /// # Errors
    /// `NotFound` for a missing or foreign execution; `ConcurrentUpdate` if it is no longer
    /// stale, no longer in flight, backed off, or its attempt count is not the expected one;
    /// `InvalidDefinition` for a node id, retry delay or reason the storage cannot hold (see
    /// [`ClaimDecision`]).
    async fn claim_stale_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        new_node_id: &str,
        stale_threshold_seconds: u64,
        decision: ClaimDecision<'_>,
    ) -> Result<u32, WorkflowError>;

    /// Creates an execution without an owner; see
    /// [`create_execution_with_node`](Self::create_execution_with_node).
    async fn create_execution(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
    ) -> Result<String, WorkflowError> {
        self.create_execution_with_node(ctx, definition_id, definition_version, input, labels, None)
            .await
    }

    /// Updates the status without a version check; see
    /// [`update_execution_status_with_version`](Self::update_execution_status_with_version).
    async fn update_execution_status(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        status: ExecutionStatus,
    ) -> Result<(), WorkflowError> {
        self.update_execution_status_with_version(ctx, execution_id, status, None)
            .await
    }

    /// Records the output without a version check; see
    /// [`update_execution_output_with_version`](Self::update_execution_output_with_version).
    async fn update_execution_output(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        output: Value,
    ) -> Result<(), WorkflowError> {
        self.update_execution_output_with_version(ctx, execution_id, output, None)
            .await
    }

    /// Creates the first attempt of a step execution; see
    /// [`create_step_execution_with_attempt`](Self::create_step_execution_with_attempt).
    async fn create_step_execution(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_id: &str,
        input: Value,
    ) -> Result<String, WorkflowError> {
        self.create_step_execution_with_attempt(ctx, execution_id, step_id, input, 1)
            .await
    }
}
