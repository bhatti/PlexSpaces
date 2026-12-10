// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Workflow recovery of the pipeline, on top of the node-level `WorkflowRunner`
//!
//! The ownership, heartbeat, stale scan, atomic takeover and graceful release that this file
//! used to implement itself are now the library's [`WorkflowRunner`] (`plexspaces_workflow`).
//! What is left here is the example's thin wrapper around it:
//!
//! - [`WorkflowRecoveryService::recover_on_startup`]: stale scans at the point the command line
//!   tool chooses (a long-running node would let the runner's supervisor scan every interval),
//!   each followed by a wait until the executions it took over have finished, repeated until a
//!   scan claims nothing (one scan claims at most 16 by default)
//! - [`WorkflowRecoveryService::release_on_shutdown`]: the runner's stop, which aborts the runs,
//!   waits for their tasks and only then releases the node's executions
//! - [`WorkflowRecoveryService::check_stale_workflows`]: the health check, which is not part of
//!   the runner
//!
//! ## Recovery semantics (unchanged, now the runner's)
//! - Execution state and every step record are persisted as the workflow runs
//! - Recovery RESUMES: the executor replays the walk from the first step and skips every step
//!   the history records as COMPLETED, feeding its recorded output to the next one
//! - A step that was in flight at the crash is closed as CANCELLED ("interrupted; superseded
//!   by attempt N") and runs again as attempt N: at-least-once, so side effects must be idempotent
//! - A stale execution is claimed in one conditional write, so of several recovering nodes
//!   exactly one wins; a live owner is never displaced
//! - Each claim is counted in the execution row and backs the execution off; one taken over
//!   `max_resume_attempts` times (a poison execution) is failed with a reason instead of resumed,
//!   and is reported as `exhausted`
//! - The scan is NODE-wide (every tenant and namespace of the storage), not limited to this
//!   example's scope: that is what a node-level runner does after a node death

use plexspaces_sdk::{RequestContext, RequestContextExt};
use plexspaces_workflow::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};

/// Executions one storage call of the health check reads. The storage accepts 1 to 1000 per
/// call; 500 keeps each call small.
const CHECK_SCAN_LIMIT: usize = 500;

/// Most scan rounds [`WorkflowRecoveryService::recover_on_startup`] runs.
const MAX_RECOVERY_ROUNDS: usize = 100;

/// How long a graceful shutdown may take to stop the runs and release the executions.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

/// What a startup recovery did.
#[derive(Debug, Default)]
pub struct RecoveryReport {
    /// Executions taken over and run to the end of their walk
    pub recovered: usize,
    /// Executions whose claim failed with a storage error
    pub failed: usize,
    /// Stale executions found and tried (claimed, exhausted, lost to another node, or failed)
    pub total: usize,
    /// Executions taken over from a dead node
    pub claimed: usize,
    /// Executions failed because they had been taken over too often (poison executions)
    pub exhausted: usize,
}

/// Recovery of the pipeline's workflows through the node's [`WorkflowRunner`].
pub struct WorkflowRecoveryService {
    runner: WorkflowRunner,
    /// Tenant/namespace the health check looks at
    ctx: RequestContext,
    stale_threshold: Duration,
}

impl WorkflowRecoveryService {
    /// Create a recovery service for node `node_id` with the default 5 minute stale threshold
    pub fn new(
        storage: Arc<dyn WorkflowStorage>,
        ctx: RequestContext,
        node_id: String,
    ) -> Result<Self, WorkflowError> {
        Self::with_stale_threshold(storage, ctx, node_id, Duration::from_secs(300))
    }

    /// Create with a custom stale threshold. The heartbeat interval and the scan interval follow
    /// the runner's defaults (a third and a half of the threshold).
    ///
    /// # Errors
    /// The runner's configuration check (a threshold under one second).
    pub fn with_stale_threshold(
        storage: Arc<dyn WorkflowStorage>,
        ctx: RequestContext,
        node_id: String,
        stale_threshold: Duration,
    ) -> Result<Self, WorkflowError> {
        // The library owns the derivation of the scan and heartbeat intervals from the threshold
        let config = RunnerConfig::defaults_for(stale_threshold);
        let dispatcher = Arc::new(plexspaces_workflow::simulated::SimulatedStepDispatcher);
        let runner = WorkflowRunner::new(storage, dispatcher, node_id, Arc::new(SystemClock), config)?;
        Ok(Self {
            runner,
            ctx,
            stale_threshold,
        })
    }

    /// The runner, for starting executions the node then owns and heartbeats.
    pub fn runner(&self) -> &WorkflowRunner {
        &self.runner
    }

    /// Stops this node's runs, waits for their tasks and then releases the node's executions, so
    /// that another node (or the next run with `--auto-recover`) can claim and resume them at
    /// once instead of after the stale threshold. Returns how many were released.
    pub async fn release_on_shutdown(&self) -> Result<u64, WorkflowError> {
        let report = self
            .runner
            .stop_and_release(Instant::now() + SHUTDOWN_DEADLINE)
            .await;
        info!(
            node_id = %self.runner.node_id(),
            released = report.released,
            "Released the workflows owned by this node"
        );
        if report.is_complete() {
            Ok(report.released)
        } else {
            Err(WorkflowError::Execution(format!(
                "Not every workflow was released ({:?}); another node takes them after the stale threshold",
                report.unreleased_scopes
            )))
        }
    }

    /// Recover interrupted workflows on startup: stale scans (every tenant of the storage) that
    /// claim the stale executions atomically and resume them detached, each followed by a wait
    /// until the resumed runs ended. One scan claims at most `max_concurrent_resumes` (16 by
    /// default) executions, so the scan is REPEATED until one claims nothing (or
    /// [`MAX_RECOVERY_ROUNDS`] rounds passed, which stops a resume that fails again and again
    /// from keeping the tool here forever); only then is the recovery complete. A lost claim is
    /// expected in a multi-node deployment and is not a failure.
    pub async fn recover_on_startup(&self) -> Result<RecoveryReport, WorkflowError> {
        info!(node_id = %self.runner.node_id(), "Starting workflow recovery");
        // This is the recovery entry point of a tool: it builds the cross-tenant proof itself
        let proof = RecoveryScope::from_system_context(&RequestContext::system_admin())?;
        let mut report = RecoveryReport::default();
        for round in 1..=MAX_RECOVERY_ROUNDS {
            let summary = self.runner.scan_once(&proof).await?;
            self.runner.wait_until_idle().await;
            report.recovered += summary.claimed;
            report.claimed += summary.claimed;
            report.failed += summary.errors;
            report.exhausted += summary.exhausted;
            report.total += summary.claimed + summary.exhausted + summary.lost + summary.errors;
            if summary.claimed + summary.exhausted == 0 {
                info!(round, "A scan claimed nothing; recovery is complete");
                break;
            }
            if round == MAX_RECOVERY_ROUNDS {
                warn!(rounds = round, "Recovery stopped at the round limit; executions may be left");
            }
        }
        info!(
            recovered = report.recovered,
            total = report.total,
            claimed = report.claimed,
            exhausted = report.exhausted,
            failed = report.failed,
            "Recovery complete"
        );
        Ok(report)
    }

    /// Update heartbeat for all workflows owned by this node
    ///
    /// The runner's executor heartbeats every execution it runs, so this is only for executions
    /// run elsewhere in the same process. Deletion candidate: it duplicates the executor.
    pub async fn update_heartbeats(&self) -> Result<usize, WorkflowError> {
        let storage = self.runner.storage();
        let mut updated = 0;
        let mut request = CursorPageRequest::first(CHECK_SCAN_LIMIT);
        loop {
            let owned = storage
                .list_executions_by_status(
                    &self.ctx,
                    vec![ExecutionStatus::ExecutionStatusRunning, ExecutionStatus::ExecutionStatusPending],
                    Some(self.runner.node_id()),
                    None,
                    request,
                )
                .await?;
            // The ids and the cursor of a page are in hand before the first heartbeat is written
            let ids: Vec<&str> = owned.items.iter().map(|e| e.execution_id.as_str()).collect();
            let next = CursorPageRequest::following(CHECK_SCAN_LIMIT, owned.next.clone());
            for execution_id in ids {
                match storage.update_heartbeat(&self.ctx, execution_id, self.runner.node_id()).await {
                    Ok(()) => updated += 1,
                    Err(error) => warn!(%execution_id, %error, "Failed to update the heartbeat"),
                }
            }
            match next {
                Some(next) => request = next,
                None => return Ok(updated),
            }
        }
    }

    /// Check for stale workflows (health check)
    ///
    /// Detects RUNNING workflows of this service's tenant and namespace that haven't been
    /// updated recently, indicating the node may have crashed without updating status.
    ///
    /// ## Returns
    /// The stale workflow execution IDs, longest silent first: the first page of the scan that
    /// holds any, at most [`CHECK_SCAN_LIMIT`]. An empty page with a next token is NOT "none
    /// stale" (a backend may return a short or empty page while more follows), so the cursor is
    /// followed until a page holds an execution or the scan ends.
    pub async fn check_stale_workflows(&self) -> Result<Vec<String>, WorkflowError> {
        // This is node recovery code: the scan takes the system scope, limited to the scope of
        // this service so that no other tenant's rows are loaded
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin())?;
        let mut request = CursorPageRequest::first(CHECK_SCAN_LIMIT);
        let stale = loop {
            let page = self
                .runner
                .storage()
                .list_stale_executions(
                    &recovery,
                    Some((self.ctx.tenant_id(), self.ctx.namespace())),
                    self.stale_threshold.as_secs(),
                    vec![ExecutionStatus::ExecutionStatusRunning],
                    request,
                )
                .await?;
            if !page.items.is_empty() {
                break page.items;
            }
            match CursorPageRequest::following(CHECK_SCAN_LIMIT, page.next) {
                Some(next) => request = next,
                None => break Vec::new(),
            }
        };

        if !stale.is_empty() {
            warn!(
                stale = stale.len(),
                threshold_seconds = self.stale_threshold.as_secs(),
                "Found stale workflows"
            );
        }

        Ok(stale.iter().map(|(_, e)| e.execution_id.clone()).collect())
    }
}
