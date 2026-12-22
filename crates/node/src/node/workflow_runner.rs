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

//! The node's workflow runner: start, health, metrics and the shutdown steps.
//!
//! The node owns one [`WorkflowRunner`] (`plexspaces_workflow`) per process. It owns the
//! executions the node runs, heartbeats them, takes over the executions of dead nodes and gives
//! its own back on shutdown. The runner is node-agnostic; this module is the node-side wiring.
//!
//! ## Design decisions
//! - **The runner starts whenever workflow storage opens at node start**, and the node opens the
//!   storage ONCE: the same `Arc<dyn WorkflowStorage>` goes to the runner and to the dashboard
//!   service. A node without workflow configuration has no runner. A storage that cannot be
//!   opened is logged and the node serves without workflows; an unusable `workflow_runner`
//!   configuration refuses the start. Rejected: each consumer opening its own storage (two pools
//!   and two views of the same database).
//! - **Task steps call actors through the node's `ActorService`** (`ActorStepDispatcher`), in the
//!   tenant and namespace of the execution. Rejected: a dispatcher that holds an `ActorRef`.
//! - **A field of the node, no `ServiceLocator` member.** The field sits next to the other
//!   stoppable background tasks; [`Node::workflow_runner`] hands the runner to code that mounts a
//!   workflow service.
//! - **Shutdown: `close()` in the prepare step** (new starts are refused, the supervisor stops, so
//!   no run begins while the node drains) and **`stop_and_release` as the FIRST step of the
//!   applications stage**, inside the grace budget and before any application stops: abort the
//!   runs, join them, release the node's ownership per scope. Scopes the deadline left unreleased
//!   are logged by the runner and count as a timeout of the `applications` stage (no new stage
//!   label); peers take them over after the stale threshold, as after a crash. Rejected: a stage
//!   of its own (a new label for the shutdown metrics) and releasing after the applications (they
//!   may still start workflow executions while they stop).
//! - **Health**: a non-critical readiness checker reports a supervisor that ended or three failed
//!   scans in a row, so the node stays ready and reports degraded health. The message carries no
//!   tenant data.
//! - **Metrics** are the runner's five families, emitted here with `metrics` macros (the workflow
//!   crate has no metrics dependency): `plexspaces_workflow_runs_active{tenant_id, namespace}`,
//!   `plexspaces_workflow_runs_total{tenant_id, namespace, outcome}`,
//!   `plexspaces_workflow_recovery_scans_total{result}`,
//!   `plexspaces_workflow_claims_total{result}` (including `result="exhausted"`) and
//!   `plexspaces_workflow_executions_exhausted_total{tenant_id, namespace}`. The runner bounds
//!   the tenant and namespace labels (`BoundedScopes`); the execution id is never a label.

use super::definition::Node;
use super::error::NodeError;
use plexspaces_actor::{
    HealthCheckContext, HealthCheckError, HealthCheckResult, HealthChecker,
    PlexSpacesHealthReporter, ScopeLabels,
};
use plexspaces_workflow::{
    ActorStepDispatcher, ClaimResult, RunOutcome, RunnerConfig, RunnerMetrics, RunnerStopReport,
    ScanResult, WorkflowRunner, WorkflowStorage,
};
use std::sync::Arc;
use tokio::time::Instant;

const RUNS_ACTIVE: &str = "plexspaces_workflow_runs_active";
const RUNS_TOTAL: &str = "plexspaces_workflow_runs_total";
const SCANS_TOTAL: &str = "plexspaces_workflow_recovery_scans_total";
const CLAIMS_TOTAL: &str = "plexspaces_workflow_claims_total";
const EXHAUSTED_TOTAL: &str = "plexspaces_workflow_executions_exhausted_total";

/// Failed scans in a row after which the readiness checker reports a problem.
const UNHEALTHY_SCAN_FAILURES: u32 = 3;

/// Reports the runner's events to the process-wide `metrics` recorder.
struct NodeRunnerMetrics;

impl RunnerMetrics for NodeRunnerMetrics {
    fn run_started(&self, scope: &ScopeLabels) {
        metrics::gauge!(RUNS_ACTIVE, "tenant_id" => scope.tenant_id.clone(), "namespace" => scope.namespace.clone())
            .increment(1.0);
    }

    fn run_finished(&self, scope: &ScopeLabels, outcome: RunOutcome) {
        metrics::gauge!(RUNS_ACTIVE, "tenant_id" => scope.tenant_id.clone(), "namespace" => scope.namespace.clone())
            .decrement(1.0);
        metrics::counter!(
            RUNS_TOTAL,
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone(),
            "outcome" => outcome.label()
        )
        .increment(1);
    }

    fn scan_finished(&self, result: ScanResult) {
        metrics::counter!(SCANS_TOTAL, "result" => result.label()).increment(1);
    }

    fn claim_finished(&self, result: ClaimResult) {
        metrics::counter!(CLAIMS_TOTAL, "result" => result.label()).increment(1);
    }

    fn execution_exhausted(&self, scope: &ScopeLabels) {
        metrics::counter!(
            EXHAUSTED_TOTAL,
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone()
        )
        .increment(1);
    }
}

/// Readiness checker of the runner's supervisor (non-critical).
struct WorkflowRunnerHealth {
    runner: WorkflowRunner,
}

#[async_trait::async_trait]
impl HealthChecker for WorkflowRunnerHealth {
    fn name(&self) -> &str {
        "workflow-runner"
    }

    fn is_critical(&self) -> bool {
        false
    }

    async fn check(&self, _ctx: &HealthCheckContext) -> HealthCheckResult {
        let health = self.runner.health();
        if !health.supervisor_running {
            return Err(HealthCheckError::CheckFailed(
                "the workflow recovery scan is not running".to_string(),
            ));
        }
        if health.consecutive_scan_failures >= UNHEALTHY_SCAN_FAILURES {
            return Err(HealthCheckError::CheckFailed(format!(
                "the workflow recovery scan failed {} times in a row",
                health.consecutive_scan_failures
            )));
        }
        Ok(())
    }
}

impl Node {
    /// The node's workflow runner; `None` before the node opened its workflow storage, on a node
    /// without workflow configuration, or after it stopped the runner.
    pub fn workflow_runner(&self) -> Option<WorkflowRunner> {
        self.workflow_runner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Opens the workflow storage once, starts the runner and its supervisor over it and returns
    /// the storage for the dashboard service. `Ok(None)`: no workflow storage (not configured, or
    /// it cannot be opened, which is logged).
    ///
    /// The `workflow_runner` block is validated FIRST (decision: a bad block refuses the start
    /// on every node, also one that has no workflow storage, so the mistake shows up where it is
    /// made and not only after somebody adds storage; rejected: validating after the storage
    /// opened, which lets a node without storage start with an unusable block).
    ///
    /// # Errors
    /// [`NodeError::ConfigError`] if `runtime.workflow_runner` is unusable (see
    /// `RunnerConfig::from_proto`): the node refuses to start with it.
    pub(super) async fn start_workflow_runner(
        &self,
        health_reporter: &Arc<PlexSpacesHealthReporter>,
    ) -> Result<Option<Arc<dyn WorkflowStorage>>, NodeError> {
        let runtime = self.service_locator.get_runtime_config().await;
        let config =
            RunnerConfig::from_proto(runtime.as_ref().and_then(|r| r.workflow_runner.as_ref()))
                .map_err(|error| NodeError::ConfigError(error.to_string()))?;
        let storage = match plexspaces_services::dashboard_service::open_workflow_storage(
            self.service_locator.as_ref(),
        )
        .await
        {
            Ok(Some(storage)) => storage,
            Ok(None) => return Ok(None),
            Err(error) => {
                tracing::error!(error = %error, "Workflow storage is unavailable; this node runs no workflows");
                return Ok(None);
            }
        };
        // Registered before the services are created (see `ensure_actor_service_registered`)
        let actor_service = self
            .service_locator
            .get_actor_service()
            .await
            .ok_or_else(|| {
                NodeError::NotReady(
                    "the actor service is not registered; no step dispatcher".into(),
                )
            })?;
        let runner = WorkflowRunner::with_metrics(
            storage.clone(),
            Arc::new(ActorStepDispatcher::new(actor_service)),
            self.id.as_str(),
            self.service_locator.clock(),
            config,
            Arc::new(NodeRunnerMetrics),
        )
        .map_err(|error| NodeError::ConfigError(error.to_string()))?;
        health_reporter
            .register_readiness_checker(Arc::new(WorkflowRunnerHealth {
                runner: runner.clone(),
            }))
            .await;
        runner.spawn_supervisor();
        *self
            .workflow_runner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(runner);
        Ok(Some(storage))
    }

    /// Shutdown, prepare step: the runner refuses new executions and its supervisor stops.
    pub(super) async fn close_workflow_runner(&self) {
        if let Some(runner) = self.workflow_runner() {
            runner.close().await;
        }
    }

    /// Shutdown, first step of the applications stage: aborts the node's runs, joins them and
    /// releases the node's ownership, all before `deadline`. `None` if the node has no runner.
    pub(super) async fn stop_workflow_runner(&self, deadline: Instant) -> Option<RunnerStopReport> {
        let runner = self
            .workflow_runner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()?;
        let report = runner.stop_and_release(deadline).await;
        tracing::info!(
            runs_stopped = report.runs_stopped,
            released = report.released,
            scopes_released = report.scopes_released,
            unreleased_scopes = report.unreleased_scopes.len(),
            all_joined = report.all_joined,
            "Workflow runner stopped"
        );
        Some(report)
    }
}
