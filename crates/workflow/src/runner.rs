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

//! The node-level workflow runner
//!
//! A [`WorkflowRunner`] owns the workflow executions ONE NODE runs: it creates them owned by
//! the node and runs them detached, keeps their heartbeat fresh (the executor does the beating,
//! the runner never beats separately), takes over the executions of nodes that stopped
//! heartbeating (the supervisor, see `supervisor.rs`), cancels them, and on shutdown aborts
//! them, waits for every task and releases the node's ownership so that peers take the
//! executions over at once instead of after the stale threshold.
//!
//! The runner is node-agnostic logic: it takes the storage (`Arc<dyn WorkflowStorage>`), the step
//! dispatcher, the node id, a [`Clock`] and a [`RunnerConfig`], and knows nothing about `Node`.
//! The node holds one
//! instance in a field next to its other stoppable background tasks (no `ServiceLocator`
//! member), calls [`WorkflowRunner::close`] in the prepare step of the shutdown and
//! [`WorkflowRunner::stop_and_release`] as the first step of the applications stage, inside the
//! grace budget. `WorkflowControlActor` and `WorkflowServiceImpl::StartExecution` delegate to
//! [`WorkflowRunner::start`]. There is ONE start path: the executor's `create_new` + `run_new`.
//!
//! ## Design decisions
//! - **Stop policy.** Abort the live runs at once, JOIN every run task, and only THEN call
//!   `release_ownership` once per distinct `(tenant, namespace)` scope of the runs that were live
//!   at stop time. Releasing before every task has ended would let a still-running task write
//!   one more step after a peer took the execution over (the zombie window of
//!   [`ExecutionHeartbeat`]). `RunnerConfig::drain` > 0 lets the runs
//!   finish first, bounded. If the deadline passes mid-release the remaining scopes stay owned
//!   and peers take them after the stale threshold, exactly like after a crash: they are logged
//!   and reported in [`RunnerStopReport`] and the node counts a stage timeout.
//!   Rejected: releasing from each run's own task (not ordered after the other tasks), and
//!   dropping the tasks without joining (no ordering guarantee at all).
//! - **One task per run: the branches of a parallel or map step run INSIDE the run's own future**
//!   (a `FuturesUnordered`, see `WorkflowExecutor::run_tasks`). Aborting the run therefore
//!   drops every branch synchronously, and the join of the run task proves that no branch can
//!   still write for the execution, which is what "never release while something can write"
//!   needs. Rejected: branches as spawned tasks (`JoinSet`): they are aborted by the drop but
//!   end later and independently, so the join of the run task would prove nothing about them.
//!   Trade-off: the branches of one run share the run's task, so CPU-bound steps of the same run
//!   do not run in parallel on several threads (steps are I/O-bound by design; a step that burns
//!   a core belongs in its own actor or process), and a branch that blocks stalls the whole run.
//! - **The heartbeat is a task of its own, owned by the run.** A blocking branch therefore does
//!   not stop the beats (a peer would claim a live run). The run aborts and awaits the task when
//!   it ends; when the run is aborted, the run's lease (`RunLease`) keeps the live-map entry
//!   until the heartbeat task has really ended, so the join of a stop covers it and nothing
//!   writes for the execution after the release. The heartbeat only writes the heartbeat. A
//!   claim the heartbeat finds lost stops the run (`ConcurrentUpdate`, outcome `ownership_lost`).
//!   Rejected: polling the heartbeat in the run's future (starved by a blocking branch).
//! - **Live runs are a map keyed by `(tenant, namespace, execution id)`.** The scope is part of
//!   the key, so tenant A cannot cancel tenant B's run even by guessing its id, in addition to
//!   the storage's own scope check. A run removes itself in the `Drop` of a guard that lives in
//!   its task, so aborting the task also removes it and records the outcome. The entry stays in
//!   the map until the task has REALLY ended (also while `cancel` waits for it), so
//!   `wait_until_idle`, the drain and a concurrent `stop_and_release` see every run that can
//!   still write.
//! - **Two concurrency budgets.** `max_concurrent_runs` bounds the executions started here,
//!   `max_concurrent_resumes` those taken over from dead nodes, so recovery cannot starve new
//!   starts nor the other way round. A start at capacity is refused with
//!   [`RunnerError::AtCapacity`] before anything is written (backpressure the caller can see);
//!   rejected: queueing the start (an unbounded wait behind a call that must return at once).
//! - **A start after `close()` is refused with [`RunnerError::ShuttingDown`]**, which crosses a
//!   `WorkflowError` boundary as `WorkflowError::ShuttingDown` (`WORKFLOW_ERROR_SHUTTING_DOWN`,
//!   gRPC `UNAVAILABLE`); `AtCapacity` likewise (`WORKFLOW_ERROR_AT_CAPACITY`,
//!   `RESOURCE_EXHAUSTED`). Rejected: folding both into `Execution`, which gave a caller no way
//!   to tell a retryable refusal from a failed run.
//! - **The outcome of a finished run costs one read of its execution** (to tell COMPLETED from
//!   FAILED, because the executor returns `Ok` when the walk ended, whatever the final status).
//! - **Cancel aborts and joins first, then writes CANCELLED** (a compare-and-set, so a run that
//!   finished meanwhile keeps its final status). An execution that runs on ANOTHER node is only
//!   marked CANCELLED; that node's run stops at its next version-checked write or heartbeat.
//!   If the caller drops the `cancel` future after the abort and before the write, the run is
//!   stopped but the execution stays RUNNING with a dying heartbeat: the supervisor (this node or
//!   a peer) may resume it after the stale threshold. Cancel is not atomic across the abort and
//!   the write; a caller that needs it must not drop the future (the gRPC handler awaits it).
//! - **`resume` goes through the runner too** (`WorkflowControlActor`'s `resume`): it claims the
//!   execution if another owner's heartbeat is stale, then runs it under the same heartbeat,
//!   capacity and join rules as a takeover by the supervisor, detached.
//! - **`scan_once` is public but needs the `RecoveryScope` proof** (call-site proof like the
//!   storage API, so no request path can reach the cross-tenant scan by accident); the
//!   supervisor builds its own. It returns at once, claiming nothing, once the runner is closed.
//! - **Metrics are reported through [`RunnerMetrics`]** with bounded tenant/namespace labels.
//!   `run_started` is called while the runner's state mutex is held (the entry and the metric
//!   are inserted atomically); a sink must be cheap and must NOT call back into the runner.
//!
//! ## Known limits
//! - **Poison executions are bounded by the execution row.** Every claim increments the
//!   execution's `resume_attempts` and backs it off (`not_before`); an execution claimed
//!   `max_resume_attempts` times is failed with a reason instead of resumed again (design in
//!   `supervisor.rs`). The count survives a restart and is shared by all nodes. A claim that is
//!   won but whose resume never starts because the runner closed still counts (accepted: it is
//!   indistinguishable from a crash). A run that panics is counted like any other failed
//!   resume: by the claim that started it.
//! - **A blocking branch stalls its run, not its heartbeat.** Beats run on another task of the
//!   runtime; they stop only if every worker thread is blocked (see [`crate::heartbeat`]).
//! - **Step width.** A parallel or map step may have at most
//!   [`MAX_STEP_WIDTH`](crate::MAX_STEP_WIDTH) branches or items, and a map runs
//!   [`DEFAULT_MAP_CONCURRENCY`](crate::DEFAULT_MAP_CONCURRENCY) items at once unless it sets
//!   `max_concurrency` (both enforced by the definition validation at save and at start).
//! - **A run that panics** (a step, or a branch: branches run in the run's future) is reported
//!   as `failed` by its guard and leaves its execution RUNNING with a stopped heartbeat: a crash,
//!   recovered by the scan.
//! - **No per-tenant quota.** `max_concurrent_runs` is node-wide: one tenant can use all of it.
//!   A per-tenant run quota is a HARD PREREQUISITE of mounting `WorkflowService` on the public
//!   API (tracked in PROJECT_TRACKER.md); until then only trusted in-process callers start runs.
//! - **An orphan PENDING row.** `start` creates the execution (PENDING, owned by this node) and
//!   then spawns the run. If the caller drops the `start` future in between (a client
//!   disconnect), the row stays PENDING with this node's heartbeat and, once the heartbeat is
//!   stale, a peer or this node's scan runs it: a start the caller never saw the id of. The
//!   alternative (a write-ahead record plus a cleanup) is a storage change and not built.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use plexspaces_actor::{BoundedScopes, RequestContext, RequestContextExt, ScopeLabels};
use plexspaces_common::Clock;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{timeout_at, Instant};

use crate::dispatch::StepDispatcher;
use crate::executor::{FanOutLimits, NewExecution, WorkflowExecutor};
use crate::heartbeat::ExecutionHeartbeat;
use crate::storage::WorkflowStorage;
use crate::types::{ExecutionStatus, WorkflowError, WorkflowExecution, WorkflowExecutionExt};

mod config;
mod metrics;
mod supervisor;
#[cfg(test)]
mod tests;

pub use config::RunnerConfig;
pub use metrics::{ClaimResult, RunOutcome, RunnerMetrics, ScanResult};
use supervisor::Claimed;
pub use supervisor::ScanSummary;

/// Why the runner did not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    /// [`WorkflowRunner::close`] or `stop_and_release` was called: no execution starts any more.
    #[error("The workflow runner is shutting down and starts no new executions")]
    ShuttingDown,

    /// The node already runs as many started executions as `max_concurrent_runs` allows.
    #[error("The workflow runner already runs its limit of {limit} executions")]
    AtCapacity {
        /// The configured `max_concurrent_runs`.
        limit: usize,
    },

    /// The storage or the executor refused (not found, permission denied, invalid definition...).
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
}

impl RunnerError {
    /// This error as a [`WorkflowError`], for callers whose signature has no room for the
    /// runner's own kinds (`WorkflowControlActor`, the gRPC service): `ShuttingDown` and
    /// `AtCapacity` keep their own codes so the caller can tell retryable refusals apart.
    pub fn into_workflow_error(self) -> WorkflowError {
        match self {
            RunnerError::Workflow(error) => error,
            RunnerError::ShuttingDown => WorkflowError::ShuttingDown,
            RunnerError::AtCapacity { limit } => {
                WorkflowError::AtCapacity(format!("the runner already runs its limit of {limit}"))
            }
        }
    }
}

/// What [`WorkflowRunner::status`] reports.
#[derive(Debug, Clone)]
pub struct RunnerStatus {
    /// The execution as stored.
    pub execution: WorkflowExecution,
    /// Whether THIS node is running it right now. `false` for an execution that runs on another
    /// node, that ended, or that waits for recovery.
    pub running_here: bool,
}

/// What stopping the runner did; see [`WorkflowRunner::stop_and_release`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RunnerStopReport {
    /// Runs that were live when the runner stopped (aborted, or already finishing).
    pub runs_stopped: usize,
    /// Whether every run task had ended before the deadline. If not, nothing was released.
    pub all_joined: bool,
    /// Executions released across all scopes.
    pub released: u64,
    /// Scopes `release_ownership` succeeded for.
    pub scopes_released: usize,
    /// `(tenant, namespace)` scopes NOT released (deadline, or a storage error): their executions
    /// stay owned and peers take them after the stale threshold, as after a crash.
    pub unreleased_scopes: Vec<(String, String)>,
}

impl RunnerStopReport {
    /// Whether everything was joined and released.
    pub fn is_complete(&self) -> bool {
        self.all_joined && self.unreleased_scopes.is_empty()
    }
}

/// Health of the runner's background work, for a readiness check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerHealth {
    /// Runs live right now.
    pub live_runs: usize,
    /// Whether the supervisor task exists and has not ended.
    pub supervisor_running: bool,
    /// Consecutive stale scans that failed (0 after a successful one).
    pub consecutive_scan_failures: u32,
    /// Time since the last successful scan; `None` if none succeeded yet.
    pub since_last_successful_scan: Option<Duration>,
}

/// Identity of a live run: the scope is part of the key (tenant isolation).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct RunKey {
    tenant: String,
    namespace: String,
    execution_id: String,
}

impl RunKey {
    pub(crate) fn of(ctx: &RequestContext, execution_id: &str) -> Self {
        Self {
            tenant: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            execution_id: execution_id.to_string(),
        }
    }

    fn scope(&self) -> (String, String) {
        (self.tenant.clone(), self.namespace.clone())
    }
}

/// A run the runner has spawned.
struct LiveRun {
    serial: u64,
    ctx: RequestContext,
    /// Taken by whoever aborts the run and waits for its task (`cancel`, the stop); the ENTRY
    /// stays in the map until the guard of the task removes it.
    handle: Option<JoinHandle<()>>,
    /// Why the runner stopped the run (set before the abort), for the outcome metric.
    reason: Arc<OnceLock<RunOutcome>>,
}

#[derive(Default)]
struct State {
    closed: bool,
    next_serial: u64,
    live: HashMap<RunKey, LiveRun>,
}

/// Shared state of a runner; tasks hold it through an `Arc`.
pub(crate) struct Inner {
    pub(crate) storage: Arc<dyn WorkflowStorage>,
    /// Runs the executions over the same `storage` and the runner's step dispatcher.
    executor: WorkflowExecutor,
    pub(crate) node_id: String,
    pub(crate) config: RunnerConfig,
    pub(crate) metrics: Arc<dyn RunnerMetrics>,
    pub(crate) scopes: BoundedScopes<ScopeLabels>,
    pub(crate) runs: Arc<Semaphore>,
    pub(crate) resumes: Arc<Semaphore>,
    heartbeat: ExecutionHeartbeat,
    state: Mutex<State>,
    /// Woken whenever a run leaves the map (the drain, `wait_until_idle` and `cancel` wait on it).
    run_ended: tokio::sync::Notify,
    pub(crate) supervision: supervisor::Supervision,
}

/// Keeps the live-map entry of a run until everything that can write for the run has ended.
/// It is held by the guard in the run's task and by the heartbeat task of the run (through
/// [`ExecutionHeartbeat::holding`]), and removes the entry when the last holder is gone. A run
/// that was aborted therefore stays in the map, and the runner's join keeps waiting, until its
/// heartbeat task has really ended. Rejected: a join handle for the heartbeat task handed to
/// the runner (an aborted run has no code left that could hand it over).
struct RunLease {
    inner: Arc<Inner>,
    key: RunKey,
    serial: u64,
}

impl Drop for RunLease {
    fn drop(&mut self) {
        self.inner.forget(&self.key, self.serial);
    }
}

/// The guard of one run: lives in the run's task, so it is dropped when the task ends, is
/// aborted or panics. It records the outcome of the run; the entry in the live map is removed
/// by its [`RunLease`] once the heartbeat task is gone too.
struct RunGuard {
    inner: Arc<Inner>,
    scope: Arc<ScopeLabels>,
    reason: Arc<OnceLock<RunOutcome>>,
    finished: Option<RunOutcome>,
    _permit: OwnedSemaphorePermit,
    _lease: Arc<RunLease>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        // Decision: a panic is `failed` (not `aborted`: nobody stopped the run). A panicking
        // resume needs no record here: the claim that started it was counted in the row.
        let panicked = std::thread::panicking();
        let outcome = self
            .finished
            .or_else(|| panicked.then_some(RunOutcome::Failed))
            .or_else(|| self.reason.get().copied())
            .unwrap_or(RunOutcome::Aborted);
        self.inner.metrics.run_finished(&self.scope, outcome);
    }
}

/// Runs and supervises the workflow executions of one node.
///
/// # Examples
/// ```
/// use std::sync::Arc;
/// use plexspaces_workflow::simulated::SimulatedStepDispatcher;
/// use plexspaces_workflow::{RunnerConfig, SqlWorkflowStorage, SystemClock, WorkflowRunner, WorkflowStorage};
///
/// # async fn demo() -> Result<(), plexspaces_workflow::WorkflowError> {
/// let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
/// let dispatcher = Arc::new(SimulatedStepDispatcher);
/// let runner = WorkflowRunner::new(storage, dispatcher, "node-1", Arc::new(SystemClock), RunnerConfig::default())?;
/// runner.spawn_supervisor();
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct WorkflowRunner {
    pub(crate) inner: Arc<Inner>,
}

impl WorkflowRunner {
    /// A runner without metrics; see [`Self::with_metrics`].
    ///
    /// # Errors
    /// The configuration is refused by [`RunnerConfig::validate`].
    pub fn new(
        storage: Arc<dyn WorkflowStorage>,
        dispatcher: Arc<dyn StepDispatcher>,
        node_id: impl Into<String>,
        clock: Arc<dyn Clock>,
        config: RunnerConfig,
    ) -> Result<Self, WorkflowError> {
        Self::with_metrics(
            storage,
            dispatcher,
            node_id,
            clock,
            config,
            Arc::new(metrics::NoMetrics),
        )
    }

    /// A runner that reports its events to `metrics`.
    ///
    /// # Errors
    /// The configuration is refused by [`RunnerConfig::validate`] (checked here, at startup, not
    /// when the first execution runs).
    pub fn with_metrics(
        storage: Arc<dyn WorkflowStorage>,
        dispatcher: Arc<dyn StepDispatcher>,
        node_id: impl Into<String>,
        clock: Arc<dyn Clock>,
        config: RunnerConfig,
        metrics: Arc<dyn RunnerMetrics>,
    ) -> Result<Self, WorkflowError> {
        config.validate()?;
        let node_id = node_id.into();
        let heartbeat = ExecutionHeartbeat::new(node_id.clone(), clock)
            .with_interval(config.heartbeat_interval);
        let inner = Inner {
            executor: WorkflowExecutor::new(storage.clone(), dispatcher).with_fan_out_limits(
                FanOutLimits {
                    max_map_concurrency: config.max_map_concurrency,
                    max_map_items: config.max_map_items,
                    max_parallel_branches: config.max_parallel_branches,
                },
            ),
            storage,
            node_id,
            runs: Arc::new(Semaphore::new(config.max_concurrent_runs)),
            resumes: Arc::new(Semaphore::new(config.max_concurrent_resumes)),
            config,
            metrics,
            scopes: BoundedScopes::new(ScopeLabels::new),
            heartbeat,
            state: Mutex::new(State::default()),
            run_ended: tokio::sync::Notify::new(),
            supervision: supervisor::Supervision::default(),
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// The storage the runner works on (shared with the services of the node).
    pub fn storage(&self) -> &Arc<dyn WorkflowStorage> {
        &self.inner.storage
    }

    /// The id of the node the runner runs executions for.
    pub fn node_id(&self) -> &str {
        &self.inner.node_id
    }

    /// Creates an execution of `definition_id:definition_version` OWNED by this node, runs it
    /// detached and returns its id at once; the execution is RUNNING (or already finished) when
    /// the caller sees the id. Read its progress with [`Self::status`].
    ///
    /// # Errors
    /// `ShuttingDown` after [`Self::close`]; `AtCapacity` at `max_concurrent_runs` (nothing is
    /// written); `Workflow(..)` if the definition cannot be read or is invalid, or the execution
    /// cannot be created (`NotFound`, `InvalidDefinition`, `PermissionDenied`, `Storage`).
    pub async fn start(
        &self,
        ctx: &RequestContext,
        definition_id: &str,
        definition_version: &str,
        input: Value,
        labels: HashMap<String, String>,
    ) -> Result<String, RunnerError> {
        self.inner.refuse_when_closed()?;
        let permit =
            self.inner
                .runs
                .clone()
                .try_acquire_owned()
                .map_err(|_| RunnerError::AtCapacity {
                    limit: self.inner.config.max_concurrent_runs,
                })?;
        let created = self
            .inner
            .executor
            .create_new(
                ctx,
                (definition_id, definition_version),
                input,
                labels,
                Some(&self.inner.node_id),
            )
            .await?;
        let execution_id = created.execution_id.clone();
        self.inner.scopes.admit(ctx.tenant_id(), ctx.namespace());
        match self.inner.spawn_new(ctx, created, permit) {
            Ok(()) => Ok(execution_id),
            Err(error) => {
                self.inner.cancel_unstarted(ctx, &execution_id).await;
                Err(error)
            }
        }
    }

    /// Resumes `execution_id` on this node, detached, under the runner's heartbeat, capacity
    /// (`max_concurrent_resumes`) and join rules: the run is in the live map, so `cancel`,
    /// `wait_until_idle` and the stop see it. An execution owned by another node is claimed
    /// first, which works only once that owner's heartbeat is stale and the execution is not
    /// backed off (the supervisor's rule, and the claim is counted like the supervisor's); one
    /// this node owns is resumed without a claim.
    ///
    /// Known limit: a manual resume of an execution this node already owns makes no claim, so it
    /// is not counted against `max_resume_attempts` (a caller that resumes a poison execution of
    /// its own node in a loop is not stopped by the counter). The unattended path, the
    /// supervisor's scan, always claims and is bounded.
    ///
    /// # Errors
    /// `ShuttingDown`; `AtCapacity` at `max_concurrent_resumes`; `Workflow(ConcurrentUpdate)` if
    /// this node already runs it or the claim is lost (the owner is alive, or the execution is
    /// backed off); `Workflow(Execution)` if the execution had been taken over
    /// `max_resume_attempts` times: it is failed instead of resumed; `NotFound`,
    /// `PermissionDenied`, `Storage`.
    pub async fn resume(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<(), RunnerError> {
        self.inner.refuse_when_closed()?;
        let permit = self
            .inner
            .resumes
            .clone()
            .try_acquire_owned()
            .map_err(|_| RunnerError::AtCapacity {
                limit: self.inner.config.max_concurrent_resumes,
            })?;
        if self.inner.is_live(&RunKey::of(ctx, execution_id)) {
            return Err(already_running(execution_id).into());
        }
        let execution = self.inner.storage.get_execution(ctx, execution_id).await?;
        // Admitted before the claim: the exhaustion metric labels the scope, and an unadmitted
        // scope is reported as `other`
        self.inner.scopes.admit(ctx.tenant_id(), ctx.namespace());
        if execution.node_id != self.inner.node_id
            && self.inner.claim(ctx, &execution).await? == Claimed::Exhausted
        {
            self.inner.note_exhausted(ctx, execution_id);
            return Err(WorkflowError::Execution(format!(
                "Execution {execution_id} was taken over too often and is now failed"
            ))
            .into());
        }
        let spawned = self.inner.spawn_resume(ctx, execution_id, permit);
        if let Err(RunnerError::ShuttingDown) = &spawned {
            tracing::warn!(execution_id = %execution_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), "The runner closed after a resume claimed the execution; it becomes stale and a peer resumes it after its backoff");
        }
        spawned
    }

    /// Stops the run of `execution_id` if this node runs it (abort, then wait until the task has
    /// ended and left the live map) and THEN marks the execution CANCELLED. The write is a
    /// compare-and-set: a finished execution is refused. An execution that runs on another node
    /// is only marked CANCELLED; that node stops at its next version-checked write or heartbeat.
    ///
    /// The abort comes BEFORE the validation of the write (an unknown or final execution is
    /// refused only after the run is stopped). If the caller drops this future after the abort,
    /// the run is stopped but the execution stays RUNNING: its heartbeat stops and the
    /// supervisor may resume it after the stale threshold.
    ///
    /// # Errors
    /// `NotFound` for a missing execution or one of another tenant or namespace (that tenant's
    /// run, if it is live here, is not touched: the live map is keyed by scope);
    /// `ConcurrentUpdate` if the execution is already final; `PermissionDenied`, `Storage`.
    pub async fn cancel(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<(), WorkflowError> {
        let key = RunKey::of(ctx, execution_id);
        if let Some((serial, handle)) = self.inner.abort_run(&key, RunOutcome::Cancelled) {
            if let Some(handle) = handle {
                let _ = handle.await;
            }
            // Another canceller or the stop may own the handle: wait for the entry itself
            self.inner.wait_until_gone(&key, serial).await;
        }
        self.inner
            .storage
            .update_execution_status(ctx, execution_id, ExecutionStatus::ExecutionStatusCancelled)
            .await
    }

    /// The stored execution and whether this node runs it right now.
    ///
    /// # Errors
    /// `NotFound` for a missing execution or one of another scope; `PermissionDenied`, `Storage`.
    pub async fn status(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
    ) -> Result<RunnerStatus, WorkflowError> {
        let execution = self.inner.storage.get_execution(ctx, execution_id).await?;
        let running_here = self.inner.is_live(&RunKey::of(ctx, execution_id));
        Ok(RunnerStatus {
            execution,
            running_here,
        })
    }

    /// Runs live right now.
    pub fn live_runs(&self) -> usize {
        self.inner.lock().live.len()
    }

    /// Resolves when no run is live: every execution started or resumed on this node has ended.
    /// For a process that starts executions and wants to exit when they are done, and for the
    /// drain of [`Self::stop_and_release`]. A run started while this waits is waited for too.
    pub async fn wait_until_idle(&self) {
        self.inner.wait_until_idle().await;
    }

    /// The state of the background work, for a readiness check.
    pub fn health(&self) -> RunnerHealth {
        self.inner.health()
    }

    /// Refuses new starts and stops the supervisor (waits until it ended). Runs already live
    /// continue until [`Self::stop_and_release`]. Idempotent. The node calls it in the prepare
    /// step of its shutdown, next to the other background tasks.
    pub async fn close(&self) {
        self.inner.lock().closed = true;
        self.stop_supervisor().await;
    }

    /// Stops everything the runner runs and gives the executions back, in this order: close,
    /// optionally drain (`RunnerConfig::drain`, never past `deadline`), abort every live run,
    /// JOIN every run task, THEN `release_ownership` once per distinct scope of the runs that
    /// were live. Nothing is released before every task has ended; if joining does not finish
    /// before `deadline`, nothing is released at all. A scope not released before the deadline
    /// (or whose release failed) stays owned: peers take it after the stale threshold, as after a
    /// crash; it is logged and listed in the report.
    pub async fn stop_and_release(&self, deadline: Instant) -> RunnerStopReport {
        self.close().await;
        self.drain(deadline).await;
        let stopping = self.inner.abort_all_runs();
        let mut report = RunnerStopReport {
            runs_stopped: stopping.runs,
            all_joined: true,
            ..RunnerStopReport::default()
        };
        let scopes = stopping.scopes;
        report.all_joined = self.join_stopped(stopping.handles, deadline).await;
        if !report.all_joined {
            tracing::warn!(
                node_id = %self.inner.node_id,
                "Workflow runs did not end before the shutdown deadline; ownership is NOT released"
            );
            report.unreleased_scopes = scopes.into_keys().collect();
            return report;
        }
        self.release_scopes(scopes, deadline, &mut report).await;
        report
    }

    /// Waits for the tasks of the aborted runs and then until the map is empty (which also covers
    /// a run whose handle a concurrent `cancel` holds); false if `deadline` passed first.
    async fn join_stopped(&self, handles: Vec<JoinHandle<()>>, deadline: Instant) -> bool {
        let joined = async {
            for handle in handles {
                let _ = handle.await;
            }
            self.inner.wait_until_idle().await;
        };
        timeout_at(deadline, joined).await.is_ok()
    }

    /// Waits until no run is live or `RunnerConfig::drain` / `deadline` passes.
    async fn drain(&self, deadline: Instant) {
        if self.inner.config.drain.is_zero() {
            return;
        }
        let limit = (Instant::now() + self.inner.config.drain).min(deadline);
        let _ = timeout_at(limit, self.inner.wait_until_idle()).await;
    }

    /// Releases each scope in order until the deadline; records the rest as unreleased.
    async fn release_scopes(
        &self,
        scopes: BTreeMap<(String, String), RequestContext>,
        deadline: Instant,
        report: &mut RunnerStopReport,
    ) {
        let mut remaining = scopes.into_iter();
        while let Some((scope, ctx)) = remaining.next() {
            let release = self
                .inner
                .storage
                .release_ownership(&ctx, &self.inner.node_id);
            match timeout_at(deadline, release).await {
                Ok(Ok(count)) => {
                    report.released += count;
                    report.scopes_released += 1;
                }
                Ok(Err(error)) => {
                    tracing::warn!(tenant_id = %scope.0, namespace = %scope.1, %error, "Releasing the workflow executions of a scope failed; peers take them after the stale threshold");
                    report.unreleased_scopes.push(scope);
                }
                Err(_) => {
                    let rest: Vec<_> = std::iter::once(scope)
                        .chain(remaining.by_ref().map(|(rest, _)| rest))
                        .collect();
                    for (tenant, namespace) in &rest {
                        tracing::warn!(tenant_id = %tenant, namespace = %namespace, "The shutdown deadline passed before the workflow executions of a scope were released; peers take them after the stale threshold");
                    }
                    report.unreleased_scopes.extend(rest);
                }
            }
        }
    }
}

/// What aborting every live run left to wait for.
struct Stopping {
    /// Entries in the map at the moment of the abort (also runs a `cancel` is already stopping).
    runs: usize,
    /// One context per distinct scope among them, in scope order.
    scopes: BTreeMap<(String, String), RequestContext>,
    /// The task handles nobody else had taken.
    handles: Vec<JoinHandle<()>>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn is_live(&self, key: &RunKey) -> bool {
        self.lock().live.contains_key(key)
    }

    fn refuse_when_closed(&self) -> Result<(), RunnerError> {
        if self.lock().closed {
            Err(RunnerError::ShuttingDown)
        } else {
            Ok(())
        }
    }

    /// Aborts the run of `key` and records why; returns its serial and the task handle if nobody
    /// took it yet. The ENTRY stays in the map: only the guard of the ended task removes it.
    fn abort_run(&self, key: &RunKey, why: RunOutcome) -> Option<(u64, Option<JoinHandle<()>>)> {
        let mut state = self.lock();
        let run = state.live.get_mut(key)?;
        let _ = run.reason.set(why);
        if let Some(handle) = &run.handle {
            handle.abort();
        }
        Some((run.serial, run.handle.take()))
    }

    /// Aborts every run (for the stop). The entries stay until the tasks ended; the caller waits.
    fn abort_all_runs(&self) -> Stopping {
        let mut state = self.lock();
        let mut stopping = Stopping {
            runs: state.live.len(),
            scopes: BTreeMap::new(),
            handles: Vec::new(),
        };
        for (key, run) in state.live.iter_mut() {
            let _ = run.reason.set(RunOutcome::Aborted);
            if let Some(handle) = &run.handle {
                handle.abort();
            }
            stopping.handles.extend(run.handle.take());
            stopping
                .scopes
                .entry(key.scope())
                .or_insert_with(|| run.ctx.clone());
        }
        stopping
    }

    /// Called by the guard of a run: removes its entry unless a newer run took the key, then
    /// wakes everybody waiting for a run to end.
    fn forget(&self, key: &RunKey, serial: u64) {
        let mut state = self.lock();
        if state.live.get(key).is_some_and(|run| run.serial == serial) {
            state.live.remove(key);
        }
        drop(state);
        self.run_ended.notify_waiters();
    }

    /// Resolves when no run is live. Registers for the wake-up BEFORE it looks, so a run that
    /// ends in between is not missed.
    async fn wait_until_idle(&self) {
        loop {
            let notified = self.run_ended.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock().live.is_empty() {
                return;
            }
            notified.await;
        }
    }

    /// Resolves when the run `serial` of `key` has left the map (its task has ended).
    async fn wait_until_gone(&self, key: &RunKey, serial: u64) {
        loop {
            let notified = self.run_ended.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self
                .lock()
                .live
                .get(key)
                .is_some_and(|run| run.serial == serial)
            {
                return;
            }
            notified.await;
        }
    }

    fn health(&self) -> RunnerHealth {
        let live_runs = self.lock().live.len();
        self.supervision.health(live_runs)
    }

    /// Spawns the run of a created execution.
    fn spawn_new(
        self: &Arc<Self>,
        ctx: &RequestContext,
        created: NewExecution,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), RunnerError> {
        let execution_id = created.execution_id.clone();
        let (inner, run_ctx) = (self.clone(), ctx.clone());
        let work = move |heartbeat: ExecutionHeartbeat| async move {
            inner
                .executor
                .run_new(&run_ctx, created, Some(&heartbeat))
                .await
        };
        self.spawn_run(ctx, &execution_id, permit, work)
    }

    /// Spawns the resume of an execution this node just claimed.
    pub(crate) fn spawn_resume(
        self: &Arc<Self>,
        ctx: &RequestContext,
        execution_id: &str,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), RunnerError> {
        let (inner, run_ctx, id) = (self.clone(), ctx.clone(), execution_id.to_string());
        let work = move |heartbeat: ExecutionHeartbeat| async move {
            inner
                .executor
                .execute_from_state_with_heartbeat(&run_ctx, &id, &heartbeat)
                .await
        };
        self.spawn_run(ctx, execution_id, permit, work)
    }

    /// Spawns the future `work` builds from the run's heartbeat as a live run. The heartbeat
    /// holds the run's lease, so the entry outlives the heartbeat task. The entry is inserted
    /// while the lock is held, so the lease of a task that ends at once cannot remove it before
    /// it exists. A key that is live already is refused (never replaced: the old run would lose
    /// its entry and could no longer be cancelled or joined); callers check first, this closes
    /// the race between check and insert.
    fn spawn_run<W, F>(
        self: &Arc<Self>,
        ctx: &RequestContext,
        execution_id: &str,
        permit: OwnedSemaphorePermit,
        work: W,
    ) -> Result<(), RunnerError>
    where
        W: FnOnce(ExecutionHeartbeat) -> F,
        F: std::future::Future<Output = Result<(), WorkflowError>> + Send + 'static,
    {
        let mut state = self.lock();
        if state.closed {
            return Err(RunnerError::ShuttingDown);
        }
        let key = RunKey::of(ctx, execution_id);
        if state.live.contains_key(&key) {
            // No `debug_assert!`: two concurrent `resume` calls for an execution this node owns
            // reach this line legitimately, so it is an error the caller handles, not a bug
            return Err(already_running(execution_id).into());
        }
        let serial = state.next_serial;
        state.next_serial += 1;
        let reason = Arc::new(OnceLock::new());
        let lease = Arc::new(RunLease {
            inner: self.clone(),
            key: key.clone(),
            serial,
        });
        let guard = RunGuard {
            inner: self.clone(),
            scope: self.scopes.get(ctx.tenant_id(), ctx.namespace()),
            reason: reason.clone(),
            finished: None,
            _permit: permit,
            _lease: lease.clone(),
        };
        self.metrics.run_started(&guard.scope);
        let work = work(self.heartbeat.clone().holding(lease));
        let (inner, run_ctx, id) = (self.clone(), ctx.clone(), execution_id.to_string());
        let handle = tokio::spawn(async move {
            let mut guard = guard;
            let result = work.await;
            guard.finished = Some(inner.outcome_of(&run_ctx, &id, result).await);
        });
        let live = LiveRun {
            serial,
            ctx: ctx.clone(),
            handle: Some(handle),
            reason,
        };
        // Inserted under the lock that also checked for the key: nothing can be replaced
        state.live.insert(key, live);
        Ok(())
    }

    /// The outcome of a finished run (see the module documentation for the extra read).
    async fn outcome_of(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        result: Result<(), WorkflowError>,
    ) -> RunOutcome {
        match result {
            Err(WorkflowError::ConcurrentUpdate(_)) => RunOutcome::OwnershipLost,
            Err(error) => {
                tracing::warn!(execution_id = %execution_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), %error, "A workflow run ended with an error");
                RunOutcome::Failed
            }
            Ok(()) => match self.storage.get_execution(ctx, execution_id).await {
                Ok(execution) => match execution.execution_status() {
                    ExecutionStatus::ExecutionStatusCompleted => RunOutcome::Completed,
                    ExecutionStatus::ExecutionStatusCancelled => RunOutcome::Cancelled,
                    _ => RunOutcome::Failed,
                },
                Err(error) => {
                    tracing::warn!(execution_id = %execution_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), %error, "The status of a finished run could not be read; counted as completed");
                    RunOutcome::Completed
                }
            },
        }
    }

    /// The runner closed between the creation of an execution and its spawn: the execution
    /// exists (PENDING, owned by this node) but will never run here. Mark it CANCELLED so that a
    /// peer does not run it behind the back of a caller that was told "shutting down".
    async fn cancel_unstarted(&self, ctx: &RequestContext, execution_id: &str) {
        let cancelled = self
            .storage
            .update_execution_status(ctx, execution_id, ExecutionStatus::ExecutionStatusCancelled)
            .await;
        if let Err(error) = cancelled {
            tracing::warn!(execution_id = %execution_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), %error, "Could not cancel an execution that was created while the runner closed; it becomes stale and a peer runs it");
        }
    }
}

/// The error for a second run of an execution this node already runs.
fn already_running(execution_id: &str) -> WorkflowError {
    WorkflowError::ConcurrentUpdate(format!(
        "Execution {execution_id} already runs on this node"
    ))
}
