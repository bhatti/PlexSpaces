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

//! The supervisor of a [`WorkflowRunner`]: the stale scan that takes over dead nodes' executions
//!
//! Every `scan_interval` the supervisor looks for PENDING and RUNNING executions whose
//! heartbeat is older than the stale threshold (in EVERY tenant: recovery after a node death has
//! to), claims as many as it has free resume capacity and resumes them with the heartbeat.
//!
//! ## Design decisions
//! - **The cross-tenant proof is built here and nowhere on a request path.** The scan makes the
//!   system-admin context and its `RecoveryScope` itself; claims and resumes use the context each
//!   row came back with (its own tenant and namespace), so tenant isolation holds after the scan.
//! - **Claim only as many as there is free capacity** (`limit = min(free resume permits,
//!   MAX_PAGE_SIZE)`): rows left unclaimed stay stale for other nodes, which spreads a backlog
//!   over the cluster instead of one node claiming everything and resuming it slowly.
//! - **No cursor is kept between scans.** Claimed rows leave the stale set, so each scan restarts
//!   from the oldest row. Inside one scan the cursor is followed while capacity remains, at most
//!   [`MAX_PAGES_PER_SCAN`] pages (rows this node already runs consume no capacity and would
//!   otherwise make a scan walk an unbounded backlog; a defence only, since the storage no
//!   longer lists backed-off or exhausted rows).
//! - **Scans are spaced by a sleep after each scan, jittered down by up to 20 %**
//!   (`MissedTickBehavior::Delay` semantics: a slow scan is not followed by a burst of catch-up
//!   scans; rejected: `interval`, whose period cannot be jittered). The first scan runs at once,
//!   so a node that starts picks up what a stopping peer released.
//! - **Storage errors back off exponentially** (1 s up to 8 scan intervals, jittered by the shared
//!   `compute_backoff`) and reset on success; the failure is counted and logged, never fatal.
//! - **A lost claim is expected** (`ConcurrentUpdate`, or the row vanished): counted, not logged
//!   above debug.
//! - **Poison executions are bounded by a counter in the execution row, not by the runner.** A
//!   resume that never succeeds (an unreadable history, a panic, a node that dies on it) leaves
//!   the execution RUNNING with a dead heartbeat, so it would be claimed again every threshold
//!   forever and, being the oldest, sit at the head of every scan. Each claim therefore
//!   increments `resume_attempts` and sets `not_before` (the model of a queue's maximum receive
//!   count plus visibility timeout): the storage does not list a backed-off row and refuses to
//!   claim it, and a row listed with `resume_attempts >= max_resume_attempts` is failed as
//!   exhausted instead of resumed. The CLAIMER counts, so an error, a panic and a kill are
//!   counted alike; a heartbeat after the backoff or a graceful release resets the count. The
//!   runner owns the formula (`initial * 2^attempts`, capped, jittered by `compute_backoff`) and
//!   passes the delay to the claim, so the storage stays deterministic (SQL has no portable
//!   power function). Rejected: a per-process failure map (lost on restart, not shared between
//!   nodes, and it left the poison rows in the scan), and a counter without a not-before time
//!   (a poison row would still be claimed every threshold until exhausted).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::compute_backoff;
use plexspaces_common::paging::MAX_PAGE_SIZE;
use plexspaces_proto::common::v1::RetryPolicy;
use rand::Rng;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{ClaimResult, Inner, RunKey, RunnerConfig, RunnerHealth, ScanResult, WorkflowRunner};
use crate::storage::{ClaimDecision, CursorPageRequest, RecoveryScope, MAX_FAILURE_REASON_LEN};
use crate::types::{ExecutionStatus, WorkflowError, WorkflowExecution};

/// Pages one scan reads at most.
const MAX_PAGES_PER_SCAN: usize = 100;

/// The first wait after a failed scan.
const SCAN_ERROR_BACKOFF_START: Duration = Duration::from_secs(1);

/// What one scan did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanSummary {
    /// Pages of stale executions read.
    pub pages: usize,
    /// Executions this node took over (and started to resume).
    pub claimed: usize,
    /// Claims another node won, or rows that vanished first.
    pub lost: usize,
    /// Claims that failed with a storage error.
    pub errors: usize,
    /// Stale rows this node runs itself (its own heartbeat is late).
    pub skipped_live: usize,
    /// Executions this node failed because they had been taken over `max_resume_attempts` times
    /// (see the module documentation).
    pub exhausted: usize,
    /// The scan did not read anything: no resume capacity was free.
    pub no_capacity: bool,
}

#[derive(Default)]
struct ScanHealth {
    consecutive_failures: u32,
    last_ok: Option<Instant>,
}

/// The supervisor's task and bookkeeping.
#[derive(Default)]
pub(crate) struct Supervision {
    handle: Mutex<Option<JoinHandle<()>>>,
    health: Mutex<ScanHealth>,
}

impl Supervision {
    pub(crate) fn health(&self, live_runs: usize) -> RunnerHealth {
        let health = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let running = self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());
        RunnerHealth {
            live_runs,
            supervisor_running: running,
            consecutive_scan_failures: health.consecutive_failures,
            since_last_successful_scan: health.last_ok.map(|at| at.elapsed()),
        }
    }

    fn scan_succeeded(&self) {
        let mut health = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        health.consecutive_failures = 0;
        health.last_ok = Some(Instant::now());
    }

    /// Counts a failed scan and returns the number of failures in a row.
    fn scan_failed(&self) -> u32 {
        let mut health = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        health.consecutive_failures = health.consecutive_failures.saturating_add(1);
        health.consecutive_failures
    }
}

impl WorkflowRunner {
    /// Starts the supervisor task (the stale scan). Returns false, and does nothing, if it already
    /// runs or the runner is closed. The node calls it once when the workflow storage opened.
    pub fn spawn_supervisor(&self) -> bool {
        let mut slot = self
            .inner
            .supervision
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Checked AFTER the slot is taken: `close` sets `closed` first and then takes the
        // handle out of this slot, so a supervisor stored here is always seen by `close`, and
        // one that would be stored after it is refused (checking before the slot left a window
        // in which `close` found an empty slot and the supervisor started anyway)
        if self.inner.lock().closed {
            return false;
        }
        if slot.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return false;
        }
        *slot = Some(tokio::spawn(supervise(self.inner.clone())));
        true
    }

    /// Aborts the supervisor and waits until it ended. A claim in flight at that moment may have
    /// committed without a resume: the execution then looks like a crash and is recovered after
    /// its backoff (the abort is the same "abandon, do not wait" the node's other
    /// background loops use).
    pub(crate) async fn stop_supervisor(&self) {
        let handle = self
            .inner
            .supervision
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await;
        }
    }

    /// One stale scan, as the supervisor runs it every `scan_interval`: reads the stale
    /// executions of every tenant, claims as many as there is free resume capacity and starts
    /// resuming them (detached). For a process that wants to recover once at a point of its
    /// choosing (a command line tool at startup, see [`Self::wait_until_idle`]) and for tests,
    /// which call it instead of waiting for the supervisor's timer.
    ///
    /// The scan crosses tenants, so the caller must hold the [`RecoveryScope`] proof (made from
    /// a system context, `RecoveryScope::from_system_context`), exactly as the storage API
    /// demands: no request path can reach it by accident. Once the runner is closed it returns
    /// an empty summary and claims nothing. A claim that is won but cannot be resumed because
    /// the runner closed in between is logged and left to its backoff, like a crash
    /// (decision: no unclaim; `release_ownership` releases every execution of the node in the
    /// scope, which is too broad, and a new storage method is not justified for this window).
    ///
    /// # Errors
    /// The storage error of the scan; claims that fail are counted in the summary, not returned.
    pub async fn scan_once(&self, proof: &RecoveryScope) -> Result<ScanSummary, WorkflowError> {
        self.inner.scan(proof).await
    }
}

/// One scan with the proof the supervisor builds for itself.
async fn supervised_scan(inner: &Arc<Inner>) -> Result<ScanSummary, WorkflowError> {
    // The one place a cross-tenant context is made on the runner's own behalf: never on a
    // request path
    // system-scope: the recovery supervisor sweeps every tenant on the runner's own behalf.
    let proof = RecoveryScope::from_system_context(&RequestContext::system_admin())?;
    inner.scan(&proof).await
}

/// The loop of the supervisor task.
async fn supervise(inner: Arc<Inner>) {
    loop {
        let delay = match supervised_scan(&inner).await {
            Ok(summary) => {
                let result = if summary.no_capacity {
                    ScanResult::NoCapacity
                } else {
                    ScanResult::Ok
                };
                inner.metrics.scan_finished(result);
                inner.supervision.scan_succeeded();
                jittered(inner.config.scan_interval)
            }
            Err(error) => {
                inner.metrics.scan_finished(ScanResult::Error);
                let failures = inner.supervision.scan_failed();
                let delay = scan_error_backoff(failures, inner.config.scan_interval);
                tracing::warn!(node_id = %inner.node_id, failures, retry_in = ?delay, %error, "The workflow stale scan failed; backing off");
                delay
            }
        };
        tokio::time::sleep(delay).await;
    }
}

/// `interval` shortened by a random 0..20 %, so nodes that started together do not scan together.
fn jittered(interval: Duration) -> Duration {
    interval.mul_f64(rand::thread_rng().gen_range(0.8..=1.0))
}

/// Wait after the `failures`-th failed scan in a row: 1 s doubling up to 8 scan intervals.
pub(crate) fn scan_error_backoff(failures: u32, scan_interval: Duration) -> Duration {
    let policy = backoff_policy(SCAN_ERROR_BACKOFF_START, scan_interval * 8);
    compute_backoff(&policy, failures, &mut rand::thread_rng())
}

/// Doubling backoff from `initial` to `max` with the usual 20 % jitter.
fn backoff_policy(initial: Duration, max: Duration) -> RetryPolicy {
    let proto = |duration: Duration| prost_types::Duration {
        seconds: duration.as_secs() as i64,
        nanos: duration.subsec_nanos() as i32,
    };
    RetryPolicy {
        backoff_multiplier: 2.0,
        initial_delay: Some(proto(initial)),
        max_delay: Some(proto(max.max(initial))),
        jitter_ratio: 0.2,
        ..Default::default()
    }
}

impl Inner {
    /// Reads the stale set page by page and claims what there is capacity for.
    async fn scan(self: &Arc<Self>, proof: &RecoveryScope) -> Result<ScanSummary, WorkflowError> {
        let mut summary = ScanSummary::default();
        if self.lock().closed {
            return Ok(summary);
        }
        if self.resumes.available_permits() == 0 {
            summary.no_capacity = true;
            return Ok(summary);
        }
        let mut after = None;
        for _ in 0..MAX_PAGES_PER_SCAN {
            let free = self.resumes.available_permits();
            if free == 0 || self.lock().closed {
                break;
            }
            let request = CursorPageRequest {
                limit: free.min(MAX_PAGE_SIZE),
                after: after.take(),
            };
            let page = self
                .storage
                .list_stale_executions(
                    proof,
                    None,
                    self.config.stale_threshold_seconds(),
                    vec![
                        ExecutionStatus::ExecutionStatusRunning,
                        ExecutionStatus::ExecutionStatusPending,
                    ],
                    request,
                )
                .await?;
            summary.pages += 1;
            for (row_ctx, execution) in page.items {
                self.consider(row_ctx, execution, &mut summary).await;
            }
            match page.next {
                Some(token) => after = Some(token),
                None => break,
            }
        }
        Ok(summary)
    }

    /// Claims one stale row and resumes it, or fails it as exhausted, unless this node runs it
    /// or the capacity is used up.
    async fn consider(
        self: &Arc<Self>,
        row_ctx: RequestContext,
        execution: WorkflowExecution,
        summary: &mut ScanSummary,
    ) {
        if self.is_live(&RunKey::of(&row_ctx, &execution.execution_id)) {
            summary.skipped_live += 1;
            return;
        }
        let Ok(permit) = self.resumes.clone().try_acquire_owned() else {
            return;
        };
        if self.lock().closed {
            return;
        }
        self.scopes.admit(row_ctx.tenant_id(), row_ctx.namespace());
        match self.claim(&row_ctx, &execution).await {
            Ok(Claimed::Exhausted) => {
                self.note_exhausted(&row_ctx, &execution.execution_id);
                summary.exhausted += 1;
            }
            Ok(Claimed::Resume) => {
                summary.claimed += 1;
                if let Err(error) = self.spawn_resume(&row_ctx, &execution.execution_id, permit) {
                    tracing::warn!(
                        execution_id = %execution.execution_id,
                        tenant_id = %row_ctx.tenant_id(),
                        namespace = %row_ctx.namespace(),
                        %error,
                        "A claimed workflow execution could not be resumed; it becomes stale again and is taken over after its backoff"
                    );
                }
            }
            Err(WorkflowError::ConcurrentUpdate(_) | WorkflowError::NotFound(_)) => {
                summary.lost += 1;
            }
            Err(error) => {
                summary.errors += 1;
                tracing::warn!(
                    execution_id = %execution.execution_id,
                    tenant_id = %row_ctx.tenant_id(),
                    namespace = %row_ctx.namespace(),
                    %error,
                    "Claiming a stale workflow execution failed"
                );
            }
        }
    }

    /// Takes `execution` over for this node, or fails it as exhausted when it has been taken
    /// over `max_resume_attempts` times already, and records the outcome in `claims_total`.
    /// Both decisions carry the attempt count the scan listed, so a node that read an old
    /// count loses to the one that claimed first.
    ///
    /// Decision: the claim result is recorded HERE, the one path of the scan and of a manual
    /// resume, so the two cannot count differently. Rejected: recording at each caller (a
    /// caller that forgets leaves a claim uncounted).
    pub(crate) async fn claim(
        &self,
        ctx: &RequestContext,
        execution: &WorkflowExecution,
    ) -> Result<Claimed, WorkflowError> {
        let claimed = self.write_claim(ctx, execution).await;
        self.metrics.claim_finished(match &claimed {
            Ok(Claimed::Resume) => ClaimResult::Won,
            Ok(Claimed::Exhausted) => ClaimResult::Exhausted,
            Err(WorkflowError::ConcurrentUpdate(_) | WorkflowError::NotFound(_)) => {
                ClaimResult::Lost
            }
            Err(_) => ClaimResult::Error,
        });
        claimed
    }

    /// The conditional storage write of [`Self::claim`]: a resume or an exhaustion.
    async fn write_claim(
        &self,
        ctx: &RequestContext,
        execution: &WorkflowExecution,
    ) -> Result<Claimed, WorkflowError> {
        let attempts = execution.resume_attempts;
        let threshold = self.config.stale_threshold_seconds();
        let id = &execution.execution_id;
        if attempts >= self.config.max_resume_attempts {
            let reason = exhaustion_reason(self.config.max_resume_attempts, &execution.error);
            let decision = ClaimDecision::Exhausted {
                expected_attempts: attempts,
                reason: &reason,
            };
            self.storage
                .claim_stale_execution(ctx, id, &self.node_id, threshold, decision)
                .await?;
            return Ok(Claimed::Exhausted);
        }
        let decision = ClaimDecision::Resume {
            expected_attempts: attempts,
            retry_delay_secs: resume_delay_secs(&self.config, attempts),
        };
        self.storage
            .claim_stale_execution(ctx, id, &self.node_id, threshold, decision)
            .await?;
        Ok(Claimed::Resume)
    }

    /// Reports an execution this node failed as exhausted:
    /// `workflow_executions_exhausted_total` (bounded scope labels, no execution id), and a log.
    /// The scope must have been admitted (`BoundedScopes::admit`) first, or the label is `other`.
    pub(crate) fn note_exhausted(&self, ctx: &RequestContext, execution_id: &str) {
        self.metrics
            .execution_exhausted(&self.scopes.get(ctx.tenant_id(), ctx.namespace()));
        tracing::warn!(
            execution_id = %execution_id,
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace(),
            max_resume_attempts = self.config.max_resume_attempts,
            "A workflow execution was taken over too often and is now failed"
        );
    }
}

/// What a successful claim did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claimed {
    /// The execution is this node's now and must be resumed.
    Resume,
    /// The execution was failed; there is nothing to resume.
    Exhausted,
}

/// Seconds an execution is left alone after a takeover that follows `attempts_before` earlier
/// ones: `initial * 2^attempts_before`, capped at the configured maximum and jittered down by up
/// to 20 % (`compute_backoff`), rounded UP to whole seconds (the storage keeps whole seconds and
/// refuses a delay under one). The runner relies on the floor `compute_backoff` documents (80 %
/// of the cap for this ratio): a first wait is never shorter than 0.8 * the initial wait, so the
/// backoff always outlasts the claim's own heartbeat second. `pub(super)` for the runner tests.
pub(super) fn resume_delay_secs(config: &RunnerConfig, attempts_before: u32) -> u64 {
    let policy = backoff_policy(config.resume_backoff_initial, config.resume_backoff_max);
    let delay = compute_backoff(
        &policy,
        attempts_before.saturating_add(1),
        &mut rand::thread_rng(),
    );
    delay.as_secs() + u64::from(delay.subsec_nanos() > 0)
}

/// The error text of an exhausted execution: "exceeded N resume attempts: <last error>", cut
/// to the length the storage accepts, a NUL byte (which a PostgreSQL text parameter cannot hold,
/// and the storage refuses) replaced by U+FFFD. A row that never recorded an error gets a fixed
/// phrase. `pub(super)` for the runner tests.
pub(super) fn exhaustion_reason(max_attempts: u32, last_error: &str) -> String {
    let last = if last_error.is_empty() {
        "the execution did not complete after being resumed"
    } else {
        last_error
    };
    let mut reason =
        format!("exceeded {max_attempts} resume attempts: {last}").replace('\0', "\u{FFFD}");
    let mut end = reason.len().min(MAX_FAILURE_REASON_LEN);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason.truncate(end);
    reason
}
