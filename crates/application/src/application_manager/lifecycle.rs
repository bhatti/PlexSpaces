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

use super::state::{not_found, AppKey, ApplicationInstance, ApplicationManagerImpl, SharedApplication};
use crate::application_trait::ApplicationNode;
use crate::{ApplicationError, FailureCause};
use plexspaces_actor::ScopeLabels;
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

/// Largest `start_timeout` a registration accepts.
pub const MAX_START_TIMEOUT: Duration = Duration::from_secs(3600);

/// How long the best-effort `stop()` after a failed or timed-out start may take.
pub(super) const FAILED_START_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the rollback of a failed start waits for each application it started earlier.
pub(super) const ROLLBACK_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Total time the rollback of one failed start may take, whatever the number of applications
/// it started. Applications left when it runs out are reported as not rolled back.
pub(super) const ROLLBACK_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

/// What [`ApplicationManagerImpl::stop_running`] did.
#[derive(Debug, Default)]
pub struct StopReport {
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
async fn cleanup_after_failed_start(app: &mut dyn crate::Application) -> bool {
    match timeout(FAILED_START_CLEANUP_TIMEOUT, app.stop()).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::debug!(
                application = %app.name(), error = %error,
                "Cleanup stop after a failed start returned an error"
            );
            false
        }
        Err(_) => {
            tracing::warn!(application = %app.name(), "Cleanup stop after a failed start timed out");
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
struct TransitionGuard {
    applications: ApplicationTable,
    /// Told after every settled transition (see `ApplicationManagerImpl::state_changes`).
    changes: Arc<tokio::sync::watch::Sender<u64>>,
    key: AppKey,
    fallback: Option<ApplicationState>,
    /// Recorded with the fallback state when that state is `Failed`.
    fallback_failure: Option<FailureCause>,
}

impl TransitionGuard {
    /// Changes the state the application is left in if the transition is abandoned from now on.
    /// An abandoned transition that ends `Failed` is recorded as [`FailureCause::Abandoned`].
    fn abandon_to(&mut self, state: ApplicationState) {
        self.fallback_failure = (state == ApplicationState::ApplicationStateFailed)
            .then_some(FailureCause::Abandoned);
        self.fallback = Some(state);
    }

    /// Records the result of the transition under the table lock and disarms the guard.
    async fn finish(mut self, update: impl FnOnce(&mut ApplicationInstance)) {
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
        let Some(state) = self.fallback.take() else {
            return;
        };
        let applications = self.applications.clone();
        let changes = self.changes.clone();
        let key = self.key.clone();
        let failure = self.fallback_failure;
        // Drop cannot await the lock; settle at once when it is free, else on the runtime.
        if let Ok(mut table) = applications.try_write() {
            if let Some(instance) = table.get_mut(&key) {
                instance.state = state;
                instance.failure = failure.or(instance.failure);
            }
            changes.send_modify(|version| *version += 1);
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Some(instance) = applications.write().await.get_mut(&key) {
                        instance.state = state;
                        instance.failure = failure.or(instance.failure);
                    }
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
fn ensure_restartable(key: &AppKey, instance: &ApplicationInstance) -> Result<(), ApplicationError> {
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
        Ok(Claim::Claimed(Claimed {
            app: instance.app.clone(),
            version: instance.version.clone(),
            tracked_actor_count: instance.tracked_actor_count,
            tracked_supervisor_count: instance.tracked_supervisor_count,
            start_timeout: instance.start_timeout,
            guard: TransitionGuard {
                applications: self.applications.clone(),
                changes: self.state_changes.clone(),
                key: key.clone(),
                fallback: Some(previous),
                fallback_failure: None,
            },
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
        let key = self.resolve_key(ctx, name).await;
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

        let node_context = self.get_node_context().await.ok_or_else(|| {
            ApplicationError::Other(
                "Node context not set. Call set_node_context() before starting applications."
                    .to_string(),
            )
        })?;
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
            return StartRun { result: Err(start_timeout(limit)), supervisor_count: 0, cleaned: true };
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
        StartRun { result, supervisor_count, cleaned }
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
                claimed
                    .guard
                    .finish(|instance| {
                        instance.state = ApplicationState::ApplicationStateRunning;
                        instance.failure = None;
                        instance.started_at = Some(Instant::now());
                        instance.tracked_supervisor_count = supervisor_count;
                        actor_count = instance.tracked_actor_count;
                    })
                    .await;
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
                let cause = if run.cleaned { FailureCause::StartFailed } else { FailureCause::CleanupFailed };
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
        let key = self.resolve_key(ctx, name).await;
        let manager = self.clone();
        let requested = name.to_string();
        // Owned by the manager: a caller that gives up cannot leave the cascade half done.
        self.run_owned(async move {
            manager.stop_cascade(&key, &requested, timeout_duration).await
        })
        .await
    }

    /// The body of [`Self::stop`]: stops the cascade plan in order.
    async fn stop_cascade(
        &self,
        key: &AppKey,
        requested: &str,
        timeout_duration: Duration,
    ) -> Result<Vec<String>, ApplicationError> {
        let plan = self.cascade_plan(key, requested).await?;
        let mut stopped = Vec::with_capacity(plan.len());
        for item in &plan {
            match self.stop_key(item, timeout_duration).await {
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
        self.finish_stop(key, &scope, claimed, started, timeout_duration, result)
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
        // The lock is part of the bound, like in `run_start`.
        let deadline = tokio::time::Instant::now() + timeout_duration;
        let Ok(mut app) = timeout_at(deadline, app.lock()).await else {
            return Err((shutdown_timeout(timeout_duration), "timeout"));
        };
        let result = timeout_at(deadline, app.stop()).await;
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
    pub async fn stop_running(&self, timeout_duration: Duration) -> StopReport {
        let keys = self.running_keys_for_stop().await;
        let mut report = StopReport::default();
        if keys.is_empty() {
            tracing::info!("No running applications to stop");
            return report;
        }

        for key in &keys {
            match self.stop_key(key, timeout_duration).await {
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
    /// * `Ok(HealthStatus)` - Application health
    /// * `Err(ApplicationError)` - The tenant has no such application
    pub async fn health_check(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<HealthStatus, ApplicationError> {
        let key = self.resolve_key(ctx, name).await;
        let app = {
            let apps = self.applications.read().await;
            let instance = apps.get(&key).ok_or_else(|| not_found(name))?;
            if instance.state != ApplicationState::ApplicationStateRunning {
                return Ok(HealthStatus::HealthStatusUnhealthy);
            }
            instance.app.clone()
        };

        let status = app.lock().await.health_check().await;
        Ok(status)
    }
}
