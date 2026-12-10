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

//! Start, stop and health of registered applications.
//!
//! Every operation names the application by the caller's tenant and name; an application of
//! another tenant is `NotFound`. `stop_all` is the node-internal shutdown path and walks every
//! tenant's running applications by their stored keys.
//!
//! A start or stop is a transition: under the table lock the application moves to `Starting` or
//! `Stopping` (a second start or stop of the same key is then rejected with `InvalidState`), the
//! lock is released, the application runs on its own handle, and the lock is taken again to
//! record the result. A slow application therefore never blocks the table, and so never blocks
//! another tenant. [`TransitionGuard`] leaves the application in a settled state if the
//! transition is abandoned by an early return or a cancelled caller.
//!
//! `start` and `stop` act on the declared dependencies too (see the `dependencies` module): a
//! start brings up what the application depends on first, a stop first stops what depends on it.
//! This module holds the transition of one application; the `dependencies` module decides which
//! applications take part and in which order.

use super::state::{
    not_found, AppKey, ApplicationInstance, ApplicationManagerImpl, SharedApplication,
};
use crate::application_trait::ApplicationNode;
use crate::{ApplicationError, FailureCause};
use plexspaces_actor::ScopeLabels;
use plexspaces_common::release_config::bounded_shutdown_limit;
use plexspaces_common::RequestContext;
use plexspaces_proto::v1::application::{ApplicationState, HealthStatus};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;
use tokio::time::{timeout, timeout_at, Duration};

type ApplicationTable = Arc<RwLock<HashMap<AppKey, ApplicationInstance>>>;

/// How long one start may take when the application declares no `start_timeout`.
///
/// Design decision: a per-application limit (`ApplicationSpec.start_timeout`, resolved at
/// registration) with this named default. A start that never returns would hold every dependent
/// and a node's boot forever; 60 s leaves room for compiling a large WASM module on first start.
/// It bounds every start: a plain one, a dependency started for another application, a restart.
/// Rejected alternative: one global constant, which could not fit both a fast service and a
/// large module.
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Longest a health probe may take, waiting for the application lock included.
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest `start_timeout` a registration accepts.
pub const MAX_START_TIMEOUT: Duration = Duration::from_secs(3600);

/// How long the best-effort `stop()` after a failed or timed-out start may take.
pub(super) const FAILED_START_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Limit for the stop of a restart after a lost tree when the application declares none (the
/// restart has no caller to take a limit from).
pub(super) const TREE_RESTART_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest wait between two tries to start an application again after its tree was lost.
const MAX_RESTART_RETRY_WAIT: Duration = Duration::from_secs(60);

/// How long the rollback of a failed start waits for each application it started earlier.
pub(super) const ROLLBACK_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Total time the rollback of one failed start may take, whatever the number of applications
/// it started. Applications left when it runs out are reported as not rolled back.
pub(super) const ROLLBACK_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

/// The part of a stop limit kept for the application's own force-stop: a fifth of the limit, at
/// most 5 s.
///
/// Design decision: the declared limit is a hard upper bound. The application gets the graceful
/// budget `limit - allowance` and force-stops what is still running at it (abort, registry
/// teardown, DOWN to monitors: milliseconds); the manager cancels at `limit`. Proportional so a
/// short limit keeps most of itself for the graceful part. Rejected: cancelling at `limit + 5 s`,
/// which made the real bound longer than the declared one and left an application that ignored
/// its limit `Stopping`.
pub(super) fn force_stop_allowance(limit: Duration) -> Duration {
    (limit / 5).min(Duration::from_secs(5))
}

/// What [`ApplicationManagerImpl::stop_running`] did.
#[derive(Debug, Default)]
pub struct ApplicationStopReport {
    /// Applications that stopped cleanly.
    pub stopped: usize,
    /// One `name: error` entry per application that failed to stop.
    pub failures: Vec<String>,
}

/// What running an application's `start()` produced.
struct StartRun {
    result: Result<(), ApplicationError>,
    supervisor_count: u32,
    /// Whether the cleanup `stop()` after a failed start succeeded (true after a success).
    cleaned: bool,
    /// The started application's tree-failure watch, if it has a supervision tree.
    tree_failure: Option<tokio::sync::watch::Receiver<bool>>,
}

fn shutdown_timeout(limit: Duration) -> ApplicationError {
    ApplicationError::ShutdownTimeout(prost_types::Duration::try_from(limit).unwrap_or(
        prost_types::Duration { seconds: limit.as_secs() as i64, nanos: 0 },
    ))
}

fn start_timeout(limit: Duration) -> ApplicationError {
    ApplicationError::StartTimeout(prost_types::Duration {
        seconds: limit.as_secs() as i64,
        nanos: limit.subsec_nanos() as i32,
    })
}

/// Best-effort `stop()` of an application whose start failed; returns whether it succeeded.
/// The whole cleanup is bounded by `FAILED_START_CLEANUP_TIMEOUT`, the application gets the
/// graceful part of it.
async fn cleanup_after_failed_start(app: &mut dyn crate::Application) -> bool {
    let limit = FAILED_START_CLEANUP_TIMEOUT;
    match timeout(limit, app.stop(limit - force_stop_allowance(limit))).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::debug!(
                application = %app.name(), error = %error,
                "Cleanup stop after a failed start returned an error"
            );
            false
        }
        Err(_) => {
            tracing::warn!(
                application = %app.name(),
                "Cleanup stop after a failed start timed out"
            );
            false
        }
    }
}

/// The states a start may begin from: a stopped or failed application can be started again, so
/// a rollback is a real rollback and a cascade-stopped dependent can come back.
const RESTARTABLE: [ApplicationState; 3] = [
    ApplicationState::ApplicationStateCreated,
    ApplicationState::ApplicationStateStopped,
    ApplicationState::ApplicationStateFailed,
];

/// The two lifecycle phases that publish duration, success and error metrics.
#[derive(Clone, Copy)]
enum Phase {
    Startup,
    Shutdown,
}

/// Metric names of one [`Phase`].
struct PhaseMetrics {
    attempts: &'static str,
    duration: &'static str,
    successes: &'static str,
    errors: &'static str,
}

impl Phase {
    fn metrics(self) -> PhaseMetrics {
        match self {
            Phase::Startup => PhaseMetrics {
                attempts: "plexspaces_application_startup_total",
                duration: "plexspaces_application_startup_duration_seconds",
                successes: "plexspaces_application_startup_success_total",
                errors: "plexspaces_application_startup_errors_total",
            },
            Phase::Shutdown => PhaseMetrics {
                attempts: "plexspaces_application_shutdown_total",
                duration: "plexspaces_application_shutdown_duration_seconds",
                successes: "plexspaces_application_shutdown_success_total",
                errors: "plexspaces_application_shutdown_errors_total",
            },
        }
    }

    fn count_attempt(self, scope: &ScopeLabels) {
        metrics::counter!(self.metrics().attempts,
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone()
        )
        .increment(1);
    }

    /// Publishes the duration and either the success counter or the error counter labelled with
    /// `error_type`.
    fn record_outcome(
        self,
        scope: &ScopeLabels,
        elapsed: Duration,
        error_type: Option<&'static str>,
    ) {
        let names = self.metrics();
        metrics::histogram!(names.duration,
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone()
        )
        .record(elapsed.as_secs_f64());
        match error_type {
            None => metrics::counter!(names.successes,
                "tenant_id" => scope.tenant_id.clone(),
                "namespace" => scope.namespace.clone()
            )
            .increment(1),
            Some(error_type) => metrics::counter!(names.errors,
                "tenant_id" => scope.tenant_id.clone(),
                "namespace" => scope.namespace.clone(),
                "error_type" => error_type
            )
            .increment(1),
        }
    }
}

/// Settles an application whose transition did not finish: if dropped before
/// [`TransitionGuard::finish`], the application is left in the fallback state instead of stuck
/// in `Starting` or `Stopping`.
pub(super) struct TransitionGuard {
    applications: ApplicationTable,
    /// Told after every settled transition (see `ApplicationManagerImpl::state_changes`).
    changes: Arc<tokio::sync::watch::Sender<u64>>,
    key: AppKey,
    fallback: Option<ApplicationState>,
    /// Recorded with the fallback state when that state is `Failed`.
    fallback_failure: Option<FailureCause>,
    /// Set while `finish_removed` waits for the table lock.
    removal_pending: bool,
}

/// What a dropped guard does to the table.
enum Settlement {
    Restore(ApplicationState, Option<FailureCause>),
    Remove,
}

impl Settlement {
    fn apply(self, table: &mut HashMap<AppKey, ApplicationInstance>, key: &AppKey) {
        match self {
            Self::Restore(state, failure) => {
                if let Some(instance) = table.get_mut(key) {
                    instance.state = state;
                    instance.failure = failure.or(instance.failure);
                }
            }
            Self::Remove => {
                table.remove(key);
            }
        }
    }
}

impl TransitionGuard {
    /// A guard for `key` that returns it to `fallback` if it is dropped before it finishes.
    pub(super) fn new(
        manager: &ApplicationManagerImpl,
        key: &AppKey,
        fallback: ApplicationState,
    ) -> Self {
        Self {
            applications: manager.applications.clone(),
            changes: manager.state_changes.clone(),
            key: key.clone(),
            fallback: Some(fallback),
            fallback_failure: None,
            removal_pending: false,
        }
    }

    /// If the transition is abandoned from now on, the application is left `Failed` for `cause`.
    pub(super) fn fail_with(&mut self, cause: FailureCause) {
        self.fallback = Some(ApplicationState::ApplicationStateFailed);
        self.fallback_failure = Some(cause);
    }

    /// Removes the application from the table and disarms the guard. A drop while waiting for
    /// the table lock completes the removal instead of settling a fallback: the cleanup is done,
    /// so a `Failed` entry would be wrong.
    pub(super) async fn finish_removed(mut self) {
        self.removal_pending = true;
        let mut applications = self.applications.write().await;
        self.removal_pending = false;
        self.fallback = None;
        applications.remove(&self.key);
        drop(applications);
        self.changes.send_modify(|version| *version += 1);
    }

    /// Changes the state the application is left in if the transition is abandoned from now on.
    /// An abandoned transition that ends `Failed` is recorded as [`FailureCause::Abandoned`].
    fn abandon_to(&mut self, state: ApplicationState) {
        self.fallback_failure = (state == ApplicationState::ApplicationStateFailed)
            .then_some(FailureCause::Abandoned);
        self.fallback = Some(state);
    }

    /// Records the result of the transition under the table lock and disarms the guard.
    pub(super) async fn finish(mut self, update: impl FnOnce(&mut ApplicationInstance)) {
        let mut applications = self.applications.write().await;
        self.fallback = None;
        if let Some(instance) = applications.get_mut(&self.key) {
            update(instance);
        }
        drop(applications);
        self.changes.send_modify(|version| *version += 1);
    }
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        let settlement = if self.removal_pending {
            Settlement::Remove
        } else if let Some(state) = self.fallback.take() {
            Settlement::Restore(state, self.fallback_failure)
        } else {
            return;
        };
        let applications = self.applications.clone();
        let changes = self.changes.clone();
        let key = self.key.clone();
        // Drop cannot await the lock; settle at once when it is free, else on the runtime.
        if let Ok(mut table) = applications.try_write() {
            settlement.apply(&mut table, &key);
            changes.send_modify(|version| *version += 1);
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    settlement.apply(&mut *applications.write().await, &key);
                    changes.send_modify(|version| *version += 1);
                });
            }
            Err(_) => tracing::error!(
                application = %key.name,
                tenant_id = %key.tenant_id,
                "Application transition abandoned outside a runtime; state left unsettled"
            ),
        }
    }
}

/// An application claimed for a transition, with what the transition needs from the table.
struct Claimed {
    app: SharedApplication,
    version: String,
    tracked_actor_count: u32,
    tracked_supervisor_count: u32,
    start_timeout: Duration,
    guard: TransitionGuard,
}

/// Outcome of trying to claim an application for a transition.
enum Claim {
    Claimed(Claimed),
    /// The application was not in the expected state.
    Mismatch(ApplicationState),
}

/// A failed application starts again by itself only after a start that failed and whose cleanup
/// stop succeeded: after anything else (a failed stop, a failed cleanup, an abandoned
/// transition) it may still hold resources, so it must be redeployed.
fn ensure_restartable(
    key: &AppKey,
    instance: &ApplicationInstance,
) -> Result<(), ApplicationError> {
    if instance.state != ApplicationState::ApplicationStateFailed {
        return Ok(());
    }
    match instance.failure {
        Some(FailureCause::StartFailed) => Ok(()),
        cause => Err(ApplicationError::NotRestartable {
            application: key.name.clone(),
            cause: cause.unwrap_or(FailureCause::Abandoned),
        }),
    }
}

/// A start may only begin while every dependency of the application is running. The check is
/// made under the same table lock that moves the application to `Starting`, so a dependency that
/// a concurrent stop took down after the start was planned is still caught.
fn ensure_dependencies_running(
    apps: &HashMap<AppKey, ApplicationInstance>,
    key: &AppKey,
    instance: &ApplicationInstance,
) -> Result<(), ApplicationError> {
    for dependency in &instance.dependencies {
        let state = apps
            .get(&AppKey::new(&key.tenant_id, dependency))
            .map(|dependency| &dependency.state);
        if state != Some(&ApplicationState::ApplicationStateRunning) {
            return Err(ApplicationError::DependencyFailed(format!(
                "application '{}' requires '{}', which is {}",
                key.name,
                dependency,
                state.map_or_else(|| "not registered".to_string(), |state| format!("{state:?}")),
            )));
        }
    }
    Ok(())
}

/// The mirror of [`ensure_dependencies_running`]: a stop may only begin while no application that
/// depends on this one is up (`Starting`, `Running` or `Stopping`). Made under the same lock that
/// moves the application to `Stopping`, so a dependent that started after the stop was planned
/// (or a rollback racing a second start that uses the same dependency) is caught.
fn ensure_no_live_dependents(
    apps: &HashMap<AppKey, ApplicationInstance>,
    key: &AppKey,
) -> Result<(), ApplicationError> {
    let live = apps.iter().find(|(other, instance)| {
        other.tenant_id == key.tenant_id
            && instance.dependencies.contains(&key.name)
            && matches!(
                instance.state,
                ApplicationState::ApplicationStateStarting
                    | ApplicationState::ApplicationStateRunning
                    | ApplicationState::ApplicationStateStopping
            )
    });
    match live {
        Some((other, instance)) => Err(ApplicationError::DependencyFailed(format!(
            "application '{}' is required by '{}', which is {:?}",
            key.name, other.name, instance.state
        ))),
        None => Ok(()),
    }
}

/// What to do about an application whose tree was lost.
enum TreeFailureDecision {
    /// The run is over (stopped, started again or gone): nothing to do.
    Ignore,
    /// Stop and start it again after `backoff`.
    Restart { backoff: Duration, stop_limit: Duration },
    /// No budget left: stop it and mark it failed.
    Fail { stop_limit: Duration },
}

impl ApplicationManagerImpl {
    /// Moves the application from one of the `expected` states to `next` under the table lock,
    /// or reports the state it is in. A move to `Starting` also requires the dependencies to be
    /// running, a move to `Stopping` requires that no dependent is up; both graph checks are
    /// made under the table lock that moves the state. The guard returns the application to the
    /// state it was in if the transition is abandoned.
    async fn claim(
        &self,
        key: &AppKey,
        requested: &str,
        expected: &[ApplicationState],
        next: ApplicationState,
    ) -> Result<Claim, ApplicationError> {
        // The shutdown flag is read before the table lock, not under it. That is still correct:
        // a start that passes this check just before shutdown is requested is cancelled by the
        // `wait_for` on the same flag in `run_start` (so it never outlives the request), and
        // every start runs inside an owned batch that `wait_for_batches` waits for before the
        // node plans its stops. Only the graph checks below need the table lock.
        if next == ApplicationState::ApplicationStateStarting && *self.shutdown.borrow() {
            return Err(ApplicationError::ShuttingDown);
        }
        let mut apps = self.applications.write().await;
        let instance = apps.get(key).ok_or_else(|| not_found(requested))?;
        if !expected.contains(&instance.state) {
            return Ok(Claim::Mismatch(instance.state.clone()));
        }
        let previous = instance.state.clone();
        match next {
            ApplicationState::ApplicationStateStarting => {
                ensure_restartable(key, instance)?;
                ensure_dependencies_running(&apps, key, instance)?
            }
            ApplicationState::ApplicationStateStopping => ensure_no_live_dependents(&apps, key)?,
            _ => {}
        }
        let instance = apps.get_mut(key).ok_or_else(|| not_found(requested))?;
        instance.state = next;
        // Any start of it, by a user or by the restart itself, ends the wait.
        instance.restart_pending = false;
        Ok(Claim::Claimed(Claimed {
            app: instance.app.clone(),
            version: instance.version.clone(),
            tracked_actor_count: instance.tracked_actor_count,
            tracked_supervisor_count: instance.tracked_supervisor_count,
            start_timeout: instance.start_timeout,
            guard: TransitionGuard::new(self, key, previous),
        }))
    }

    /// Start an application
    ///
    /// ## Purpose
    /// Start a registered application by calling its `start()` method, after the applications it
    /// declares as dependencies: those of them that are not running yet are started first, in
    /// dependency order (see [`Self::start_many`] for the rules, errors and rollback).
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only the applications of its tenant are reachable
    /// * `name` - Application name
    ///
    /// ## Returns
    /// * `Ok(())` - Application started successfully
    /// * `Err(ApplicationError::InvalidState)` - The application is not `Created`, `Stopped` or
    ///   `Failed`, e.g. it is running or another start is in flight
    /// * `Err(ApplicationError::DependencyCycle)` / `MissingDependency` - Nothing was started
    /// * `Err(ApplicationError)` - Start failed, or the tenant has no such application
    ///
    /// ## State Transitions
    /// Created, Stopped or Failed -> Starting -> Running (or Failed after a best-effort
    /// `stop()` of the application). An early return before the application was called leaves it
    /// in the state it was in.
    ///
    /// The whole start (dependencies, rollback) runs in a task owned by the manager: a caller
    /// that is dropped or times out neither leaves a half-started batch nor skips the rollback.
    /// A failed start returns the failing application's own error when it was the only one to
    /// start, and `StartAborted` naming it otherwise. Once shutdown is requested nothing starts
    /// (`ShuttingDown`).
    pub async fn start(&self, ctx: &RequestContext, name: &str) -> Result<(), ApplicationError> {
        let key = Self::key(ctx, name);
        let manager = self.clone();
        let report = self
            .run_owned(async move { manager.start_batch(&[key], true).await })
            .await?;
        report.into_single_result()
    }

    /// Starts the one application stored under `key`: the transition itself, without looking at
    /// its dependencies beyond requiring them to be running.
    pub(super) async fn start_key(&self, key: &AppKey) -> Result<(), ApplicationError> {
        let name = key.name.as_str();
        let mut claimed = match self
            .claim(
                key,
                name,
                &RESTARTABLE,
                ApplicationState::ApplicationStateStarting,
            )
            .await?
        {
            Claim::Claimed(claimed) => claimed,
            Claim::Mismatch(state) => {
                return Err(ApplicationError::InvalidState {
                    application: key.name.clone(),
                    state,
                    expected: ApplicationState::ApplicationStateCreated,
                })
            }
        };

        let started = Instant::now();
        let scope = self.scope(key);
        Phase::Startup.count_attempt(&scope);
        tracing::info!(
            application = %key.name,
            version = %claimed.version,
            tenant_id = %key.tenant_id,
            namespace = %key.name,
            "Starting application"
        );

        let node_context =
            self.get_node_context().await.ok_or(ApplicationError::NodeContextNotSet)?;
        // From here the application may be half started, so abandoning it is a failure.
        claimed
            .guard
            .abandon_to(ApplicationState::ApplicationStateFailed);

        let run = self
            .run_start(&claimed.app, &scope, node_context, claimed.start_timeout)
            .await;
        self.finish_start(key, &scope, claimed, started, run).await
    }

    /// Runs the application's `start()` on its own handle, without the table lock, for at most
    /// `limit` counted from the moment it asks for the application's lock (the lock is part of
    /// the bound: a long health check of the same application cannot stall a start for ever).
    ///
    /// A start that fails, times out or is cancelled by shutdown is followed by a best-effort
    /// `stop()` of the same application (bounded by [`FAILED_START_CLEANUP_TIMEOUT`], its result
    /// only logged), so whatever the half-finished start created does not leak. Applications must
    /// therefore accept `stop()` after a failed `start()`. The lock is held for the whole start,
    /// up to `limit` (at most `MAX_START_TIMEOUT`): `health_check` and `with_application` of THIS
    /// application wait for it, the table and other applications do not.
    async fn run_start(
        &self,
        app: &SharedApplication,
        scope: &ScopeLabels,
        node_context: Arc<dyn ApplicationNode>,
        limit: Duration,
    ) -> StartRun {
        let deadline = tokio::time::Instant::now() + limit;
        let Ok(mut app) = timeout_at(deadline, app.lock()).await else {
            // Nothing of the application ran, so there is nothing to clean up.
            return StartRun {
                result: Err(start_timeout(limit)),
                supervisor_count: 0,
                cleaned: true,
                tree_failure: None,
            };
        };
        let mut shutdown = self.shutdown.subscribe();
        let result = tokio::select! {
            started = timeout_at(deadline, app.start(node_context)) => {
                started.unwrap_or_else(|_| Err(start_timeout(limit)))
            }
            _ = shutdown.wait_for(|down| *down) => Err(ApplicationError::ShuttingDown),
        };
        let cleaned = result.is_ok() || cleanup_after_failed_start(&mut **app).await;
        self.emit_lifecycle_report(scope, &**app);
        let supervisor_count = if result.is_ok() {
            Self::tracked_supervisor_count_for_app(&**app)
        } else {
            0
        };
        let tree_failure = if result.is_ok() { app.tree_failure().await } else { None };
        StartRun { result, supervisor_count, cleaned, tree_failure }
    }

    /// Handles the loss of the application's supervision tree: restarts the application while its
    /// restart policy has budget, otherwise marks it `Failed`. Does nothing if it stopped or
    /// started again meanwhile (`started_at` names the run being watched). The wait ends without
    /// a failure when the tree is dropped, so no task outlives a stop.
    fn watch_tree_failure(
        &self,
        key: AppKey,
        started_at: Instant,
        mut failure: tokio::sync::watch::Receiver<bool>,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            if failure.wait_for(|lost| *lost).await.is_err() {
                return;
            }
            let decision = manager.decide_tree_failure(&key, started_at).await;
            if matches!(decision, TreeFailureDecision::Ignore) {
                return;
            }
            tracing::error!(application = %key.name, "Supervision tree lost a child for good");
            match decision {
                TreeFailureDecision::Ignore => {}
                TreeFailureDecision::Restart { backoff, stop_limit } => {
                    manager.restart_after_tree_failure(&key, backoff, stop_limit).await;
                }
                TreeFailureDecision::Fail { stop_limit } => {
                    manager.stop_failed_tree(&key, stop_limit).await;
                }
            }
        });
    }

    /// Under the table lock: whether the application is to restart (with its backoff), to fail
    /// for want of budget, or to be left alone because the run is over. A restart takes its
    /// place in the budget here, so two losses in a row cannot both pass the last slot.
    async fn decide_tree_failure(&self, key: &AppKey, started_at: Instant) -> TreeFailureDecision {
        let mut applications = self.applications.write().await;
        let Some(instance) = applications.get_mut(key) else {
            return TreeFailureDecision::Ignore;
        };
        if instance.state != ApplicationState::ApplicationStateRunning
            || instance.started_at != Some(started_at)
        {
            return TreeFailureDecision::Ignore;
        }
        let stop_limit = instance.shutdown_timeout.unwrap_or(TREE_RESTART_STOP_TIMEOUT);
        let now = tokio::time::Instant::now();
        if let Some(budget) = instance.restart_budget.as_mut() {
            if budget.take(now) {
                return TreeFailureDecision::Restart { backoff: budget.backoff, stop_limit };
            }
        }
        TreeFailureDecision::Fail { stop_limit }
    }

    /// Ends an application whose tree failed with no restart budget left: stops what is still
    /// running of it (the surviving workers would otherwise keep working under a `Failed`
    /// application that `stop` refuses to touch), then marks it `Failed` (`TreeFailed`).
    async fn stop_failed_tree(&self, key: &AppKey, stop_limit: Duration) {
        let (manager, task_key) = (self.clone(), key.clone());
        let stopped = self
            .run_owned(async move {
                manager.stop_cascade(&task_key, &task_key.name, stop_limit, false).await
            })
            .await;
        if let Err(e) = stopped {
            tracing::error!(application = %key.name, error = %e, "The failed tree did not stop");
        }
        self.mark_tree_failed(key).await;
    }

    /// Ends the wait of an application for its restart after a tree loss.
    async fn cancel_pending_restart(&self, key: &AppKey) {
        if let Some(instance) = self.applications.write().await.get_mut(key) {
            instance.restart_pending = false;
        }
    }

    /// Marks the application `Failed` (`TreeFailed`) unless it runs again or was replaced.
    async fn mark_tree_failed(&self, key: &AppKey) {
        let mut applications = self.applications.write().await;
        if let Some(instance) = applications.get_mut(key) {
            // Not if it was started again meanwhile
            if matches!(
                instance.state,
                ApplicationState::ApplicationStateStopped | ApplicationState::ApplicationStateFailed
            ) {
                instance.state = ApplicationState::ApplicationStateFailed;
                instance.failure = Some(FailureCause::TreeFailed);
                instance.restart_pending = false;
                drop(applications);
                self.state_changes.send_modify(|version| *version += 1);
            }
        }
    }

    /// Stops the application (and the applications running on it), waits the backoff and starts
    /// them again together, dependencies first. A stop that fails leaves the state its own
    /// failure sets. A start that fails is retried with a growing wait, each try taking a slot of
    /// the restart budget; with none left the application ends `Failed` (`TreeFailed`).
    ///
    /// The stopped applications carry `restart_pending` from the moment they stop: a stop or
    /// start of one, an unregister, or a node shutdown during a wait cancels its restart, and a
    /// redeploy of the same name is a new instance that never carries it.
    async fn restart_after_tree_failure(
        &self,
        key: &AppKey,
        backoff: Duration,
        stop_limit: Duration,
    ) {
        let (manager, task_key) = (self.clone(), key.clone());
        let stopped = self
            .run_owned(async move {
                manager.stop_cascade(&task_key, &task_key.name, stop_limit, true).await
            })
            .await;
        let stopped = match stopped {
            Ok(stopped) => stopped,
            Err(e) => {
                tracing::error!(application = %key.name, error = %e, "Restart: the stop failed");
                return;
            }
        };
        let planned: Vec<AppKey> =
            stopped.iter().map(|name| AppKey::new(&key.tenant_id, name)).collect();
        // A dependent's own restart budget is not charged, so say why it went down.
        for dependent in planned.iter().filter(|dependent| dependent.name != key.name) {
            let scope = self.scope(dependent);
            metrics::counter!("plexspaces_application_cascaded_restarts_total",
                "tenant_id" => scope.tenant_id.clone(),
                "namespace" => scope.namespace.clone()
            )
            .increment(1);
            tracing::warn!(
                application = %dependent.name,
                cause = %key.name,
                "Restarting a dependent of an application that lost its tree"
            );
        }
        let mut wait = backoff;
        let mut failed_starts = 0u32;
        loop {
            if !self.sleep_unless_shut_down(wait).await {
                self.take_pending_restarts(&planned).await;
                return;
            }
            let roots = self.take_pending_restarts(&planned).await;
            if roots.is_empty() {
                return;
            }
            let manager = self.clone();
            let report = self
                .run_owned(async move {
                    manager.start_batch(&roots, false).await.map(|r| r.into_single_result())
                })
                .await;
            let error = match report {
                Ok(Ok(())) => {
                    tracing::info!(application = %key.name, "Restarted after losing its tree");
                    return;
                }
                Ok(Err(e)) | Err(e) => e,
            };
            tracing::error!(application = %key.name, error = %error, "Restart: the start failed");
            if matches!(error, ApplicationError::ShuttingDown)
                || !self.take_restart_slot(key).await
            {
                self.mark_tree_failed(key).await;
                return;
            }
            // The start rolled the batch back: the applications wait again for their restart.
            self.mark_restart_pending(&planned).await;
            failed_starts += 1;
            wait = backoff
                .saturating_mul(2u32.saturating_pow(failed_starts))
                .min(MAX_RESTART_RETRY_WAIT);
        }
    }

    /// Waits `wait`; returns `false` if the node began to shut down first.
    async fn sleep_unless_shut_down(&self, wait: Duration) -> bool {
        plexspaces_actor::sleep_unless_shut_down(&self.shutdown, wait).await
    }

    /// Under the table lock: the applications of `planned` that still wait for the restart (same
    /// instance, `Stopped` or `Failed`, not stopped or started by anyone since), with the wait
    /// cleared so each is restarted once.
    async fn take_pending_restarts(&self, planned: &[AppKey]) -> Vec<AppKey> {
        let mut applications = self.applications.write().await;
        planned
            .iter()
            .filter(|key| {
                applications.get_mut(*key).is_some_and(|instance| {
                    let waiting = instance.restart_pending
                        && matches!(
                            instance.state,
                            ApplicationState::ApplicationStateStopped
                                | ApplicationState::ApplicationStateFailed
                        );
                    instance.restart_pending = false;
                    waiting
                })
            })
            .cloned()
            .collect()
    }

    /// Puts the applications of `planned` that are stopped or failed back to waiting for their
    /// restart, under the table lock.
    async fn mark_restart_pending(&self, planned: &[AppKey]) {
        let mut applications = self.applications.write().await;
        for key in planned {
            let Some(instance) = applications.get_mut(key) else { continue };
            if matches!(
                instance.state,
                ApplicationState::ApplicationStateStopped | ApplicationState::ApplicationStateFailed
            ) {
                instance.restart_pending = true;
            }
        }
    }

    /// Takes one slot of the application's restart budget for a retried start.
    async fn take_restart_slot(&self, key: &AppKey) -> bool {
        let mut applications = self.applications.write().await;
        applications
            .get_mut(key)
            .and_then(|instance| instance.restart_budget.as_mut())
            .is_some_and(|budget| budget.take(tokio::time::Instant::now()))
    }

    /// Records the outcome of a start in the table, the metrics and the log.
    async fn finish_start(
        &self,
        key: &AppKey,
        scope: &ScopeLabels,
        claimed: Claimed,
        started: Instant,
        run: StartRun,
    ) -> Result<(), ApplicationError> {
        let elapsed = started.elapsed();
        let (result, supervisor_count) = (run.result, run.supervisor_count);
        match result {
            Ok(()) => {
                let mut actor_count = 0;
                let started_at = Instant::now();
                claimed
                    .guard
                    .finish(|instance| {
                        instance.state = ApplicationState::ApplicationStateRunning;
                        instance.failure = None;
                        instance.started_at = Some(started_at);
                        instance.tracked_supervisor_count = supervisor_count;
                        actor_count = instance.tracked_actor_count;
                    })
                    .await;
                if let Some(failure) = run.tree_failure {
                    self.watch_tree_failure(key.clone(), started_at, failure);
                }
                Phase::Startup.record_outcome(scope, elapsed, None);
                self.emit_tracked_counts(key, actor_count, supervisor_count, 0);
                tracing::info!(
                    application = %key.name,
                    state = ?ApplicationState::ApplicationStateRunning,
                    actor_count = actor_count,
                    supervisor_count = supervisor_count,
                    duration_ms = elapsed.as_millis(),
                    "Application started successfully"
                );
                Ok(())
            }
            Err(e) => {
                let cause = if run.cleaned {
                    FailureCause::StartFailed
                } else {
                    FailureCause::CleanupFailed
                };
                claimed
                    .guard
                    .finish(|instance| {
                        instance.state = ApplicationState::ApplicationStateFailed;
                        instance.failure = Some(cause);
                    })
                    .await;
                Phase::Startup.record_outcome(scope, elapsed, Some(e.code().as_str_name()));
                tracing::error!(
                    application = %key.name,
                    error = %e,
                    state = ?ApplicationState::ApplicationStateFailed,
                    duration_ms = elapsed.as_millis(),
                    "Application failed to start"
                );
                Err(e)
            }
        }
    }

    /// Stop an application gracefully
    ///
    /// ## Purpose
    /// Stop an application by calling its `stop()` method with timeout. The running applications
    /// that depend on it, directly or through others, are stopped first, dependents before the
    /// applications they depend on (see the `dependencies` module).
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only the applications of its tenant are reachable
    /// * `name` - Application name
    /// * `timeout_duration` - Maximum time to wait for the graceful shutdown of each application
    ///
    /// ## Returns
    /// * `Ok(stopped)` - Names of the applications this call stopped, in the order they were
    ///   stopped: the dependents that were cascaded to, then the application itself. Empty if
    ///   the application was not running and nothing depended on it
    /// * `Err(ApplicationError::InvalidState)` - A start or stop of it is in flight
    /// * `Err(ApplicationError::StopAborted)` - Several applications were to stop and one failed
    ///   or timed out; the ones before it are stopped, the rest were left alone
    /// * `Err(ApplicationError)` - Stop failed or timed out, or the tenant has no such application
    ///
    /// ## State Transitions
    /// Running -> Stopping -> Stopped (or Failed, also when the call is abandoned)
    pub async fn stop(
        &self,
        ctx: &RequestContext,
        name: &str,
        timeout_duration: Duration,
    ) -> Result<Vec<String>, ApplicationError> {
        let key = Self::key(ctx, name);
        let manager = self.clone();
        let requested = name.to_string();
        // Owned by the manager: a caller that gives up cannot leave the cascade half done.
        self.run_owned(async move {
            manager.stop_cascade(&key, &requested, timeout_duration, false).await
        })
        .await
    }

    /// The body of [`Self::stop`]: stops the cascade plan in order.
    async fn stop_cascade(
        &self,
        key: &AppKey,
        requested: &str,
        timeout_duration: Duration,
        restart_pending: bool,
    ) -> Result<Vec<String>, ApplicationError> {
        let plan = self.cascade_plan(key, requested).await?;
        let mut stopped = Vec::with_capacity(plan.len());
        for item in &plan {
            match self.stop_key(item, timeout_duration, restart_pending).await {
                Ok(true) => stopped.push(item.name.clone()),
                Ok(false) => {}
                Err(cause) if plan.len() > 1 => {
                    return Err(ApplicationError::StopAborted {
                        application: item.name.clone(),
                        cause: Box::new(cause),
                        stopped,
                    })
                }
                Err(cause) => return Err(cause),
            }
        }
        Ok(stopped)
    }

    /// Stops the application stored under `key` and nothing else. Returns whether this call
    /// stopped it: `false` if it was not running.
    ///
    /// A dependent that is itself `Stopping` (another stop is taking it down) is waited for
    /// first, for at most `timeout_duration`, so that stop does not make this one fail with
    /// the dependent still up and leave the application running.
    pub(super) async fn stop_key(
        &self,
        key: &AppKey,
        timeout_duration: Duration,
        restart_pending: bool,
    ) -> Result<bool, ApplicationError> {
        self.wait_for_stopping_dependents(key, timeout_duration).await;
        let mut claimed = match self
            .claim(
                key,
                &key.name,
                &[ApplicationState::ApplicationStateRunning],
                ApplicationState::ApplicationStateStopping,
            )
            .await?
        {
            Claim::Claimed(claimed) => claimed,
            Claim::Mismatch(
                state @ (ApplicationState::ApplicationStateStarting
                | ApplicationState::ApplicationStateStopping),
            ) => {
                return Err(ApplicationError::InvalidState {
                    application: key.name.clone(),
                    state,
                    expected: ApplicationState::ApplicationStateRunning,
                })
            }
            Claim::Mismatch(state) => {
                tracing::info!(
                    application = %key.name,
                    state = ?state,
                    "Application is not running; nothing to stop"
                );
                // A stop of an application waiting for its restart cancels the restart.
                if !restart_pending {
                    self.cancel_pending_restart(key).await;
                }
                return Ok(false);
            }
        };
        // An abandoned stop leaves the application in an unknown state.
        claimed
            .guard
            .abandon_to(ApplicationState::ApplicationStateFailed);

        let started = Instant::now();
        let scope = self.scope(key);
        Phase::Shutdown.count_attempt(&scope);
        tracing::info!(
            application = %key.name,
            tenant_id = %key.tenant_id,
            timeout_seconds = timeout_duration.as_secs(),
            actor_count = claimed.tracked_actor_count,
            supervisor_count = claimed.tracked_supervisor_count,
            "Stopping application"
        );

        let result = self.run_stop(&claimed.app, &scope, timeout_duration).await;
        self.finish_stop(key, &scope, claimed, started, timeout_duration, restart_pending, result)
            .await?;
        Ok(true)
    }

    /// Runs the application's `stop()` on its own handle, without the table lock. A failure
    /// carries the `error_type` metric label.
    async fn run_stop(
        &self,
        app: &SharedApplication,
        scope: &ScopeLabels,
        timeout_duration: Duration,
    ) -> Result<(), (ApplicationError, &'static str)> {
        // The lock is part of the bound, like in `run_start`. A limit beyond the shutdown maximum
        // is cut to it, so the deadline can always be computed.
        let limit = bounded_shutdown_limit(timeout_duration);
        let deadline = tokio::time::Instant::now() + limit;
        let Ok(mut app) = timeout_at(deadline, app.lock()).await else {
            return Err((shutdown_timeout(timeout_duration), "timeout"));
        };
        // The application gets what is left minus the force-stop allowance and meets it itself;
        // the cancel at the limit is the hard bound.
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let graceful = left.saturating_sub(force_stop_allowance(limit));
        let result = timeout_at(deadline, app.stop(graceful)).await;
        self.emit_lifecycle_report(scope, &**app);
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                let error_type = e.code().as_str_name();
                Err((e, error_type))
            }
            Err(_) => Err((shutdown_timeout(timeout_duration), "timeout")),
        }
    }

    /// Records the outcome of a stop in the table, the metrics and the log.
    async fn finish_stop(
        &self,
        key: &AppKey,
        scope: &ScopeLabels,
        claimed: Claimed,
        started: Instant,
        timeout_duration: Duration,
        restart_pending: bool,
        result: Result<(), (ApplicationError, &'static str)>,
    ) -> Result<(), ApplicationError> {
        let elapsed = started.elapsed();
        match result {
            Ok(()) => {
                claimed
                    .guard
                    .finish(|instance| {
                        instance.state = ApplicationState::ApplicationStateStopped;
                        instance.stopped_at = Some(Instant::now());
                        // Set with the state, so no stop can slip in between.
                        instance.restart_pending = restart_pending;
                    })
                    .await;
                Phase::Shutdown.record_outcome(scope, elapsed, None);
                tracing::info!(
                    application = %key.name,
                    state = ?ApplicationState::ApplicationStateStopped,
                    duration_ms = elapsed.as_millis(),
                    "Application stopped successfully"
                );
                Ok(())
            }
            Err((e, error_type)) => {
                claimed
                    .guard
                    .finish(|instance| {
                        instance.state = ApplicationState::ApplicationStateFailed;
                        instance.failure = Some(FailureCause::StopFailed);
                        instance.stopped_at = Some(Instant::now());
                    })
                    .await;
                Phase::Shutdown.record_outcome(scope, elapsed, Some(error_type));
                tracing::error!(
                    application = %key.name,
                    error = %e,
                    error_type = error_type,
                    timeout_seconds = timeout_duration.as_secs(),
                    state = ?ApplicationState::ApplicationStateFailed,
                    duration_ms = elapsed.as_millis(),
                    "Application failed to stop"
                );
                Err(e)
            }
        }
    }

    /// Stop all applications of every tenant in reverse dependency order
    ///
    /// ## Purpose
    /// Node-internal shutdown path: gracefully stop all running applications, dependents before
    /// the applications they depend on and otherwise last registered first. It acts on the
    /// stored `(tenant, name)` keys, so each application is stopped in its own tenant.
    ///
    /// ## Arguments
    /// * `timeout_duration` - Maximum time to wait for each application
    ///
    /// ## Returns
    /// * `Ok(())` - All applications stopped successfully
    /// * `Err(ApplicationError)` - One or more applications failed to stop
    pub async fn stop_all(&self, timeout_duration: Duration) -> Result<(), ApplicationError> {
        // Mark shutdown as requested
        self.request_shutdown().await;

        let report = self.stop_running(timeout_duration).await;
        if report.failures.is_empty() {
            Ok(())
        } else {
            Err(ApplicationError::Other(format!(
                "Failed to stop applications: {}",
                report.failures.join(", ")
            )))
        }
    }

    /// Stops every running application of every tenant, dependents before the applications they
    /// depend on and otherwise last registered first. Does not mark the manager as shutting down.
    pub async fn stop_running(&self, timeout_duration: Duration) -> ApplicationStopReport {
        let keys = self.running_keys_for_stop().await;
        let mut report = ApplicationStopReport::default();
        if keys.is_empty() {
            tracing::info!("No running applications to stop");
            return report;
        }

        for key in &keys {
            match self.stop_key(key, timeout_duration, false).await {
                Ok(true) => report.stopped += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        application = %key.name,
                        tenant_id = %key.tenant_id,
                        error = %e,
                        "Failed to stop application"
                    );
                    report.failures.push(format!("{}: {}", key.name, e));
                }
            }
        }
        report
    }

    /// Get application health status
    ///
    /// ## Purpose
    /// Check health of a specific application.
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only the applications of its tenant are reachable
    /// * `name` - Application name
    ///
    /// ## Returns
    /// * `Ok(HealthStatus)` - Application health; `Unhealthy` when the probe, lock wait
    ///   included, exceeds `HEALTH_CHECK_TIMEOUT` (5 s)
    /// * `Err(ApplicationError)` - The tenant has no such application
    pub async fn health_check(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<HealthStatus, ApplicationError> {
        let key = Self::key(ctx, name);
        let app = {
            let apps = self.applications.read().await;
            let instance = apps.get(&key).ok_or_else(|| not_found(name))?;
            if instance.state != ApplicationState::ApplicationStateRunning {
                return Ok(HealthStatus::HealthStatusUnhealthy);
            }
            instance.app.clone()
        };

        // Bounded, lock wait included: a probe that hangs must not hold the application lock
        // (a later `stop` would wait on it and fail a live app) and reads as Unhealthy.
        let probe = async { app.lock().await.health_check().await };
        Ok(timeout(HEALTH_CHECK_TIMEOUT, probe)
            .await
            .unwrap_or(HealthStatus::HealthStatusUnhealthy))
    }
}
